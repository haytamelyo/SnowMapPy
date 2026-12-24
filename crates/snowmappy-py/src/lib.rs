//! `SnowMapPy._core`: the core behind the Python package. Two ways in: cached raw stores
//! (`run_stores`), or days handed over by a Python function (`run_feed`). No value is decided
//! here: masking, merging and gap-filling are the core's.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use pyo3::buffer::PyBuffer;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use rayon::prelude::*;
use snowmappy_core::kernels::{self, Method, Spatial};
use snowmappy_core::pipeline::{Options, Progress, Source, run};
use snowmappy_core::store::{Cached, Layout};
use snowmappy_core::{Res, meta};
use snowmappy_ee::auth::{self, Tokens};

/// The first Python exception raised inside a run; the run stops and it is raised again.
type Raised = Mutex<Option<PyErr>>;

fn keep(raised: &Raised, e: PyErr) {
    raised.lock().unwrap().get_or_insert(e);
}

fn floats(obj: &Bound<'_, PyAny>) -> PyResult<Vec<f64>> {
    PyBuffer::<f64>::get(obj)?.to_vec(obj.py())
}

/// Days handed over by Python. `fetch(first_day, n_days)` yields one `(offsets, values,
/// classes)` for Terra and then, if there is Aqua, one for Aqua: the days of the window that
/// have an image, as offsets from `first_day`, and their values and classes as C-contiguous
/// float32 or float64 arrays of shape (len(offsets), lat, lon).
struct Feed<'a> {
    fetch: Py<PyAny>,
    lat: Vec<f64>,
    lon: Vec<f64>,
    dem: Vec<f64>,
    times: Vec<i64>,
    aqua: bool,
    window: usize,
    raised: &'a Raised,
}

/// One array from Python, read in place through its buffer (no copy: a window of a large basin
/// is hundreds of megabytes). The arrays are made for this call by the Python side (`_load`)
/// and nothing writes to them while the core reads.
enum Cells {
    F32(PyBuffer<f32>),
    F64(PyBuffer<f64>),
}

impl Cells {
    fn get(obj: &Bound<'_, PyAny>) -> PyResult<Cells> {
        let (contiguous, cells) = match PyBuffer::<f32>::get(obj) {
            Ok(buffer) => (buffer.is_c_contiguous(), Cells::F32(buffer)),
            Err(_) => {
                let buffer = PyBuffer::<f64>::get(obj)?;
                (buffer.is_c_contiguous(), Cells::F64(buffer))
            }
        };
        if contiguous { Ok(cells) } else { Err(PyValueError::new_err("the Python data source must return C-contiguous arrays")) }
    }

    fn len(&self) -> usize {
        match self {
            Cells::F32(b) => b.item_count(),
            Cells::F64(b) => b.item_count(),
        }
    }
}

/// The elements of a C-contiguous buffer (`Cells::get` checks that it is one).
fn view<T: pyo3::buffer::Element>(buffer: &PyBuffer<T>) -> &[T] {
    if buffer.item_count() == 0 {
        return &[];
    }
    // SAFETY: the exporter keeps `item_count` elements of T at `buf_ptr`, in C order, alive and
    // in place for as long as the buffer view exists, and `buffer` outlives the slice.
    unsafe { std::slice::from_raw_parts(buffer.buf_ptr().cast(), buffer.item_count()) }
}

/// Run `$body` with `$v` bound to the typed slice inside a `Cells`.
macro_rules! typed {
    ($cells:expr, $v:ident => $body:expr) => {
        match $cells {
            Cells::F32(buffer) => {
                let $v = view(buffer);
                $body
            }
            Cells::F64(buffer) => {
                let $v = view(buffer);
                $body
            }
        }
    };
}

/// Mask one sensor's days into their frames. With `merge` (Aqua) a value only fills a NaN.
fn put<V, C>(values: &[V], classes: &[C], days: &[usize], merge: bool, frames: &mut [Vec<f64>], outside: &[bool])
where
    V: Copy + Into<f64> + Sync,
    C: Copy + Into<f64> + Sync,
{
    let npx = outside.len();
    frames.par_iter_mut().enumerate().for_each(|(day, frame)| {
        let Some(j) = days.iter().position(|d| *d == day) else { return };
        let cells = values[j * npx..][..npx].iter().zip(&classes[j * npx..][..npx]).zip(outside);
        for (dst, ((v, c), out)) in frame.iter_mut().zip(cells) {
            let v = kernels::masked((*v).into(), (*c).into(), *out);
            *dst = if merge { kernels::merge(*dst, v) } else { v };
        }
    })
}

impl Source for Feed<'_> {
    fn lat(&self) -> &[f64] {
        &self.lat
    }
    fn lon(&self) -> &[f64] {
        &self.lon
    }
    fn dem(&self) -> Res<Vec<f64>> {
        Ok(self.dem.clone())
    }
    fn terra_times(&self) -> &[i64] {
        &self.times
    }
    fn has_aqua(&self) -> bool {
        self.aqua
    }
    fn window(&self) -> usize {
        self.window
    }
    fn fill(&self, first: i64, frames: &mut [Vec<f64>], outside: &[bool], pool: &rayon::ThreadPool) -> Res<()> {
        let wrong_shape = || Err("the Python data source returned arrays of the wrong shape".into());
        let filled = Python::attach(|py| -> PyResult<Res<()>> {
            // One sensor at a time, Terra first. The load (a download, for Earth Engine data)
            // happens inside the iterator, on this thread, while the pool computes.
            for (sensor, part) in self.fetch.bind(py).call1((first, frames.len()))?.try_iter()?.enumerate() {
                let (days, values, classes): (Vec<usize>, Bound<'_, PyAny>, Bound<'_, PyAny>) = part?.extract()?;
                let (values, classes) = (Cells::get(&values)?, Cells::get(&classes)?);
                let n = days.len() * outside.len();
                if sensor > 1 || values.len() != n || classes.len() != n || days.iter().any(|d| *d >= frames.len()) {
                    return Ok(wrong_shape());
                }
                py.detach(|| pool.install(|| typed!(&values, v => typed!(&classes, c => put(v, c, &days, sensor == 1, frames, outside)))));
            }
            Ok(Ok(()))
        });
        filled.unwrap_or_else(|e| {
            keep(self.raised, e);
            Err("the Python data source failed".into())
        })
    }
}

/// Run the core with the options of the Python wrapper (a dict; see `SnowMapPy/cloud/processor.py`).
fn go(py: Python<'_>, source: &dyn Source, raised: &Raised, out_dir: PathBuf, name: &str, options: &Bound<'_, PyDict>) -> PyResult<Py<PyDict>> {
    let get = |key: &str| options.get_item(key)?.ok_or_else(|| PyValueError::new_err(format!("missing option {key:?}")));
    let method = match get("method")?.extract::<String>()?.as_str() {
        "nearest" => Method::Nearest,
        "linear" => Method::Linear,
        "cubic" => Method::Cubic,
        m => return Err(PyValueError::new_err(format!("unknown interpolation method {m:?}"))),
    };
    let spatial = match get("spatial")?.extract::<String>()?.as_str() {
        "old" | "elevation_mean" => Spatial::ElevationMean,
        "new" | "neighbor_based" => Spatial::NeighborBased,
        "none" => Spatial::None,
        s => return Err(PyValueError::new_err(format!("unknown spatial correction {s:?}"))),
    };
    let (crs, roi_name, var_name): (String, String, String) = (get("crs")?.extract()?, get("roi_name")?.extract()?, get("var_name")?.extract()?);
    // a CRS other than EPSG:4326, described by pyproj on the Python side, as JSON
    let projection = match get("projection")?.extract::<Option<String>>()? {
        Some(text) => Some(serde_json::from_str::<serde_json::Value>(&text).map_err(|e| PyValueError::new_err(format!("projection: {e}")))?),
        None => None,
    };
    let progress: Option<Py<PyAny>> = get("progress")?.extract()?;
    let dtype: String = get("dtype")?.extract()?;
    // signals first (Ctrl-C), then the caller's function; an exception from either stops the run
    let report = |p: Progress| {
        Python::attach(|py| {
            let called = py.check_signals().and_then(|()| match &progress {
                Some(f) => f.call1(py, (p.ingested, p.computed, p.written, p.days_in, p.days_out)).map(drop),
                None => Ok(()),
            });
            called.map_err(|e| keep(raised, e)).is_ok()
        })
    };
    let opt = Options {
        method,
        spatial,
        threads: get("threads")?.extract()?,
        layout: Layout { chunk: get("chunk")?.extract()?, zstd_level: get("zstd_level")?.extract()?, time_last: false, grow: false },
        crs: &crs,
        projection: projection.as_ref(),
        roi_name: &roi_name,
        id: None,
        var_name: &var_name,
        counters_csv: get("counters_csv")?.extract()?,
        resume: get("resume")?.extract()?,
        checkpoint: std::time::Duration::from_secs(1),
        progress: Some(&report),
    };
    let spent = py.detach(|| match dtype.as_str() {
        "float16" => run::<half::f16>(source, &out_dir, name, &opt),
        "float32" => run::<f32>(source, &out_dir, name, &opt),
        "float64" => run::<f64>(source, &out_dir, name, &opt),
        "uint8" => run::<u8>(source, &out_dir, name, &opt),
        d => Err(format!("output dtype must be float16, float32, float64 or uint8, got {d:?}").into()),
    });
    if let Some(e) = raised.lock().unwrap().take() {
        return Err(e);
    }
    let spent = spent.map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    let seconds = PyDict::new(py);
    for (key, value) in [("ingest", spent.ingest), ("compute", spent.compute), ("write", spent.write), ("total", spent.total)] {
        seconds.set_item(key, value)?;
    }
    Ok(seconds.unbind())
}

/// Gap-fill cached raw stores (the layout of `save_original_data`) into `<out_dir>/<name>.zarr`.
/// `aqua` is `(values, classes)` or None. Returns the seconds spent per stage.
#[pyfunction]
#[allow(clippy::too_many_arguments)]
fn run_stores(
    py: Python<'_>,
    terra: PathBuf,
    terra_class: PathBuf,
    aqua: Option<(PathBuf, PathBuf)>,
    dem: PathBuf,
    out_dir: PathBuf,
    name: &str,
    options: &Bound<'_, PyDict>,
) -> PyResult<Py<PyDict>> {
    let aqua = aqua.as_ref().map(|(values, classes)| [values.as_path(), classes.as_path()]);
    let source = Cached::open([&terra, &terra_class], aqua, &dem).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    go(py, &source, &Mutex::new(None), out_dir, name, options)
}

/// Gap-fill days that `fetch` hands over (see `Feed`) into `<out_dir>/<name>.zarr`. `lat`, `lon`
/// and `dem` (row-major, lat x lon) are float64 arrays, `terra_times` the start of every Terra
/// image in epoch seconds, `window` the number of Terra images to ask for per call.
#[pyfunction]
#[allow(clippy::too_many_arguments)]
fn run_feed(
    py: Python<'_>,
    fetch: Py<PyAny>,
    lat: &Bound<'_, PyAny>,
    lon: &Bound<'_, PyAny>,
    dem: &Bound<'_, PyAny>,
    terra_times: Vec<i64>,
    has_aqua: bool,
    window: usize,
    out_dir: PathBuf,
    name: &str,
    options: &Bound<'_, PyDict>,
) -> PyResult<Py<PyDict>> {
    let raised = Mutex::new(None);
    let source = Feed { fetch, lat: floats(lat)?, lon: floats(lon)?, dem: floats(dem)?, times: terra_times, aqua: has_aqua, window, raised: &raised };
    go(py, &source, &raised, out_dir, name, options)
}

/// The Earth Engine sign-in of the rest of the package, for the runs of the MCP server. Called,
/// it gives None or `(project or None, token)`; `token(refused)` gives an access token, a new one
/// when the last was refused, or None once Google has ended the sign-in.
struct SignIn(Py<PyAny>);

struct Token {
    get: Py<PyAny>,
    refused: AtomicBool,
}

/// What a Python exception says, without its class.
fn said(e: PyErr) -> String {
    Python::attach(|py| e.value(py).to_string())
}

impl auth::Lender for SignIn {
    fn sign_in(&self) -> Res<Option<(Option<String>, Box<dyn Tokens>)>> {
        let held = Python::attach(|py| self.0.call0(py)?.extract::<Option<(Option<String>, Py<PyAny>)>>(py)).map_err(said)?;
        Ok(held.map(|(project, get)| (project, Box::new(Token { get, refused: AtomicBool::new(false) }) as Box<dyn Tokens>)))
    }
}

impl Tokens for Token {
    fn token(&self) -> Res<String> {
        let refused = self.refused.swap(false, Ordering::Relaxed);
        let token = Python::attach(|py| self.get.call1(py, (refused,))?.extract::<Option<String>>(py)).map_err(said)?;
        token.ok_or_else(|| format!("{} (in a terminal: earthengine authenticate)", auth::SIGN_IN_ENDED).into())
    }
    fn expire(&self) {
        self.refused.store(true, Ordering::Relaxed);
    }
}

/// `snowmappy mcp`: the MCP server on this process's stdin and stdout, until the host leaves;
/// or, when the first word is `job-run`, the worker of one of its runs. `worker` is the
/// command that calls this again: Python and this package's `mcp` module (python/SnowMapPy/mcp.py),
/// which also gives `sign_in` (see `SignIn`).
#[pyfunction]
fn mcp(py: Python<'_>, args: Vec<String>, worker: Vec<std::ffi::OsString>, sign_in: Py<PyAny>) -> PyResult<()> {
    auth::lend(Box::new(SignIn(sign_in)));
    py.detach(|| snowmappy_mcp::run(&args, worker)).map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", meta::VERSION)?;
    m.add_function(wrap_pyfunction!(run_stores, m)?)?;
    m.add_function(wrap_pyfunction!(mcp, m)?)?;
    m.add_function(wrap_pyfunction!(run_feed, m)?)
}

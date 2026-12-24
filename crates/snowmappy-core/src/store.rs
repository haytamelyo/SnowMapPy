//! Zarr I/O: cached raw stores in (the reference's `save_original_data` layout), the output store out.

use std::{ops::Range, path::{Path, PathBuf}, sync::Arc};

use rayon::prelude::*;
use serde_json::{Map, Value, json};
use zarrs::array::{Array, ArrayBuilder, ArrayMetadataOptions, ArraySubset, DataType, Element, FillValue, codec::ZstdCodec, data_type};
use zarrs::filesystem::FilesystemStore;

use crate::pipeline::Source;
use crate::{Res, kernels, time};

struct Var {
    array: Array<FilesystemStore>,
    meta: Value,
}

/// The CF `scale_factor` and `add_offset` of a stored variable, applied as xarray applies them
/// when the reference opens its cached stores: times the scale, then plus the offset. Earth
/// Engine stores written through xee carry a `scale_factor`.
#[derive(Clone, Copy)]
struct Decode {
    scale: Option<f64>,
    offset: Option<f64>,
    /// float32 data with a (NaN) `_FillValue` stays float32 in xarray, so the scale and the
    /// offset are rounded to float32 and applied in float32; other data in float64.
    single: bool,
}

/// A NaN `_FillValue` as xarray writes it in Zarr v3 (base64 of a little-endian float64).
const NAN_FILLS: [&str; 2] = ["AAAAAAAA+H8=", "AAAAAAAA+P8="];

impl Decode {
    /// The decoding of a data variable. Any other fill value than NaN is refused: xarray would
    /// turn the values equal to it into NaN and decode in float64. So is `_Unsigned`, with which
    /// xarray reads integers as unsigned. No SnowMapPy store has either.
    fn of(meta: &Value, name: &str) -> Res<Decode> {
        let attrs = &meta["attributes"];
        let attr = |key: &str| match &attrs[key] {
            Value::Null => Ok(None),
            // an integer one can make xarray decode in integers, which no MODIS store has
            Value::Number(n) if n.is_f64() => Ok(n.as_f64()),
            other => Err(format!("{name}: unsupported {key} {other}")),
        };
        let nan = |f: &&Value| f.as_str().is_some_and(|s| NAN_FILLS.contains(&s));
        if let Some(fill) = attrs.get("missing_value").or_else(|| attrs.get("_FillValue").filter(|f| !nan(f))) {
            return Err(format!("{name}: unsupported fill value {fill} (only NaN)").into());
        }
        if attrs.get("_Unsigned").is_some() {
            return Err(format!("{name}: unsupported _Unsigned").into());
        }
        let single = meta["data_type"] == "float32" && attrs.get("_FillValue").is_some();
        Ok(Decode { scale: attr("scale_factor")?, offset: attr("add_offset")?, single })
    }

    /// `v` is the stored value widened to f64.
    #[inline]
    fn apply(self, v: f64) -> f64 {
        if self.single {
            let v = v as f32; // exact: v came from an f32
            let v = self.scale.map_or(v, |s| v * s as f32);
            return self.offset.map_or(v, |o| v + o as f32) as f64;
        }
        let v = self.scale.map_or(v, |s| v * s);
        self.offset.map_or(v, |o| v + o)
    }
}

enum Raw {
    F64(Vec<f64>),
    F32(Vec<f32>),
    I64(Vec<i64>),
    I32(Vec<i32>),
}

impl Raw {
    #[inline]
    fn get(&self, i: usize) -> f64 {
        match self {
            Raw::F64(v) => v[i],
            Raw::F32(v) => v[i] as f64,
            Raw::I64(v) => v[i] as f64,
            Raw::I32(v) => v[i] as f64,
        }
    }
}

/// A stored element type, widened to f64 without rounding.
trait Num: Copy {
    fn f(self) -> f64;
}

macro_rules! num {
    ($($t:ty),*) => {$(impl Num for $t {
        #[inline]
        fn f(self) -> f64 {
            self as f64
        }
    })*};
}
num!(f64, f32, i64, i32);

/// Run `$body` with `$v` bound to the typed slice inside a `Raw`.
macro_rules! typed {
    ($raw:expr, $v:ident => $body:expr) => {
        match $raw {
            Raw::F64($v) => $body,
            Raw::F32($v) => $body,
            Raw::I64($v) => $body,
            Raw::I32($v) => $body,
        }
    };
}

/// Where one decoded chunk goes: `rows x cols` pixels starting at column `x0` of the band, and
/// time steps `t0..t0 + slot.len()` of the chunk, step `k` going to frame `slot[k]`.
/// `stride` is the element stride of the lat, lon and time axes inside the chunk.
struct Tile<'a> {
    rows: usize,
    cols: usize,
    x0: usize,
    nx: usize,
    t0: usize,
    slot: &'a [usize],
    stride: [usize; 3],
    /// ROI mask of the band, row-major, `nx` wide.
    outside: &'a [bool],
    merge: bool,
    /// Decoding of the values and of the classes.
    dec: [Decode; 2],
}

/// Mask one chunk's values and put them into the band's frames, a row of one day at a time.
fn fill<V: Num, C: Num>(val: &[V], cls: &[C], band: &mut [&mut [f64]], t: &Tile) {
    let [sy, sx, st] = t.stride;
    let [dv, dc] = t.dec;
    for y in 0..t.rows {
        let at = y * t.nx + t.x0;
        let outside = &t.outside[at..at + t.cols];
        for (k, &f) in t.slot.iter().enumerate() {
            let src = y * sy + (t.t0 + k) * st;
            let cells = val[src..].iter().step_by(sx).zip(cls[src..].iter().step_by(sx)).zip(outside);
            for (dst, ((v, c), &out)) in band[f][at..at + t.cols].iter_mut().zip(cells) {
                let v = kernels::masked(dv.apply(v.f()), dc.apply(c.f()), out);
                *dst = if t.merge { kernels::merge(*dst, v) } else { v };
            }
        }
    }
}

impl Var {
    fn open(store: &Arc<FilesystemStore>, name: &str) -> Res<Var> {
        let array = Array::open(store.clone(), &format!("/{name}")).map_err(|e| format!("{name}: {e}"))?;
        let meta = serde_json::from_str(&array.metadata().to_string_pretty())?;
        Ok(Var { array, meta })
    }

    fn dims(&self) -> Vec<&str> {
        self.meta["dimension_names"].as_array().map(|d| d.iter().filter_map(Value::as_str).collect()).unwrap_or_default()
    }

    fn shape(&self) -> Vec<usize> {
        self.array.shape().iter().map(|&s| s as usize).collect()
    }

    fn read(&self, ranges: &[Range<u64>]) -> Res<Raw> {
        let s = ArraySubset::new_with_ranges(ranges);
        Ok(match self.meta["data_type"].as_str() {
            Some("float64") => Raw::F64(self.array.retrieve_array_subset(&s)?),
            Some("float32") => Raw::F32(self.array.retrieve_array_subset(&s)?),
            Some("int64") => Raw::I64(self.array.retrieve_array_subset(&s)?),
            Some("int32") => Raw::I32(self.array.retrieve_array_subset(&s)?),
            other => return Err(format!("unsupported data type {other:?}").into()),
        })
    }

    fn read_all(&self) -> Res<Raw> {
        self.read(&self.array.shape().iter().map(|&s| 0..s).collect::<Vec<_>>())
    }

    /// One stored chunk, decoded (full chunk shape, padded with the fill value at the array edge).
    fn chunk(&self, index: &[u64]) -> Res<Raw> {
        Ok(match self.meta["data_type"].as_str() {
            Some("float64") => Raw::F64(self.array.retrieve_chunk(index)?),
            Some("float32") => Raw::F32(self.array.retrieve_chunk(index)?),
            Some("int64") => Raw::I64(self.array.retrieve_chunk(index)?),
            Some("int32") => Raw::I32(self.array.retrieve_chunk(index)?),
            other => return Err(format!("unsupported data type {other:?}").into()),
        })
    }
}

fn open_store(path: &Path) -> Res<Arc<FilesystemStore>> {
    Ok(Arc::new(FilesystemStore::new(path).map_err(|e| format!("{}: {e}", path.display()))?))
}

/// The time coordinate of a store as epoch seconds.
fn read_time(store: &Arc<FilesystemStore>) -> Res<Vec<i64>> {
    let var = Var::open(store, "time")?;
    let (unit, base) = time::parse_cf_units(var.meta["attributes"]["units"].as_str().unwrap_or(""))?;
    let raw = var.read_all()?;
    Ok((0..var.shape()[0]).map(|i| base + (raw.get(i) * unit as f64).round() as i64).collect())
}

/// A float64 coordinate, bit for bit.
fn read_coord(store: &Arc<FilesystemStore>, name: &str) -> Res<Vec<f64>> {
    match Var::open(store, name)?.read_all()? {
        Raw::F64(v) => Ok(v),
        _ => Err(format!("coordinate {name} must be float64").into()),
    }
}

/// `elevation` of a DEM store as a row-major (lat, lon) f64 frame.
fn read_dem(path: &Path) -> Res<Vec<f64>> {
    let var = Var::open(&open_store(path)?, "elevation")?;
    let (dims, shape, raw, dec) = (var.dims(), var.shape(), var.read_all()?, Decode::of(&var.meta, "elevation")?);
    let get = |i| dec.apply(raw.get(i));
    match dims[..] {
        ["lat", "lon"] => Ok((0..shape[0] * shape[1]).map(get).collect()),
        ["lon", "lat"] => Ok((0..shape[0] * shape[1]).map(|i| get(i % shape[0] * shape[1] + i / shape[0])).collect()),
        _ => Err(format!("DEM dims must be (lat, lon), got {dims:?}").into()),
    }
}

/// One sensor's cached raw stores: NDSI values and classes on a lat/lon/time grid (any dim order).
pub struct Sensor {
    val: Var,
    cls: Var,
    /// Decoding of the values and of the classes.
    dec: [Decode; 2],
    /// Epoch seconds of every time step, ascending.
    pub secs: Vec<i64>,
    /// Calendar day (days since 1970-01-01) of every time step.
    pub days: Vec<i64>,
    pub lat: Vec<f64>,
    pub lon: Vec<f64>,
    /// Positions of the lat, lon and time dimensions in the stored arrays.
    axes: [usize; 3],
    /// Stored chunk shape, in the arrays' dimension order.
    chunk: [usize; 3],
}

impl Sensor {
    pub fn open(values: &Path, classes: &Path) -> Res<Sensor> {
        let (vs, cs) = (open_store(values)?, open_store(classes)?);
        let (val, cls) = (Var::open(&vs, "NDSI_Snow_Cover")?, Var::open(&cs, "NDSI_Snow_Cover_Class")?);
        let dims = val.dims();
        let axis = |n: &str| dims.iter().position(|d| *d == n).ok_or(format!("{}: no {n} dimension", values.display()));
        let axes = [axis("lat")?, axis("lon")?, axis("time")?];
        let secs = read_time(&vs)?;
        let chunk_of = |v: &Var| v.array.chunk_shape_usize(&[0, 0, 0]).map_err(|e| e.to_string());
        let chunk: [usize; 3] = chunk_of(&val)?.try_into().map_err(|_| "NDSI_Snow_Cover must have 3 dimensions")?;
        if cls.dims() != dims || cls.shape() != val.shape() || chunk_of(&cls)? != chunk || read_time(&cs)? != secs {
            return Err(format!("{} and {} are on different grids", values.display(), classes.display()).into());
        }
        let (lat, lon) = (read_coord(&vs, "lat")?, read_coord(&vs, "lon")?);
        let days = secs.iter().map(|s| s.div_euclid(time::DAY)).collect();
        let dec = [Decode::of(&val.meta, "NDSI_Snow_Cover")?, Decode::of(&cls.meta, "NDSI_Snow_Cover_Class")?];
        Ok(Sensor { val, cls, dec, secs, days, lat, lon, axes, chunk })
    }

    /// Time steps per stored chunk.
    pub fn chunk_t(&self) -> usize {
        self.chunk[self.axes[2]]
    }

    /// Put the masked values of calendar days `day0..day0 + frames.len()` into `frames`
    /// (row-major `lat x lon` each), decoding every stored chunk once. `outside[p]` marks pixels
    /// outside the ROI. With `merge`, a value only replaces a NaN (the Terra/Aqua merge);
    /// otherwise every pixel of a day that has an image is overwritten. Days without an image
    /// are left untouched.
    pub fn scatter(&self, day0: i64, frames: &mut [Vec<f64>], outside: &[bool], merge: bool) -> Res<()> {
        let [ay, ax, at] = self.axes;
        let (ny, nx) = (self.lat.len(), self.lon.len());
        let (cy, cx, ct) = (self.chunk[ay], self.chunk[ax], self.chunk[at]);
        let i0 = self.days.partition_point(|d| *d < day0);
        let i1 = self.days.partition_point(|d| *d < day0 + frames.len() as i64);
        if i0 == i1 {
            return Ok(());
        }
        // one task per band of chunk rows: bands[b][f] holds the rows of frame f in band b
        let mut bands: Vec<Vec<&mut [f64]>> = (0..ny.div_ceil(cy)).map(|_| Vec::with_capacity(frames.len())).collect();
        for frame in frames.iter_mut() {
            frame.chunks_mut(cy * nx).zip(&mut bands).for_each(|(rows, band)| band.push(rows));
        }
        let strides = [self.chunk[1] * self.chunk[2], self.chunk[2], 1];
        bands.into_par_iter().enumerate().try_for_each(|(by, mut band)| -> Res<()> {
            let rows = cy.min(ny - by * cy);
            for bx in 0..nx.div_ceil(cx) {
                for bt in i0 / ct..=(i1 - 1) / ct {
                    let mut index = [0u64; 3];
                    (index[ay], index[ax], index[at]) = (by as u64, bx as u64, bt as u64);
                    let (val, cls) = (self.val.chunk(&index)?, self.cls.chunk(&index)?);
                    // the time steps of the chunk that are asked for, and the frame of each
                    let (t0, t1) = (i0.max(bt * ct), i1.min((bt + 1) * ct));
                    let slot: Vec<usize> = (t0..t1).map(|t| (self.days[t] - day0) as usize).collect();
                    let tile = Tile {
                        rows,
                        cols: cx.min(nx - bx * cx),
                        x0: bx * cx,
                        nx,
                        t0: t0 - bt * ct,
                        slot: &slot,
                        stride: [strides[ay], strides[ax], strides[at]],
                        outside: &outside[by * cy * nx..(by * cy + rows) * nx],
                        merge,
                        dec: self.dec,
                    };
                    typed!(&val, v => typed!(&cls, c => fill(v, c, &mut band, &tile)));
                }
            }
            Ok(())
        })
    }
}

/// The reference's `save_original_data` stores as the source of a run.
pub struct Cached {
    terra: Sensor,
    aqua: Option<Sensor>,
    dem: PathBuf,
}

impl Cached {
    /// `terra` and `aqua` are the value store and the class store of each sensor.
    pub fn open(terra: [&Path; 2], aqua: Option<[&Path; 2]>, dem: &Path) -> Res<Cached> {
        let terra = Sensor::open(terra[0], terra[1])?;
        let aqua = aqua.map(|a| Sensor::open(a[0], a[1])).transpose()?;
        if aqua.as_ref().is_some_and(|a| (a.lat.len(), a.lon.len()) != (terra.lat.len(), terra.lon.len())) {
            return Err("Terra and Aqua are on different grids".into());
        }
        Ok(Cached { terra, aqua, dem: dem.to_path_buf() })
    }

    /// `MOD.zarr`, `MOD_class.zarr`, `DEM.zarr` and, when there, `MYD.zarr` and `MYD_class.zarr` in
    /// `dir`. With `end` (days since 1970-01-01), the time steps of that day and later are left
    /// out, as Earth Engine's `filterDate` leaves out its end.
    pub fn in_dir(dir: &Path, end: Option<i64>) -> Res<Cached> {
        let [terra, terra_class, aqua, aqua_class, dem] = ["MOD", "MOD_class", "MYD", "MYD_class", "DEM"].map(|n| dir.join(format!("{n}.zarr")));
        let mut cached = Cached::open([&terra, &terra_class], aqua.exists().then_some([&aqua, &aqua_class]), &dem)?;
        if let Some(end) = end {
            for sensor in std::iter::once(&mut cached.terra).chain(cached.aqua.as_mut()) {
                let keep = sensor.days.partition_point(|d| *d < end);
                sensor.days.truncate(keep);
                sensor.secs.truncate(keep);
            }
        }
        Ok(cached)
    }
}

impl Source for Cached {
    fn lat(&self) -> &[f64] {
        &self.terra.lat
    }
    fn lon(&self) -> &[f64] {
        &self.terra.lon
    }
    fn dem(&self) -> Res<Vec<f64>> {
        read_dem(&self.dem)
    }
    fn terra_times(&self) -> &[i64] {
        &self.terra.secs
    }
    fn has_aqua(&self) -> bool {
        self.aqua.is_some()
    }
    /// A stored time chunk, so that each chunk is decoded once, but at most 64 days.
    fn window(&self) -> usize {
        self.terra.chunk_t().min(64)
    }
    fn fill(&self, first: i64, frames: &mut [Vec<f64>], outside: &[bool], pool: &rayon::ThreadPool) -> Res<()> {
        pool.install(|| {
            self.terra.scatter(first, frames, outside, false)?;
            self.aqua.as_ref().map_or(Ok(()), |a| a.scatter(first, frames, outside, true))
        })
    }
}

/// Stored element type of the output variable (the reference's `output_dtype`).
pub trait Out: Copy + PartialEq + Send + Sync + 'static {
    const NAME: &'static str;
    const NAN: Self;
    /// Bytes per element.
    const SIZE: usize;
    /// Round to nearest even, as numpy's `astype`.
    fn from_f64(v: f64) -> Self;
    /// Little-endian bytes into `dst` (`SIZE` long).
    fn put_le(self, dst: &mut [u8]);
    /// The array's `fill_value` in its metadata: what a missing pixel is stored as.
    fn fill() -> Value {
        json!("NaN")
    }
    /// A value that this type could not hold exactly; the writer refuses it.
    fn lossy(self) -> bool {
        false
    }
}

macro_rules! out {
    ($t:ty, $name:literal, $size:literal, $from:expr) => {
        impl Out for $t {
            const NAME: &'static str = $name;
            const NAN: Self = <$t>::NAN;
            const SIZE: usize = $size;
            fn from_f64(v: f64) -> Self {
                $from(v)
            }
            fn put_le(self, dst: &mut [u8]) {
                dst.copy_from_slice(&self.to_le_bytes())
            }
        }
    };
}
out!(half::f16, "float16", 2, |v| half::f16::from_bits(kernels::f16_bits(v)));
out!(f32, "float32", 4, |v| v as f32);
out!(f64, "float64", 8, |v| v);

/// Opt-in, for `nearest` on whole-number inputs (what MODIS delivers): 0 to 100 as they are,
/// 255 for a missing pixel (`NAN` here; the reader gets it back as NaN through `_FillValue`).
/// Any other value cannot be stored without loss: it becomes `UINT8_LOSSY` and stops the run.
/// The sign of a zero is not kept.
const UINT8_LOSSY: u8 = 254;
impl Out for u8 {
    const NAME: &'static str = "uint8";
    const NAN: Self = 255;
    const SIZE: usize = 1;
    fn from_f64(v: f64) -> Self {
        if v.is_nan() {
            Self::NAN
        } else if v.fract() == 0.0 && (0.0..=100.0).contains(&v) {
            v as u8
        } else {
            UINT8_LOSSY
        }
    }
    fn put_le(self, dst: &mut [u8]) {
        dst[0] = self
    }
    fn fill() -> Value {
        json!(Self::NAN)
    }
    fn lossy(self) -> bool {
        self == UINT8_LOSSY
    }
}

/// Storage of the data variable: inner chunk in (time, y, x) elements, zstd level, whether
/// a chunk's bytes are stored time-last (the `transpose` codec) instead of in dimension order,
/// and whether the store grows (a run kept up to date): its time chunk and the size of its shard
/// index then never depend on the length of the series. A store is made so, or not, for good.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub chunk: [usize; 3],
    pub zstd_level: i32,
    pub time_last: bool,
    pub grow: bool,
}

/// Most inner chunks in one shard file: bounds the shard index at 2 MB.
const SHARD_ENTRIES: usize = 131_072;
/// Blocks of days in each shard file of a store that grows (16,384 days, 45 years, at 32 days a
/// block), whatever its length: its index keeps its size, and a longer series adds shard files.
const GROW_BLOCKS: usize = 512;
/// Output days that each update of a store that grows computes again, with the block they start
/// in, so that images Earth Engine adds late are taken in.
const RECHECK: usize = 8;

/// The day a store that grows is continued from: whole blocks of `block` days, at most `days`
/// (the days it holds), and so that the last `RECHECK` days of the last series it was written
/// for (`length` days, complete or not) are computed again; at most `new_length`.
fn grow_from(days: usize, length: usize, new_length: usize, block: usize) -> usize {
    days.min(length.saturating_sub(RECHECK)).min(new_length) / block * block
}

/// Whether a data array that `Writer` made grows (`Layout::grow`), from its `zarr.json`: its
/// shards hold the days a store that grows holds, whatever its length. An array whose length
/// gives both layouts the same shards counts as growing.
pub fn grows(array: &Value) -> bool {
    let size = |v: &Value, a: usize| v[a].as_u64().unwrap_or(0) as usize;
    let (shape, outer, inner) = (&array["shape"], &array["chunk_grid"]["configuration"]["chunk_shape"], &array["codecs"][0]["configuration"]["chunk_shape"]);
    let cells: usize = (1..3).map(|a| size(shape, a).div_ceil(size(inner, a).max(1)).max(1)).product();
    size(inner, 0) > 0 && size(outer, 0) == size(inner, 0) * (SHARD_ENTRIES / cells).clamp(1, GROW_BLOCKS)
}

/// Every chunk is first compressed at this fast zstd level. Only chunks it shrinks at least
/// `REDUNDANT` times are compressed again at `Layout::zstd_level`. Real snow cover is that
/// redundant (the 5th percentile of stored chunks of three basins is above 20 times) and a strong
/// level costs little there; on noise-like data a strong level costs 20 times the time for a
/// few percent (measured with bench/layout_study.py and bench/codec_cost.py). Readers see plain
/// zstd frames.
const FAST_LEVEL: i32 = 3;
const REDUNDANT: usize = 8;

/// Writes the output store. The data variable is one shard file (several along time only when
/// the index would pass `SHARD_ENTRIES`), filled by appending: the index sits at the start of
/// the file and is rewritten after each block of days, so the store can be read at any moment
/// and memory holds one block, never a shard. After each block the root says how many days are
/// stored, so a run that was stopped can go on from its last complete block.
pub struct Writer {
    store: Arc<FilesystemStore>,
    root: PathBuf,
    /// Name of the data variable.
    var: String,
    /// Days, rows, columns.
    shape: [usize; 3],
    /// Inner chunk: days, rows, columns.
    chunk: [usize; 3],
    /// Blocks of `chunk[0]` days per shard file.
    shard_blocks: usize,
    level: i32,
    time_last: bool,
    /// Attributes of the root group.
    attrs: Map<String, Value>,
}

/// Array metadata without the `_zarrs` attribute the library adds by default.
fn plain() -> ArrayMetadataOptions {
    ArrayMetadataOptions::default().with_include_zarrs_metadata(false)
}

/// Name of the data variable in the cached inputs, and the usual one in the output.
pub const VAR: &str = "NDSI_Snow_Cover";
/// What `Writer::create` takes: the `.zarr` folder, the name of the data variable, the names of
/// the spatial dimensions, (lat, lon), the output days in epoch seconds, the layout, the
/// attributes (data variable; y, x, time and grid mapping; root group), and whether to resume.
pub type Create<'a> =
    (&'a Path, &'a str, [&'a str; 2], (&'a [f64], &'a [f64]), &'a [i64], Layout, (Map<String, Value>, [Map<String, Value>; 4], Map<String, Value>), bool);
/// Root attributes present only while a store is being written.
const STATUS: &str = "snowmappy_status";
const DAYS_WRITTEN: &str = "snowmappy_days_written";

/// Rename a file or a folder. On Windows this is refused while another program has the file, or a
/// file of the folder, open: often a reader or an antivirus, for a moment, so it is tried again.
fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    for _ in 0..100 {
        match std::fs::rename(from, to) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => std::thread::sleep(std::time::Duration::from_millis(20)),
            done => return done,
        }
    }
    std::fs::rename(from, to)
}

/// Replace a small file in one step: a temporary file, forced to disk, renamed over it.
fn replace(path: &Path, bytes: &[u8]) -> Res<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    Ok(rename(&tmp, path)?)
}

fn without(v: &Value, keys: &[&str]) -> Option<Map<String, Value>> {
    Some(v.as_object()?.iter().filter(|(k, _)| !keys.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect())
}

/// A small JSON file, if it is there and readable.
fn read(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

/// What an earlier run of the same job left at `path`: the days it holds (a finished store
/// counts as all its days), the length of its series and its root attributes. The same job
/// means the same data array but for its attributes, and the same parameters, region and bounds:
/// a list of what decides the values, so that a later version of SnowMapPy, with other words in
/// the other attributes, goes on with it. A store that grows may be longer, to a later end date.
fn stored(path: &Path, var: &str, array: &Value, attrs: &Map<String, Value>, grow: bool) -> Option<(usize, usize, Value)> {
    // the new metadata goes through text like the stored one, so that numbers compare equal
    let text = |v: &Value| serde_json::from_str::<Value>(&v.to_string()).ok();
    let (root, old, new) = (read(&path.join("zarr.json"))?, read(&path.join(var).join("zarr.json"))?, text(array)?);
    let (old_attrs, new_attrs) = (&root["attributes"], text(&Value::Object(attrs.clone()))?);
    let decides = |a: &Value| -> Option<Value> {
        let config: Value = serde_json::from_str(a["snowmappy_config"].as_str()?).ok()?;
        Some(json!([without(&config, if grow { &["end_date"] } else { &[] })?, a["snowmappy_roi_sha256"], a["geospatial_bounds"]]))
    };
    let may_differ: &[&str] = if grow { &["shape", "attributes"] } else { &["attributes"] };
    let same = without(&old, may_differ)? == without(&new, may_differ)? && decides(old_attrs)? == decides(&new_attrs)?;
    let length = old["shape"][0].as_u64().unwrap_or(0) as usize;
    same.then(|| (old_attrs[DAYS_WRITTEN].as_u64().map_or(length, |d| d as usize), length, old_attrs.clone()))
}

/// Said of a result that a run cannot go on with.
fn damaged(path: &Path) -> String {
    format!("{} is missing or damaged, so the run cannot go on with this result: start it again as a new run", path.display())
}

impl Writer {
    /// Create a `.zarr` folder with coordinates and an empty data variable of `times.len()`
    /// days, and return it with 0. An existing Zarr store at the path is replaced; anything else
    /// there is an error, so a wrong path never deletes other data; so is a store that another
    /// program has open, which then stays whole. With `resume`, a store left by an earlier run of
    /// the same job is kept instead, and the number of days it holds is returned: the next
    /// `write_days` starts there. One that grows takes the new length, and its
    /// last `RECHECK` days are computed again. On resume, another job's store is an error and is
    /// left as it is.
    pub fn create<T: Out>((path, var, yx, (lat, lon), times, layout, (var_attrs, coord_attrs, mut attrs), resume): Create) -> Res<(Writer, usize)> {
        let [y_attrs, x_attrs, mut t_attrs, crs_attrs] = coord_attrs;
        let shape = [times.len(), lat.len(), lon.len()];
        let most = |a: usize| if layout.grow && a == 0 { usize::MAX } else { shape[a].max(1) };
        let chunk: [usize; 3] = std::array::from_fn(|a| layout.chunk[a].clamp(1, most(a)));
        // a shard is a whole number of inner chunks; it may overhang the array edge
        let grid: [usize; 3] = std::array::from_fn(|a| shape[a].div_ceil(chunk[a]).max(1));
        let shard_blocks = (SHARD_ENTRIES / (grid[1] * grid[2])).clamp(1, if layout.grow { GROW_BLOCKS } else { grid[0] });
        let mut codecs = vec![
            json!({"name": "bytes", "configuration": {"endian": "little"}}),
            json!({"name": "zstd", "configuration": {"level": layout.zstd_level, "checksum": false}}),
            json!({"name": "crc32c"}),
        ];
        if layout.time_last {
            codecs.insert(0, json!({"name": "transpose", "configuration": {"order": [1, 2, 0]}}));
        }
        let array = json!({
            "zarr_format": 3, "node_type": "array", "shape": shape, "data_type": T::NAME,
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [shard_blocks * chunk[0], grid[1] * chunk[1], grid[2] * chunk[2]]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
            "fill_value": T::fill(),
            "codecs": [{"name": "sharding_indexed", "configuration": {
                "chunk_shape": chunk, "codecs": codecs,
                "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
                "index_location": "start",
            }}],
            "attributes": var_attrs, "dimension_names": ["time", yx[0], yx[1]],
        });
        let found = if resume { stored(path, var, &array, &attrs, layout.grow) } else { None };
        if found.is_none() && path.exists() {
            if !path.join("zarr.json").is_file() && !path.join(".zgroup").is_file() {
                return Err(if resume { damaged(&path.join("zarr.json")) } else { format!("{} exists and is not a Zarr store; not overwriting it", path.display()) }.into());
            }
            // a resume replaces nothing but a store just begun: its root has no attributes yet
            let begun = path.join("zarr.json").is_file() && read(&path.join("zarr.json")).is_none_or(|root| root["attributes"].is_null());
            if resume && !begun {
                return Err(format!("{}: the result does not match this run (another run may have replaced it): nothing was changed", path.display()).into());
            }
            // moved aside in one step, then deleted: one that cannot be moved stays whole
            let aside = path.with_extension(format!("zarr.old-{}", std::process::id()));
            rename(path, &aside).map_err(|e| format!("{} cannot be replaced: close the programs that have it open, and check that you may write there ({e})", path.display()))?;
            let _ = std::fs::remove_dir_all(aside);
        }
        if let Some((_, _, old)) = &found {
            // the same dataset, continued: its id and creation date stay, its history grows
            let now = attrs.insert("date_created".into(), old["date_created"].clone());
            attrs.insert("date_modified".into(), now.unwrap_or_default());
            attrs.insert("id".into(), old["id"].clone());
            let history = format!("{}\n{}", old["history"].as_str().unwrap_or_default(), attrs.get("history").and_then(Value::as_str).unwrap_or_default());
            attrs.insert("history".into(), json!(history));
        }
        // whole days when every time is at midnight (always, for MODIS dailies), else seconds
        t_attrs.insert("calendar".into(), json!("proleptic_gregorian"));
        let whole_days = times.iter().all(|t| t % time::DAY == 0);
        t_attrs.insert("units".into(), json!(if whole_days { "days since 1970-01-01" } else { "seconds since 1970-01-01" }));
        let put_time = |w: &Writer| {
            if whole_days {
                w.put("time", &["time"], times.iter().map(|t| (t / time::DAY) as i32).collect(), data_type::int32(), 0i32, t_attrs.clone())
            } else {
                w.put("time", &["time"], times.to_vec(), data_type::int64(), 0i64, t_attrs.clone())
            }
        };
        let (level, time_last) = (layout.zstd_level, layout.time_last);
        let w = Writer { store: open_store(path)?, root: path.to_path_buf(), var: var.into(), shape, chunk, shard_blocks, level, time_last, attrs };
        if let Some((days, length, _)) = found {
            if length > shape[0] {
                return Err(format!("{} holds {length} days and this run {}: nothing was changed", path.display(), shape[0]).into());
            }
            // whole blocks only, unless every day is there
            let kept = match layout.grow {
                true => grow_from(days, length, shape[0], chunk[0]),
                false if days < shape[0] => days / chunk[0] * chunk[0],
                false => shape[0],
            };
            // the root says what is kept before anything is cut, so that a stop at any moment
            // leaves a store that says what it holds
            w.checkpoint(Some(kept))?;
            w.rewind(kept)?;
            replace(&path.join(var).join("zarr.json"), serde_json::to_string_pretty(&array)?.as_bytes())?;
            put_time(&w)?;
            return Ok((w, kept));
        }
        std::fs::create_dir_all(path.join(var))?;
        // a root from the first moment: a run stopped right here leaves a store, not an unknown folder
        std::fs::write(path.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group"}"#)?;
        std::fs::write(path.join(var).join("zarr.json"), serde_json::to_string_pretty(&array)?)?;
        w.put(yx[0], &[yx[0]], lat.to_vec(), data_type::float64(), f64::NAN, y_attrs)?;
        w.put(yx[1], &[yx[1]], lon.to_vec(), data_type::float64(), f64::NAN, x_attrs)?;
        put_time(&w)?;
        w.put("spatial_ref", &[], vec![0i64], data_type::int64(), 0i64, crs_attrs)?;
        Ok((w, 0))
    }

    /// A result that was moved or deleted while the run worked is not begun again: it would hold
    /// the last days only.
    fn still_there(&self) -> Res<()> {
        if !self.root.join("zarr.json").is_file() {
            return Err(format!("{} is no longer there: it was moved or deleted while the run worked, or its drive was disconnected. Put it back and resume the run, or start a new one", self.root.display()).into());
        }
        Ok(())
    }

    /// Days per block: `write_days` takes one block at a time.
    pub fn block_days(&self) -> usize {
        self.chunk[0]
    }

    fn shard_path(&self, shard: usize) -> PathBuf {
        self.root.join(&self.var).join("c").join(shard.to_string()).join("0").join("0")
    }

    /// Bytes of shard index for one block: 16 per inner chunk.
    fn block_index(&self) -> usize {
        self.shape[1].div_ceil(self.chunk[1]) * self.shape[2].div_ceil(self.chunk[2]) * 16
    }

    /// Forget everything after the first `days` days (whole blocks): the index entries and the
    /// bytes a stopped run left behind, so that the next block lands where it would have in one go.
    fn rewind(&self, days: usize) -> Res<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        let (per_block, blocks) = (self.block_index(), self.shape[0].div_ceil(self.chunk[0]));
        for shard in 0..blocks.div_ceil(self.shard_blocks) {
            let path = self.shard_path(shard);
            let kept = days.div_ceil(self.chunk[0]).saturating_sub(shard * self.shard_blocks).min(self.shard_blocks);
            if kept == 0 {
                if path.exists() {
                    std::fs::remove_file(&path)?;
                }
                continue;
            }
            let damaged = || damaged(&path);
            let mut file = std::fs::OpenOptions::new().read(true).write(true).open(&path).map_err(|_| damaged())?;
            let mut index = vec![0u8; self.shard_blocks * per_block];
            file.read_exact(&mut index).map_err(|_| damaged())?;
            index[kept * per_block..].fill(0xFF);
            let head = index.len() as u64 + 4;
            let mut end = head;
            for entry in index[..kept * per_block].chunks_exact(16).filter(|e| e.iter().any(|b| *b != 0xFF)) {
                let (at, len) = (u64::from_le_bytes(entry[..8].try_into()?), u64::from_le_bytes(entry[8..].try_into()?));
                end = end.max(at.saturating_add(len));
                if at < head || end > file.metadata()?.len() {
                    return Err(damaged().into());
                }
            }
            file.set_len(end)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&index)?;
            file.write_all(&crc32c::crc32c(&index).to_le_bytes())?;
            file.sync_data()?;
        }
        Ok(())
    }

    /// One inner chunk of a block, encoded (bytes, zstd, crc32c), or `None` when it holds no
    /// value: such chunks are not stored and read back as the fill value.
    fn encode<T: Out>(&self, data: &[T], ty: usize, tx: usize) -> Res<Option<Vec<u8>>> {
        let ([_, ny, nx], [ct, cy, cx]) = (self.shape, self.chunk);
        let (rows, cols) = (cy.min(ny - ty * cy), cx.min(nx - tx * cx));
        // the chunk is padded with the fill value past the array edge and past the last day
        let mut bytes = vec![0u8; ct * cy * cx * T::SIZE];
        bytes.chunks_exact_mut(T::SIZE).for_each(|b| T::NAN.put_le(b));
        let mut empty = true;
        for (t, day) in data.chunks_exact(ny * nx).enumerate() {
            for y in 0..rows {
                let src = &day[(ty * cy + y) * nx + tx * cx..][..cols];
                if src.iter().any(|v| v.lossy()) {
                    return Err(format!("{} output holds whole numbers from 0 to 100 only, and this result has other values: use float16", T::NAME).into());
                }
                empty &= src.iter().all(|v| v != v || *v == T::NAN);
                for (x, v) in src.iter().enumerate() {
                    let at = if self.time_last { (y * cx + x) * ct + t } else { (t * cy + y) * cx + x };
                    v.put_le(&mut bytes[at * T::SIZE..][..T::SIZE]);
                }
            }
        }
        if empty {
            return Ok(None);
        }
        // the one-shot call tells zstd the size, so it picks the parameters of that size class
        let mut out = zstd::bulk::compress(&bytes, self.level.min(FAST_LEVEL))?;
        if self.level > FAST_LEVEL && out.len() * REDUNDANT <= bytes.len() {
            out = zstd::bulk::compress(&bytes, self.level)?;
        }
        out.extend(crc32c::crc32c(&out).to_le_bytes());
        Ok(Some(out))
    }

    /// Store one block: output days `t0..t0 + data.len() / frame`, where `t0` is a multiple of
    /// `block_days()` and the block is full unless it is the last one. `data` is time-major,
    /// frames row-major. Chunks are appended to the shard file, then the index is updated.
    pub fn write_days<T: Out>(&self, t0: usize, data: &[T]) -> Res<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        let ([_, ny, nx], [ct, cy, cx]) = (self.shape, self.chunk);
        let (gy, gx) = (ny.div_ceil(cy), nx.div_ceil(cx));
        let block = t0 / ct;
        if t0 % ct != 0 || data.is_empty() || data.len() % (ny * nx) != 0 || data.len() > ct * ny * nx {
            return Err(format!("write_days: not a block (day {t0}, {} values)", data.len()).into());
        }
        let chunks: Vec<Option<Vec<u8>>> =
            (0..gy * gx).into_par_iter().map(|i| self.encode(data, i / gx, i % gx)).collect::<Res<_>>()?;

        self.still_there()?;
        let path = self.shard_path(block / self.shard_blocks);
        std::fs::create_dir_all(path.parent().ok_or("no shard folder")?)?;
        let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        // index: (offset, length) per inner chunk in C order, all ones = not stored; then its crc32c
        let mut index = vec![0xFFu8; self.shard_blocks * self.block_index()];
        if file.metadata()?.len() == 0 {
            file.write_all(&index)?;
            file.write_all(&crc32c::crc32c(&index).to_le_bytes())?;
        } else {
            file.read_exact(&mut index)?;
        }
        let mut at = file.seek(SeekFrom::End(0))?;
        let first = block % self.shard_blocks * gy * gx * 16;
        let mut appended = Vec::new();
        for (entry, chunk) in index[first..first + gy * gx * 16].chunks_exact_mut(16).zip(&chunks) {
            match chunk {
                Some(bytes) => {
                    entry[..8].copy_from_slice(&at.to_le_bytes());
                    entry[8..].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
                    appended.extend_from_slice(bytes);
                    at += bytes.len() as u64;
                }
                None => entry.fill(0xFF),
            }
        }
        file.write_all(&appended)?;
        // only now do readers see the block: its index entries, then the checksum of the index
        file.seek(SeekFrom::Start(first as u64))?;
        file.write_all(&index[first..first + gy * gx * 16])?;
        file.seek(SeekFrom::Start(index.len() as u64))?;
        Ok(file.write_all(&crc32c::crc32c(&index).to_le_bytes())?)
    }

    /// Force the shard files that hold output days `from..to` to disk. To call before
    /// `checkpoint` says that those days are there.
    pub fn sync_days(&self, from: usize, to: usize) -> Res<()> {
        let per_shard = self.chunk[0] * self.shard_blocks;
        for shard in from / per_shard..to.div_ceil(per_shard) {
            // write access: Windows refuses to flush a read-only handle
            std::fs::OpenOptions::new().write(true).open(self.shard_path(shard))?.sync_data()?;
        }
        Ok(())
    }

    /// Replace the values of a one-chunk int32 array made by `put`, in one step.
    pub fn set_i32(&self, name: &str, values: &[i32]) -> Res<()> {
        self.still_there()?;
        let dir = self.root.join(name).join("c");
        std::fs::create_dir_all(&dir)?;
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        replace(&dir.join("0"), &zstd::bulk::compress(&bytes, 3)?)
    }

    pub fn get_i32(&self, name: &str) -> Res<Vec<i32>> {
        match Var::open(&self.store, name).and_then(|v| v.read_all()) {
            Ok(Raw::I32(v)) => Ok(v),
            _ => Err(damaged(&self.root.join(name)).into()),
        }
    }

    /// Store one small array as a single chunk.
    pub fn put<T: Element + Into<FillValue>>(
        &self,
        name: &str,
        dims: &[&str],
        values: Vec<T>,
        dtype: DataType,
        fill: T,
        attrs: Map<String, Value>,
    ) -> Res<()> {
        let shape: Vec<u64> = dims.iter().map(|_| values.len() as u64).collect();
        let mut b = ArrayBuilder::new(shape.clone(), shape.iter().map(|&s| s.max(1)).collect::<Vec<_>>(), dtype, Into::<FillValue>::into(fill));
        b.bytes_to_bytes_codecs(vec![Arc::new(ZstdCodec::new(3, false))]);
        b.dimension_names(Some(dims.iter().copied())).attributes(attrs);
        let array = b.build(self.store.clone(), &format!("/{name}"))?;
        array.store_metadata_opt(&plain())?;
        Ok(array.store_chunk(&vec![0; dims.len()], values)?)
    }

    /// Write the root group: its attributes and zarr-python style inline consolidated metadata.
    /// `written` is the number of days stored so far; `None` marks the store as complete.
    pub fn checkpoint(&self, written: Option<usize>) -> Res<()> {
        let mut attrs = self.attrs.clone();
        if let Some(days) = written {
            attrs.insert(STATUS.into(), json!("incomplete"));
            attrs.insert(DAYS_WRITTEN.into(), json!(days));
        }
        let mut nodes = Map::new();
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            if let Ok(text) = std::fs::read_to_string(entry.path().join("zarr.json")) {
                nodes.insert(entry.file_name().to_string_lossy().into_owned(), serde_json::from_str(&text)?);
            }
        }
        let root = json!({
            "zarr_format": 3, "node_type": "group", "attributes": attrs,
            "consolidated_metadata": {"kind": "inline", "must_understand": false, "metadata": nodes},
        });
        replace(&self.root.join("zarr.json"), serde_json::to_string_pretty(&root)?.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(meta: &str) -> Decode {
        Decode::of(&serde_json::from_str(meta).unwrap(), "v").unwrap()
    }

    /// A stored elevation of a real test set, with the scale_factor that xee
    /// writes; the expected values are what xarray 2025.11 (numpy 2.3.5) decodes.
    #[test]
    fn decoding_matches_xarray() {
        let raw = 215836.94f32 as f64;
        let filled = decode(r#"{"data_type": "float32", "attributes": {"scale_factor": 0.004633127165279166, "_FillValue": "AAAAAAAA+H8="}}"#);
        assert_eq!(filled.apply(raw), 1000.0); // float32 arithmetic
        let plain = decode(r#"{"data_type": "float32", "attributes": {"scale_factor": 0.004633127165279166}}"#);
        assert_eq!(plain.apply(raw), 999.9999784019116); // float64 arithmetic
        let offset = decode(r#"{"data_type": "float64", "attributes": {"scale_factor": 2.0, "add_offset": 1.0}}"#);
        assert_eq!(offset.apply(3.0), 7.0); // scale first
        let none = decode(r#"{"data_type": "float32", "attributes": {"_FillValue": "AAAAAAAA+H8="}}"#);
        assert_eq!(none.apply(-0.0).to_bits(), (-0.0f64).to_bits());
        let refused = |meta: &str| Decode::of(&serde_json::from_str(meta).unwrap(), "v").is_err();
        assert!(refused(r#"{"data_type": "float32", "attributes": {"scale_factor": 2}}"#)); // decoded in integers
        // a fill other than NaN (-9999.0), or any missing_value: xarray would mask it
        assert!(refused(r#"{"data_type": "float32", "attributes": {"_FillValue": "AAAAAICHw8A="}}"#));
        assert!(refused(r#"{"data_type": "int32", "attributes": {"_FillValue": 0}}"#));
        assert!(refused(r#"{"data_type": "float64", "attributes": {"missing_value": 0.0}}"#));
        assert!(refused(r#"{"data_type": "int32", "attributes": {"_Unsigned": "true"}}"#));
    }

    /// Where an update of a store that grows starts, in blocks of 32 days.
    #[test]
    fn growing_recomputes_the_last_days() {
        assert_eq!(grow_from(100, 100, 133, 32), 64); // complete: from the block holding day 92
        assert_eq!(grow_from(64, 133, 134, 32), 64); // stopped before its first block: no step back
        // stopped in its last block after writing day 127 of 133: days 125.. were computed
        // with the newest images of then, so they are computed again
        assert_eq!(grow_from(128, 133, 134, 32), 96);
        assert_eq!(grow_from(5, 5, 6, 32), 0);
    }
}

//! Zarr I/O: cached raw stores in (the reference's `save_original_data` layout), the output store out.

use std::{ops::Range, path::Path, sync::Arc};

use rayon::prelude::*;
use serde_json::{Map, Value, json};
use zarrs::array::{Array, ArrayBuilder, ArrayMetadataOptions, ArraySubset, DataType, Element, ElementOwned, FillValue, codec::ZstdCodec, data_type};
use zarrs::filesystem::FilesystemStore;

use crate::{Res, kernels, time};

struct Var {
    array: Array<FilesystemStore>,
    meta: Value,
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
pub fn read_dem(path: &Path) -> Res<Vec<f64>> {
    let var = Var::open(&open_store(path)?, "elevation")?;
    let (dims, shape, raw) = (var.dims(), var.shape(), var.read_all()?);
    match dims[..] {
        ["lat", "lon"] => Ok((0..shape[0] * shape[1]).map(|i| raw.get(i)).collect()),
        ["lon", "lat"] => Ok((0..shape[0] * shape[1]).map(|i| raw.get(i % shape[0] * shape[1] + i / shape[0])).collect()),
        _ => Err(format!("DEM dims must be (lat, lon), got {dims:?}").into()),
    }
}

/// One sensor's cached raw stores: NDSI values and classes on a lat/lon/time grid (any dim order).
/// Frames are read one input time chunk at a time, so every chunk is decoded exactly once.
pub struct Sensor {
    val: Var,
    cls: Var,
    /// Epoch seconds of every time step, ascending.
    pub secs: Vec<i64>,
    pub lat: Vec<f64>,
    pub lon: Vec<f64>,
    axes: [usize; 3],
    chunk_t: usize,
    first: usize,
    frames: Vec<Option<Vec<f64>>>,
}

impl Sensor {
    pub fn open(values: &Path, classes: &Path) -> Res<Sensor> {
        let (vs, cs) = (open_store(values)?, open_store(classes)?);
        let (val, cls) = (Var::open(&vs, "NDSI_Snow_Cover")?, Var::open(&cs, "NDSI_Snow_Cover_Class")?);
        let dims = val.dims();
        let axis = |n: &str| dims.iter().position(|d| *d == n).ok_or(format!("{}: no {n} dimension", values.display()));
        let axes = [axis("lat")?, axis("lon")?, axis("time")?];
        let secs = read_time(&vs)?;
        if cls.dims() != dims || cls.shape() != val.shape() || read_time(&cs)? != secs {
            return Err(format!("{} and {} are on different grids", values.display(), classes.display()).into());
        }
        let chunk_t = val.meta["chunk_grid"]["configuration"]["chunk_shape"][axes[2]].as_u64().unwrap_or(1) as usize;
        let (lat, lon) = (read_coord(&vs, "lat")?, read_coord(&vs, "lon")?);
        Ok(Sensor { val, cls, secs, lat, lon, axes, chunk_t, first: 0, frames: Vec::new() })
    }

    /// The masked frame of calendar day `day` (days since 1970-01-01), `None` if the sensor has
    /// no image that day. `outside[p]` marks pixels outside the ROI (DEM is NaN).
    pub fn take(&mut self, day: i64, outside: &[bool]) -> Res<Option<Vec<f64>>> {
        let Ok(i) = self.secs.binary_search_by_key(&day, |s| s.div_euclid(time::DAY)) else { return Ok(None) };
        if !(self.first..self.first + self.frames.len()).contains(&i) {
            self.load(i / self.chunk_t, outside)?;
        }
        Ok(self.frames[i - self.first].take())
    }

    fn load(&mut self, block: usize, outside: &[bool]) -> Res<()> {
        let [ay, ax, at] = self.axes;
        let (ny, nx) = (self.lat.len(), self.lon.len());
        let t = block * self.chunk_t..((block + 1) * self.chunk_t).min(self.secs.len());
        let mut shape = [0; 3];
        (shape[ay], shape[ax], shape[at]) = (ny, nx, t.len());
        let ranges: Vec<_> = (0..3).map(|a| if a == at { t.start as u64..t.end as u64 } else { 0..shape[a] as u64 }).collect();
        let (val, cls) = rayon::join(|| self.val.read(&ranges), || self.cls.read(&ranges));
        let (val, cls) = (val?, cls?);
        let strides = [shape[1] * shape[2], shape[2], 1];
        let (sy, sx, st) = (strides[ay], strides[ax], strides[at]);
        self.first = t.start;
        self.frames = (0..t.len())
            .into_par_iter()
            .map(|d| {
                let mut frame = vec![0.0; ny * nx];
                for (y, row) in frame.chunks_exact_mut(nx).enumerate() {
                    for (x, v) in row.iter_mut().enumerate() {
                        let i = y * sy + x * sx + d * st;
                        *v = kernels::masked(val.get(i), cls.get(i), outside[y * nx + x]);
                    }
                }
                Some(frame)
            })
            .collect();
        Ok(())
    }
}

/// Stored element type of the output variable (the reference's `output_dtype`).
pub trait Out: Element + ElementOwned + Copy + Send + Sync + Into<FillValue> + 'static {
    const NAME: &'static str;
    const NAN: Self;
    fn data_type() -> DataType;
    /// Round to nearest even, as numpy's `astype`.
    fn from_f64(v: f64) -> Self;
}

impl Out for half::f16 {
    const NAME: &'static str = "float16";
    const NAN: Self = half::f16::NAN;
    fn data_type() -> DataType {
        data_type::float16()
    }
    fn from_f64(v: f64) -> Self {
        half::f16::from_f64(v)
    }
}

impl Out for f32 {
    const NAME: &'static str = "float32";
    const NAN: Self = f32::NAN;
    fn data_type() -> DataType {
        data_type::float32()
    }
    fn from_f64(v: f64) -> Self {
        v as f32
    }
}

impl Out for f64 {
    const NAME: &'static str = "float64";
    const NAN: Self = f64::NAN;
    fn data_type() -> DataType {
        data_type::float64()
    }
    fn from_f64(v: f64) -> Self {
        v
    }
}

/// Chunking of the data variable, in (time, y, x) elements. One shard is one file.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub chunk: [usize; 3],
    /// Shard shape in chunks; `[1, 1, 1]` writes plain (unsharded) chunks.
    pub shard: [usize; 3],
    pub zstd_level: i32,
}

pub struct Writer {
    store: Arc<FilesystemStore>,
    root: std::path::PathBuf,
    data: Array<FilesystemStore>,
    frame: [u64; 2],
}

/// Array metadata without the `_zarrs` attribute the library adds by default.
fn plain() -> ArrayMetadataOptions {
    ArrayMetadataOptions::default().with_include_zarrs_metadata(false)
}

pub const VAR: &str = "NDSI_Snow_Cover";

impl Writer {
    /// Create `<path>` (a `.zarr` directory, replaced if present) with coordinates and an empty
    /// data variable of `times.len()` days. `yx` are the spatial dimension names.
    pub fn create<T: Out>(
        path: &Path,
        yx: [&str; 2],
        (lat, lon): (&[f64], &[f64]),
        times: &[i64],
        layout: Layout,
        var_attrs: Map<String, Value>,
        coord_attrs: [Map<String, Value>; 4],
    ) -> Res<Writer> {
        if path.exists() {
            std::fs::remove_dir_all(path)?;
        }
        let store = open_store(path)?;
        let [y_attrs, x_attrs, t_attrs, crs_attrs] = coord_attrs;
        let shape = [times.len(), lat.len(), lon.len()];
        let chunk: Vec<u64> = (0..3).map(|a| layout.chunk[a].min(shape[a]).max(1) as u64).collect();
        let mut b = ArrayBuilder::new(shape.map(|s| s as u64).to_vec(), chunk.clone(), T::data_type(), Into::<FillValue>::into(T::NAN));
        if layout.shard != [1, 1, 1] {
            // a shard is a whole number of chunks; it may overhang the array edge
            let shard: Vec<u64> = (0..3).map(|a| chunk[a] * (layout.shard[a] as u64).min((shape[a] as u64).div_ceil(chunk[a]))).collect();
            b = ArrayBuilder::new(shape.map(|s| s as u64).to_vec(), shard, T::data_type(), Into::<FillValue>::into(T::NAN));
            b.subchunk_shape(chunk);
        }
        b.bytes_to_bytes_codecs(vec![Arc::new(ZstdCodec::new(layout.zstd_level, false))]);
        b.dimension_names(Some(["time", yx[0], yx[1]])).attributes(var_attrs);
        let data = b.build(store.clone(), &format!("/{VAR}"))?;
        data.store_metadata_opt(&plain())?;

        let w = Writer { store, root: path.to_path_buf(), data, frame: [lat.len() as u64, lon.len() as u64] };
        w.put(yx[0], &[yx[0]], lat.to_vec(), data_type::float64(), f64::NAN, y_attrs)?;
        w.put(yx[1], &[yx[1]], lon.to_vec(), data_type::float64(), f64::NAN, x_attrs)?;
        // whole days when every time is at midnight (always, for MODIS dailies), else seconds
        let mut t_attrs = t_attrs;
        t_attrs.insert("calendar".into(), json!("proleptic_gregorian"));
        if times.iter().all(|t| t % time::DAY == 0) {
            t_attrs.insert("units".into(), json!("days since 1970-01-01"));
            w.put("time", &["time"], times.iter().map(|t| (t / time::DAY) as i32).collect(), data_type::int32(), 0i32, t_attrs)?;
        } else {
            t_attrs.insert("units".into(), json!("seconds since 1970-01-01"));
            w.put("time", &["time"], times.to_vec(), data_type::int64(), 0i64, t_attrs)?;
        }
        w.put("spatial_ref", &[], vec![0i64], data_type::int64(), 0i64, crs_attrs)?;
        Ok(w)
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
        b.dimension_names(Some(dims.iter().copied())).attributes(attrs);
        let array = b.build(self.store.clone(), &format!("/{name}"))?;
        array.store_metadata_opt(&plain())?;
        Ok(array.store_chunk(&vec![0; dims.len()], values)?)
    }

    /// Store output days `t0..t0 + data.len() / frame` (time-major, row-major frames).
    pub fn write_days<T: Out>(&self, t0: usize, data: &[T]) -> Res<()> {
        let [ny, nx] = self.frame;
        let t = t0 as u64..t0 as u64 + data.len() as u64 / (ny * nx);
        Ok(self.data.store_array_subset(&ArraySubset::new_with_ranges(&[t, 0..ny, 0..nx]), data)?)
    }

    /// Write the root group with `attrs` and zarr-python style inline consolidated metadata.
    pub fn finish(self, attrs: Map<String, Value>) -> Res<()> {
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
        Ok(std::fs::write(self.root.join("zarr.json"), serde_json::to_string_pretty(&root)?)?)
    }
}

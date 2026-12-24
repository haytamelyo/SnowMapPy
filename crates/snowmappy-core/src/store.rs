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

/// Said of saved inputs whose files cannot be read, or do not fit together.
fn unread(dir: &Path, e: crate::Error) -> crate::Error {
    format!("the saved inputs in {} cannot be used, their files may be damaged or no longer there: {e}", dir.display()).into()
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
        let mut cached = Cached::open([&terra, &terra_class], aqua.exists().then_some([&aqua, &aqua_class]), &dem).map_err(|e| unread(dir, e))?;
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
        read_dem(&self.dem).map_err(|e| unread(self.dem.parent().unwrap_or(&self.dem), e))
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
        .map_err(|e| unread(self.dem.parent().unwrap_or(&self.dem), e))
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

/// Opt-in, for `nearest` on whole-number inputs (what MODIS delivers): the numbers 0 to 100 of the
/// float16 result, 255 for a missing pixel (`NAN` here; the reader gets it back as NaN through
/// `_FillValue`). Inputs saved by the Python package hold a 15 as 15.000001 (they are stored divided
/// by a scale factor), which float16 takes for 15. Any other value cannot be stored without loss: it
/// becomes `UINT8_LOSSY` and stops the run. The sign of a zero is not kept.
const UINT8_LOSSY: u8 = 254;
impl Out for u8 {
    const NAME: &'static str = "uint8";
    const NAN: Self = 255;
    const SIZE: usize = 1;
    fn from_f64(v: f64) -> Self {
        let v = <half::f16 as Out>::from_f64(v).to_f64();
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

/// Bytes as every chunk is stored: one zstd frame with a checksum of its content. A reader that
/// takes part of a shard may drop the crc32c of a chunk without a look (zarrs does), and values of
/// a damaged file would then pass for good ones: zstd itself refuses such a frame.
fn squeeze(bytes: &[u8], level: i32) -> std::io::Result<Vec<u8>> {
    let mut zstd = zstd::bulk::Compressor::new(level)?;
    zstd.include_checksum(true)?;
    zstd.compress(bytes)
}

/// Writes the output store. The data variable is one shard file (several along time only when
/// the index would pass `SHARD_ENTRIES`), filled by appending: the index sits at the start of
/// the file and is rewritten after each block of days, so the store can be read at any moment
/// and memory holds one block, never a shard. After each block the root says how many days are
/// stored, so a run that was stopped can go on from its last complete block.
pub struct Writer {
    store: Arc<FilesystemStore>,
    /// The folder it is written in: its place, or one beside it until `settle`.
    root: PathBuf,
    /// The `.zarr` folder the store ends up as.
    place: PathBuf,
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
    /// The identity of the store, and of the result whose place it takes.
    own: Value,
    replaces: Value,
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
    // the new metadata goes through text like the stored one, so that numbers compare equal; chunks
    // with and without a checksum of their own read alike, and results begun before there were any go on
    let text = |v: &Value| serde_json::from_str::<Value>(&v.to_string().replace(r#""checksum":false"#, r#""checksum":true"#)).ok();
    let (root, old, new) = (read(&path.join("zarr.json"))?, text(&read(&path.join(var).join("zarr.json"))?)?, text(array)?);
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

/// Said of a file of a result that cannot be read: what the system says of one that is there (another
/// program has it open, it may not be written), else that it is missing or damaged.
fn unreadable(path: &Path, e: std::io::Error) -> String {
    match e.raw_os_error() {
        Some(_) if e.kind() != std::io::ErrorKind::NotFound => format!("{}: {e}", path.display()),
        _ => damaged(path),
    }
}

/// Said of a result that another program saved at the place of a run.
pub fn another(place: &Path) -> String {
    format!("Another result was saved at {} after this run was asked for, and it was left as it is: start this run again under another name.", place.display())
}

/// What tells a result from any other: the `id` of its root; when it was made, as version 0.0.1 gives
/// every result of one name the same `id`; and when a run last went on with it, as it holds other days
/// since. Null for what there is none of.
pub fn who(attrs: &Value) -> Value {
    json!([attrs["id"], attrs["date_created"], attrs["date_modified"]])
}

/// The identity (`who`) of the store at a place.
pub fn identity(store: &Path) -> Value {
    who(&read(&store.join("zarr.json")).unwrap_or_default()["attributes"])
}

/// Said of a result that cannot give way to a new one.
fn held(path: &Path, e: std::io::Error) -> String {
    format!("{} cannot be replaced: close the programs that have it open, and check that you may write there ({e})", path.display())
}

/// The folder that this process alone puts beside `path`: `<name>.snowmappy-<what>-<process>`.
fn beside(path: &Path, what: &str) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{name}.snowmappy-{what}-{}", std::process::id()))
}

/// Such folders beside `path`, as processes that were killed leave them.
fn left(path: &Path, what: &str) -> Vec<PathBuf> {
    let start = format!("{}.snowmappy-{what}-", path.file_name().unwrap_or_default().to_string_lossy());
    let ours = |p: &PathBuf| p.file_name().is_some_and(|n| n.to_string_lossy().strip_prefix(&start).is_some_and(|process| process.parse::<u32>().is_ok()));
    path.parent().into_iter().flat_map(std::fs::read_dir).flatten().flatten().map(|e| e.path()).filter(ours).collect()
}

/// Give a result that was moved aside its place back. A program that has opened it meanwhile gets
/// half a minute to let go of it: under another name the result would seem lost.
fn put_back(aside: &Path, place: &Path) -> Res<()> {
    if (0..14).any(|_| rename(aside, place).is_ok()) {
        return Ok(());
    }
    rename(aside, place).map_err(|e| {
        format!("{} cannot be replaced: another program has it open, and it is whole but named {} now. Close that program, then resume the run, or give the folder its name back ({e})", place.display(), aside.display()).into()
    })
}

/// Put the result of `place` back when the run that was replacing it was killed after moving it
/// aside and before its own was there. With a result there it has given way, and goes.
pub fn restore(place: &Path) -> Res<()> {
    for aside in left(place, "old") {
        if !place.exists() {
            put_back(&aside, place)?;
        } else if place.join("zarr.json").is_file() {
            give_up(&aside, &beside(place, "new"));
        }
    }
    Ok(())
}

/// Delete a result that has given way, under the name `going` of what is never put back: a process
/// killed half way has left no whole result then.
fn give_up(aside: &Path, going: &Path) {
    let _ = rename(aside, going).and_then(|()| std::fs::remove_dir_all(going));
}

/// A run that ends before its first days are safe leaves nothing beside the result it was to replace.
impl Drop for Writer {
    fn drop(&mut self) {
        if self.unsettled() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

impl Writer {
    /// Create a `.zarr` folder with coordinates and an empty data variable of `times.len()`
    /// days, and return it with 0. An existing Zarr store at the path is replaced, but only once
    /// the new one has days: until `settle` the new one is written beside it. Anything else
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
            json!({"name": "zstd", "configuration": {"level": layout.zstd_level, "checksum": true}}),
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
        // what killed runs left beside this place: a result moved aside, and first days that were not safe yet
        restore(path)?;
        for folder in left(path, "new") {
            let _ = std::fs::remove_dir_all(folder);
        }
        let found = if resume { stored(path, var, &array, &attrs, layout.grow) } else { None };
        let replaces = found.is_none() && path.exists();
        if replaces {
            if !path.join("zarr.json").is_file() && !path.join(".zgroup").is_file() {
                return Err(if resume { damaged(&path.join("zarr.json")) } else { format!("{} exists and is not a Zarr store; not overwriting it", path.display()) }.into());
            }
            // a resume replaces nothing but a store just begun: its root has no attributes yet
            let begun = path.join("zarr.json").is_file() && read(&path.join("zarr.json")).is_none_or(|root| root["attributes"].is_null());
            if resume && !begun {
                return Err(format!("{}: the result does not match this run (another run may have replaced it): nothing was changed", path.display()).into());
            }
            // one that could not give way later is said now, before any work: it is moved and put back
            let aside = beside(path, "old");
            rename(path, &aside).map_err(|e| held(path, e))?;
            put_back(&aside, path)?;
        }
        let root = if replaces { beside(path, "new") } else { path.to_path_buf() };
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
        let (own, replaces) = (who(&json!(attrs)), identity(path));
        let w = Writer { store: open_store(&root)?, root, place: path.to_path_buf(), var: var.into(), shape, chunk, shard_blocks, level, time_last, attrs, own, replaces };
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
            // leaves a store that says what it holds; both wait until every file can be written
            let files = w.shards(kept)?;
            w.checkpoint(Some(kept))?;
            w.rewind(kept, files)?;
            replace(&path.join(var).join("zarr.json"), serde_json::to_string_pretty(&array)?.as_bytes())?;
            put_time(&w)?;
            return Ok((w, kept));
        }
        // a root from the first moment: a run stopped right here leaves a store, not an unknown folder
        std::fs::create_dir_all(&w.root)?;
        std::fs::write(w.root.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group"}"#)?;
        std::fs::create_dir_all(w.root.join(var))?;
        std::fs::write(w.root.join(var).join("zarr.json"), serde_json::to_string_pretty(&array)?)?;
        w.put(yx[0], &[yx[0]], lat.to_vec(), data_type::float64(), f64::NAN, y_attrs)?;
        w.put(yx[1], &[yx[1]], lon.to_vec(), data_type::float64(), f64::NAN, x_attrs)?;
        put_time(&w)?;
        w.put("spatial_ref", &[], vec![0i64], data_type::int64(), 0i64, crs_attrs)?;
        Ok((w, 0))
    }

    /// Whether the store is still written beside the result it is to replace.
    pub fn unsettled(&self) -> bool {
        self.root != self.place
    }

    /// Take the place of the result that was there. To call once days are safe on the disk
    /// (`checkpoint`): a run that is stopped, fails or is killed before that costs nothing.
    pub fn settle(&mut self) -> Res<()> {
        if !self.unsettled() {
            return Ok(());
        }
        let aside = beside(&self.place, "old");
        // it may be gone by now: moved or deleted while the first days were made
        let there = self.place.exists();
        if there {
            // or another one was saved there: this run was not asked to replace that
            if identity(&self.place) != self.replaces {
                return Err(another(&self.place).into());
            }
            rename(&self.place, &aside).map_err(|e| held(&self.place, e))?;
        }
        if let Err(e) = rename(&self.root, &self.place) {
            if there {
                put_back(&aside, &self.place)?;
            }
            return Err(held(&self.place, e).into());
        }
        give_up(&aside, &self.root);
        // the table of counters beside a run's result told of its days
        if self.place.extension().is_some_and(|e| e == "zarr") {
            let mut table = self.place.with_extension("").into_os_string();
            table.push("_pixel_counters.csv");
            let _ = std::fs::remove_file(table);
        }
        self.root = self.place.clone();
        self.store = open_store(&self.root)?;
        Ok(())
    }

    /// Before anything is written: a result that was moved or deleted while the run worked is not
    /// begun again (it would hold the last days only), and one that another program saved in its
    /// place is not written in.
    fn still_there(&self) -> Res<()> {
        if !self.root.join("zarr.json").is_file() {
            return Err(format!("{} is no longer there: it was moved or deleted while the run worked, or its drive was disconnected. Put it back and resume the run, or start a new one", self.root.display()).into());
        }
        // a store just begun has no identity yet, one gone on with the date of before until its first checkpoint
        let there = identity(&self.root);
        if there != json!([null, null, null]) && (0..2).any(|i| there[i] != self.own[i]) {
            return Err(another(&self.root).into());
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

    /// The shard files, open for writing, none where a file only later days need is not there: an error
    /// when one of the first `days` days is missing, or another program lets nobody write in one.
    fn shards(&self, days: usize) -> Res<Vec<Option<std::fs::File>>> {
        let per_shard = self.chunk[0] * self.shard_blocks;
        let open = |shard: usize| {
            let path = self.shard_path(shard);
            match std::fs::OpenOptions::new().read(true).write(true).open(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && shard * per_shard >= days => Ok(None),
                file => file.map(Some).map_err(|e| unreadable(&path, e).into()),
            }
        };
        (0..self.shape[0].div_ceil(per_shard)).map(open).collect()
    }

    /// Forget everything after the first `days` days (whole blocks) in the `shards`: the index entries and
    /// the bytes a stopped run left behind, so that the next block lands where it would have in one go.
    fn rewind(&self, days: usize, shards: Vec<Option<std::fs::File>>) -> Res<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        let per_block = self.block_index();
        for (shard, file) in shards.into_iter().enumerate() {
            let Some(mut file) = file else { continue };
            let path = self.shard_path(shard);
            let kept = days.div_ceil(self.chunk[0]).saturating_sub(shard * self.shard_blocks).min(self.shard_blocks);
            if kept == 0 {
                drop(file);
                std::fs::remove_file(&path)?;
                continue;
            }
            let mut index = vec![0u8; self.shard_blocks * per_block];
            file.read_exact(&mut index).map_err(|e| unreadable(&path, e))?;
            index[kept * per_block..].fill(0xFF);
            let head = index.len() as u64 + 4;
            let mut end = head;
            for entry in index[..kept * per_block].chunks_exact(16).filter(|e| e.iter().any(|b| *b != 0xFF)) {
                let (at, len) = (u64::from_le_bytes(entry[..8].try_into()?), u64::from_le_bytes(entry[8..].try_into()?));
                end = end.max(at.saturating_add(len));
                if at < head || end > file.metadata()?.len() {
                    return Err(damaged(&path).into());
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
        let mut out = squeeze(&bytes, self.level.min(FAST_LEVEL))?;
        if self.level > FAST_LEVEL && out.len() * REDUNDANT <= bytes.len() {
            out = squeeze(&bytes, self.level)?;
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

    /// Replace the values of a one-chunk int32 array made by `put`: in one step, or in two when their
    /// number is another one (a store that grows).
    pub fn set_i32(&self, name: &str, values: &[i32]) -> Res<()> {
        self.still_there()?;
        let (dir, length) = (self.root.join(name), json!([values.len()]));
        let meta = dir.join("zarr.json");
        let mut array = read(&meta).ok_or_else(|| damaged(&meta))?;
        if array["shape"] != length {
            array["chunk_grid"]["configuration"]["chunk_shape"] = length.clone();
            array["shape"] = length;
            replace(&meta, serde_json::to_string_pretty(&array)?.as_bytes())?;
        }
        std::fs::create_dir_all(dir.join("c"))?;
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        replace(&dir.join("c").join("0"), &squeeze(&bytes, 3)?)
    }

    /// The values `set_i32` stored last, as many as there are: a run killed between its two steps
    /// has left another length in the metadata.
    pub fn get_i32(&self, name: &str) -> Res<Vec<i32>> {
        let bytes = std::fs::read(self.root.join(name).join("c").join("0")).and_then(|chunk| zstd::decode_all(&chunk[..]));
        let bytes = bytes.map_err(|e| unreadable(&self.root.join(name), e))?;
        Ok(bytes.as_chunks().0.iter().map(|v| i32::from_le_bytes(*v)).collect())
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
        b.bytes_to_bytes_codecs(vec![Arc::new(ZstdCodec::new(3, true))]);
        b.dimension_names(Some(dims.iter().copied())).attributes(attrs);
        let array = b.build(self.store.clone(), &format!("/{name}"))?;
        // in one step: a run killed here goes on only if it can read what is there
        std::fs::create_dir_all(self.root.join(name))?;
        replace(&self.root.join(name).join("zarr.json"), &serde_json::to_vec_pretty(&array.metadata_opt(&plain()))?)?;
        Ok(array.store_chunk(&vec![0; dims.len()], values)?)
    }

    /// Write the root group: its attributes and zarr-python style inline consolidated metadata.
    /// `written` is the number of days stored so far; `None` marks the store as complete.
    pub fn checkpoint(&self, written: Option<usize>) -> Res<()> {
        self.still_there()?;
        let mut attrs = self.attrs.clone();
        if let Some(days) = written {
            attrs.insert(STATUS.into(), json!("incomplete"));
            attrs.insert(DAYS_WRITTEN.into(), json!(days));
        }
        let mut nodes = Map::new();
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            let meta = entry.path().join("zarr.json");
            if meta.is_file() {
                nodes.insert(entry.file_name().to_string_lossy().into_owned(), read(&meta).ok_or_else(|| damaged(&meta))?);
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

    /// A store of `days` days of 2 x 3 pixels at `path`, begun or gone on with, and the days it holds.
    fn create(path: &Path, days: usize, id: &str, resume: bool) -> Res<(Writer, usize)> {
        let times: Vec<i64> = (0..days as i64).map(|d| d * time::DAY).collect();
        let layout = Layout { chunk: [4, 2, 3], zstd_level: 3, time_last: false, grow: false };
        let attrs = (Map::new(), std::array::from_fn(|_| Map::new()), json!({"id": id, "snowmappy_config": "{}"}).as_object().unwrap().clone());
        Writer::create::<f32>((path, VAR, ["lat", "lon"], (&[1.0, 0.0], &[0.0, 1.0, 2.0]), &times, layout, attrs, resume))
    }

    fn begin(path: &Path, days: usize, id: &str) -> Res<Writer> {
        Ok(create(path, days, id, false)?.0)
    }

    /// A result gives way to a new one only once that one has days on disk, and a run that ends
    /// before, or was killed before, leaves nothing beside it. What a person has there stays.
    #[test]
    fn a_result_stays_until_the_next_one_has_days() {
        let dir = std::env::temp_dir().join(format!("snowstore-{}", std::process::id()));
        let path = dir.join("a.b.zarr");
        let id = || identity(&path)[0].clone();
        let there = || {
            let mut names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        let alone = ["a.b.zarr", "a.b.zarr.new-2019", "a.b.zarr.snowmappy-new-2019.zarr"]; // two of a person
        for folder in [alone[1], alone[2], "a.b.zarr.snowmappy-new-1"] {
            std::fs::create_dir_all(dir.join(folder).join(VAR)).unwrap(); // the last of a killed run
        }
        let mut first = begin(&path, 4, "first").unwrap();
        assert!(!first.unsettled() && there() == alone, "nothing to replace: written in its place");
        first.write_days(0, &[1f32; 24]).unwrap();
        first.checkpoint(None).unwrap();
        first.settle().unwrap();

        let stopped = begin(&path, 8, "stopped").unwrap();
        stopped.write_days(0, &[2f32; 24]).unwrap();
        assert!(stopped.unsettled() && there().len() == alone.len() + 1);
        drop(stopped);
        assert!(id() == "first" && there() == alone);

        let mut second = begin(&path, 8, "second").unwrap();
        second.write_days(0, &[3f32; 24]).unwrap();
        second.checkpoint(Some(4)).unwrap();
        assert_eq!(id(), "first");
        second.settle().unwrap();
        assert!(id() == "second" && there() == alone);
        second.write_days(4, &[4f32; 24]).unwrap(); // and goes on in its place
        second.checkpoint(None).unwrap();
        drop(second);
        let Raw::F32(all) = Var::open(&open_store(&path).unwrap(), VAR).unwrap().read_all().unwrap() else { panic!("float32") };
        assert_eq!(all, [[3f32; 24], [4f32; 24]].concat());

        // a run killed between the two moves: what it had moved aside gets its place back, unless one is there
        let aside = dir.join("a.b.zarr.snowmappy-old-1");
        std::fs::rename(&path, &aside).unwrap();
        restore(&path).unwrap();
        assert!(id() == "second" && there() == alone);
        std::fs::create_dir(&aside).unwrap();
        restore(&path).unwrap();
        assert!(id() == "second" && there() == alone, "one that has given way goes");

        // what another program saves there meanwhile is not this run's to replace, nor to write in
        let save_another = |name: &str| {
            let mut other = begin(&dir.join("other.zarr"), 8, name).unwrap();
            other.write_days(0, &[9f32; 24]).unwrap();
            other.checkpoint(None).unwrap();
            other.settle().unwrap();
            let _ = std::fs::remove_dir_all(&path);
            std::fs::rename(dir.join("other.zarr"), &path).unwrap();
        };
        let refused = |done: Res<()>| assert!(done.unwrap_err().to_string().contains("Another result was saved"));
        let mut third = begin(&path, 8, "third").unwrap();
        third.write_days(0, &[5f32; 24]).unwrap();
        third.checkpoint(Some(4)).unwrap();
        save_another("later");
        refused(third.settle());
        drop(third);
        assert!(id() == "later" && there() == alone);
        let mut fourth = begin(&path, 8, "fourth").unwrap();
        fourth.write_days(0, &[6f32; 24]).unwrap();
        fourth.put("n", &["time"], vec![0i32; 8], data_type::int32(), 0, Map::new()).unwrap();
        fourth.checkpoint(Some(4)).unwrap();
        fourth.settle().unwrap();
        save_another("last");
        refused(fourth.write_days(4, &[6f32; 24]));
        refused(fourth.set_i32("n", &[1; 8]));
        refused(fourth.checkpoint(None));
        assert!(id() == "last" && read(&path.join("zarr.json")).unwrap()["attributes"][STATUS].is_null());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A run killed while the counters of a store that grows take their new length goes on.
    #[test]
    fn counters_outlive_a_kill() {
        let dir = std::env::temp_dir().join(format!("snowcount-{}", std::process::id()));
        let writer = begin(&dir.join("n.zarr"), 8, "n").unwrap();
        writer.put("n", &["time"], vec![0i32; 3], data_type::int32(), 0, Map::new()).unwrap();
        writer.set_i32("n", &[1, 2, 3]).unwrap();
        let chunk = dir.join("n.zarr").join("n").join("c").join("0");
        let before = std::fs::read(&chunk).unwrap();
        writer.set_i32("n", &[1, 2, 3, 0]).unwrap();
        let stored = || match Var::open(&writer.store, "n").and_then(|v| v.read_all()) {
            Ok(Raw::I32(v)) => Some(v),
            _ => None,
        };
        assert!(stored() == Some(vec![1, 2, 3, 0]) && writer.get_i32("n").unwrap() == [1, 2, 3, 0]);
        std::fs::write(&chunk, before).unwrap(); // killed between the two steps
        assert!(stored().is_none() && writer.get_i32("n").unwrap() == [1, 2, 3]);
        std::fs::remove_file(&chunk).unwrap();
        assert!(writer.get_i32("n").unwrap_err().to_string().contains("missing or damaged"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A result that another program has open is not called damaged: the run goes on once it is closed.
    #[test]
    #[cfg(windows)]
    fn a_result_in_use_is_not_damaged() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("snowinuse-{}", std::process::id()));
        let path = dir.join("open.zarr");
        let writer = begin(&path, 8, "open").unwrap();
        writer.write_days(0, &[1f32; 24]).unwrap();
        writer.checkpoint(Some(4)).unwrap();
        let file = writer.shard_path(0);
        let said = || create(&path, 8, "later", true).err().map(|e| e.to_string());
        let reader = std::fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap(); // lets others read only
        assert!(said().unwrap().contains("(os error 32)"));
        drop(reader);
        assert_eq!(said(), None);
        std::fs::remove_file(&file).unwrap();
        assert!(said().unwrap().contains("missing or damaged"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A result begun before the chunks had a checksum of their own is gone on with.
    #[test]
    fn a_result_without_checksums_goes_on() {
        let dir = std::env::temp_dir().join(format!("snowolder-{}", std::process::id()));
        let path = dir.join("older.zarr");
        let older = begin(&path, 8, "older").unwrap();
        older.write_days(0, &[1f32; 24]).unwrap();
        older.checkpoint(Some(4)).unwrap();
        let array = path.join(VAR).join("zarr.json");
        let (with, without) = (std::fs::read_to_string(&array).unwrap(), |t: &str| t.replace(r#""checksum": true"#, r#""checksum": false"#));
        assert!(without(&with) != with);
        std::fs::write(&array, without(&with)).unwrap();
        assert_eq!(create(&path, 8, "later", true).unwrap().1, 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// One turned bit anywhere in the stored values is an error, also for a reader that takes
    /// part of the file, never other values.
    #[test]
    fn damage_is_refused() {
        let dir = std::env::temp_dir().join(format!("snowbits-{}", std::process::id()));
        let path = dir.join("bits.zarr");
        let writer = begin(&path, 4, "bits").unwrap();
        let days: Vec<f32> = (0..24).map(|i| (i * i % 101) as f32).collect();
        writer.write_days(0, &days).unwrap();
        writer.checkpoint(None).unwrap();
        let (file, var) = (writer.shard_path(0), Var::open(&writer.store, VAR).unwrap());
        let part = || match var.read(&[1..3, 0..2, 1..3]) {
            Ok(Raw::F32(v)) => Some(v),
            _ => None,
        };
        let (good, whole) = (part().unwrap(), std::fs::read(&file).unwrap());
        let start = writer.block_index() + 4; // after the index of the shard and its crc32c
        for at in start..whole.len() {
            let mut bad = whole.clone();
            bad[at] ^= 1 << (at % 8);
            std::fs::write(&file, bad).unwrap();
            assert!(part().is_none_or(|v| v == good), "byte {at} of {}, one bit turned, is read as other values", whole.len());
        }
        std::fs::remove_dir_all(&dir).unwrap();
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

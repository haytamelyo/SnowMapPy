//! Zarr I/O: cached raw stores in (the reference's `save_original_data` layout), the output store out.

use std::{ops::Range, path::Path, sync::Arc};

use rayon::prelude::*;
use serde_json::{Map, Value, json};
use zarrs::array::{Array, ArrayBuilder, ArrayMetadataOptions, ArraySubset, DataType, Element, FillValue, codec::ZstdCodec, data_type};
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
}

/// Mask one chunk's values and put them into the band's frames, a row of one day at a time.
fn fill<V: Num, C: Num>(val: &[V], cls: &[C], band: &mut [&mut [f64]], t: &Tile) {
    let [sy, sx, st] = t.stride;
    for y in 0..t.rows {
        let at = y * t.nx + t.x0;
        let outside = &t.outside[at..at + t.cols];
        for (k, &f) in t.slot.iter().enumerate() {
            let src = y * sy + (t.t0 + k) * st;
            let cells = val[src..].iter().step_by(sx).zip(cls[src..].iter().step_by(sx)).zip(outside);
            for (dst, ((v, c), &out)) in band[f][at..at + t.cols].iter_mut().zip(cells) {
                let v = kernels::masked(v.f(), c.f(), out);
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
pub struct Sensor {
    val: Var,
    cls: Var,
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
        Ok(Sensor { val, cls, secs, days, lat, lon, axes, chunk })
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
                    };
                    typed!(&val, v => typed!(&cls, c => fill(v, c, &mut band, &tile)));
                }
            }
            Ok(())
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

/// Storage of the data variable: inner chunk in (time, y, x) elements, zstd level, and whether
/// a chunk's bytes are stored time-last (the `transpose` codec) instead of in dimension order.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub chunk: [usize; 3],
    pub zstd_level: i32,
    pub time_last: bool,
}

/// Most inner chunks in one shard file: bounds the shard index at 2 MB.
const SHARD_ENTRIES: usize = 131_072;

/// Every chunk is first compressed at this fast zstd level. Only chunks it shrinks at least
/// `REDUNDANT` times are compressed again at `Layout::zstd_level`. Real snow cover is that
/// redundant (the 5th percentile of stored chunks of three basins is above 20 times) and a strong
/// level costs little there; on noise-like data a strong level costs 20 times the time for a
/// few percent (measured with bench/layout_study.py). Readers see plain zstd frames.
const FAST_LEVEL: i32 = 3;
const REDUNDANT: usize = 8;

/// Writes the output store. The data variable is one shard file (several along time only when
/// the index would pass `SHARD_ENTRIES`), filled by appending: the index sits at the start of
/// the file and is rewritten after each block of days, so the store can be read at any moment
/// and memory holds one block, never a shard.
pub struct Writer {
    store: Arc<FilesystemStore>,
    root: std::path::PathBuf,
    /// Days, rows, columns.
    shape: [usize; 3],
    /// Inner chunk: days, rows, columns.
    chunk: [usize; 3],
    /// Blocks of `chunk[0]` days per shard file.
    shard_blocks: usize,
    level: i32,
    time_last: bool,
}

/// Array metadata without the `_zarrs` attribute the library adds by default.
fn plain() -> ArrayMetadataOptions {
    ArrayMetadataOptions::default().with_include_zarrs_metadata(false)
}

pub const VAR: &str = "NDSI_Snow_Cover";

impl Writer {
    /// Create `<path>` (a `.zarr` directory) with coordinates and an empty data variable of
    /// `times.len()` days. An existing Zarr store at `path` is replaced; anything else there is
    /// an error, so a wrong path never deletes other data. `yx` are the spatial dimension names.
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
            if !path.join("zarr.json").is_file() && !path.join(".zgroup").is_file() {
                return Err(format!("{} exists and is not a Zarr store; not overwriting it", path.display()).into());
            }
            std::fs::remove_dir_all(path)?;
        }
        let store = open_store(path)?;
        let [y_attrs, x_attrs, t_attrs, crs_attrs] = coord_attrs;
        let shape = [times.len(), lat.len(), lon.len()];
        let chunk: [usize; 3] = std::array::from_fn(|a| layout.chunk[a].clamp(1, shape[a].max(1)));
        // a shard is a whole number of inner chunks; it may overhang the array edge
        let grid: [usize; 3] = std::array::from_fn(|a| shape[a].div_ceil(chunk[a]).max(1));
        let shard_blocks = (SHARD_ENTRIES / (grid[1] * grid[2])).clamp(1, grid[0]);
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
            "fill_value": "NaN",
            "codecs": [{"name": "sharding_indexed", "configuration": {
                "chunk_shape": chunk, "codecs": codecs,
                "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
                "index_location": "start",
            }}],
            "attributes": var_attrs, "dimension_names": ["time", yx[0], yx[1]],
        });
        std::fs::create_dir_all(path.join(VAR))?;
        std::fs::write(path.join(VAR).join("zarr.json"), serde_json::to_string_pretty(&array)?)?;

        let w = Writer { store, root: path.to_path_buf(), shape, chunk, shard_blocks, level: layout.zstd_level, time_last: layout.time_last };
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

    /// Days per block: `write_days` takes one block at a time.
    pub fn block_days(&self) -> usize {
        self.chunk[0]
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
                empty &= src.iter().all(|v| v != v);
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

        let dir = self.root.join(VAR).join("c").join((block / self.shard_blocks).to_string()).join("0");
        std::fs::create_dir_all(&dir)?;
        let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("0"))?;
        // index: (offset, length) per inner chunk in C order, all ones = not stored; then its crc32c
        let mut index = vec![0xFFu8; self.shard_blocks * gy * gx * 16];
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
        file.write_all(&crc32c::crc32c(&index).to_le_bytes())?;
        Ok(())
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

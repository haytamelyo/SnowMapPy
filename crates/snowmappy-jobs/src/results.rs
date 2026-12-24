//! Reading a result back, for maps and for agents: what a store holds, one day as a
//! picture, one pixel as a series, the region day by day; and saving days as a GeoTIFF or a
//! NetCDF file, the region's series or a pixel as a CSV file, the fractional snow cover as a
//! Zarr store of its own. Nothing here defines or changes a stored value: fractional snow cover
//! and areas are computed from the stored values for display and export, never written back.

use std::io::{Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use rayon::prelude::*;
use serde_json::{Value, json};
use snowmappy_core::store::{self, Layout, Writer, grows};
use snowmappy_core::{Res, meta, time};
use zarrs::array::{Array, ArraySubset};
use zarrs::filesystem::FilesystemStore;

/// Colours of snow cover 0, 25, 50, 75 and 100 %: one hue, light to dark. The picture and the
/// legend both come from this table.
pub const SCALE: [[u8; 3]; 5] = [[0xe4, 0xe6, 0xf7], [0xb4, 0xbb, 0xee], [0x73, 0x84, 0xe2], [0x2f, 0x40, 0xd5], [0x14, 0x1b, 0x6e]];
/// Web Mercator ends here; a picture never reaches past it.
const MERCATOR_LIMIT: f64 = 85.051_128;

/// An output store, open for reading. It may still be growing: a run writes it block by block.
pub struct Store {
    path: PathBuf,
    data: Array<FilesystemStore>,
    files: Arc<FilesystemStore>,
    /// The root group's metadata: attributes and the metadata of every array.
    root: Value,
    var: String,
    lat: Vec<f64>,
    lon: Vec<f64>,
    /// Size of a pixel in degrees, both positive.
    step: [f64; 2],
    /// Days since 1970-01-01, one per time step.
    days: Vec<i64>,
    /// Time steps that hold data so far.
    written: usize,
}

/// One day drawn for a Web Mercator map: `width x height` palette indices, north at the top
/// (0 to 100 for the value, `MISSING` for no value), and the edges the picture covers.
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub index: Vec<u8>,
    /// West, south, east, north in degrees.
    pub bounds: [f64; 4],
}
const MISSING: u8 = 101;
/// Kilometres in one degree of a great circle, on a sphere of the Earth's mean radius.
const KM_PER_DEGREE: f64 = 111.195;

/// How snow is read from a stored value (NDSI in percent). A pixel is under snow from
/// `threshold` up (NDSI on 0 to 1), never where the stored value is 0, which is how the MODIS
/// product writes "no snow". As whole pixels it then counts whole; with a curve, for the
/// fraction of it under snow (fractional snow cover): `intercept + slope * NDSI`, or with a
/// rate `intercept + slope * exp(rate * NDSI)`, kept in 0 to 1.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Snow {
    pub threshold: f64,
    pub curve: Option<Curve>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Curve {
    pub intercept: f64,
    pub slope: f64,
    pub rate: Option<f64>,
}

impl Snow {
    /// From `{"threshold": 0.4}`, or with `"intercept"` and `"slope"` (and `"rate"` for an
    /// exponential) for a fraction.
    pub fn from_json(ask: &Value) -> Res<Snow> {
        let number = |name: &str| ask[name].as_f64().filter(|v| v.is_finite());
        let threshold = number("threshold").filter(|t| (0.0..=1.0).contains(t)).ok_or("the NDSI threshold must be a number from 0 to 1")?;
        let curve = match (&ask["intercept"], &ask["slope"], &ask["rate"]) {
            (Value::Null, Value::Null, Value::Null) => None,
            (.., rate) => Some(Curve {
                intercept: number("intercept").ok_or("the intercept must be a number")?,
                slope: number("slope").ok_or("the slope must be a number")?,
                rate: if rate.is_null() { None } else { Some(number("rate").ok_or("the rate must be a number")?) },
            }),
        };
        Ok(Snow { threshold, curve })
    }

    /// Whether a stored value counts as snow: from the threshold up, and above 0.
    pub fn is_snow(&self, stored: f32) -> bool {
        let ndsi = f64::from(stored) / 100.0;
        ndsi > 0.0 && ndsi >= self.threshold
    }

    /// The share of a pixel under snow, 0 to 1; NaN where the pixel has no value.
    pub fn fraction(&self, stored: f32) -> f64 {
        let ndsi = f64::from(stored) / 100.0;
        match self.curve {
            _ if ndsi.is_nan() => f64::NAN,
            _ if !self.is_snow(stored) => 0.0,
            None => 1.0,
            Some(c) => (c.intercept + c.slope * c.rate.map_or(ndsi, |rate| (rate * ndsi).exp())).clamp(0.0, 1.0),
        }
    }

    /// The fraction in percent, as every saved file of fractional snow cover holds it.
    pub fn percent(&self, stored: f32) -> f32 {
        (self.fraction(stored) * 100.0) as f32
    }

    /// The reading in words, for the files it is written into.
    pub fn describe(&self) -> String {
        let curve = match self.curve {
            None => return format!("100 % from NDSI {} up, else 0", self.threshold),
            Some(Curve { intercept, slope, rate: None }) => format!("{intercept} + {slope} * NDSI"),
            Some(Curve { intercept, slope, rate: Some(rate) }) => format!("{intercept} + {slope} * exp({rate} * NDSI)"),
        };
        format!("{curve} from NDSI {} up, else 0; NDSI on 0 to 1; kept in 0 to 1 and saved in percent", self.threshold)
    }
}

/// The region over the days written so far, read both ways from one `Snow`: as whole pixels
/// (`Snow::is_snow`) and as fractional snow cover (`Snow::fraction`).
pub struct Region {
    /// Per day: the mean of the stored values (none on a day without any), the area of the
    /// pixels that hold a value, the area under snow as whole pixels, and as each pixel's snow
    /// fraction, in km2; the mean snow fraction of the pixels with a value, in percent (none on
    /// a day without any), and the pixels with a snow fraction above 0.
    pub mean: Vec<Option<f64>>,
    pub valued_km2: Vec<f64>,
    pub snow_km2: Vec<f64>,
    pub fsc_km2: Vec<f64>,
    pub mean_fsc: Vec<Option<f64>>,
    pub fsc_pixels: Vec<u64>,
    /// Per pixel: the days it holds a value, and those of them under snow.
    valued_days: Vec<u32>,
    snow_days: Vec<u32>,
    /// The pixel with the highest mean value over its days with one: longitude, latitude.
    pub top: Option<[f64; 2]>,
}

impl Region {
    pub fn series(&self) -> Value {
        json!({"mean": self.mean, "valued_km2": self.valued_km2, "snow_km2": self.snow_km2, "fsc_km2": self.fsc_km2, "top": self.top})
    }
}

/// The columns a region CSV can hold, in the order they are written: the date, what `region`
/// gives, then the run's pixel counts. Without a choice, the first five.
pub const REGION_COLUMNS: [&str; 12] = [
    "date", "mean_ndsi_snow_cover", "area_with_value_km2", "area_under_snow_km2", "share_under_snow_percent", "fsc_area_km2", "mean_fsc_percent",
    "snow_cover_area_km2", "n_pixels_roi", "n_missing_initial", "n_filled_spatial", "n_filled_temporal",
];
/// Area counted for each pixel with snow in `snow_cover_area_km2`: 500 m x 500 m, the nominal
/// MODIS pixel, whatever the pixel's true area.
const SNOW_PIXEL_KM2: f64 = 0.25;
/// The variable of a store of fractional snow cover (`Store::fsc_zarr`), and its name in words.
const FSC: &str = "fractional_snow_cover";
const FSC_NAME: &str = "Fractional snow cover from the gap-filled NDSI snow cover";
/// Its name in the CF conventions.
const FSC_CF: &str = "surface_snow_area_fraction";
/// Fractional snow cover is saved with this zstd level, as the runs save the NDSI.
const FSC_ZSTD_LEVEL: i32 = 15;
/// Most values decoded in one read (about 256 MB as float32).
const BLOCK: usize = 64_000_000;
/// Most bytes of values, before compression, in one GeoTIFF: the format places everything
/// with 32-bit offsets (4.29 GB), and what is left over is room for the directory.
const TIFF_LIMIT: usize = 4_000_000_000;

/// Most values of a coordinate or a counter: a century of days, or a grid far finer than any here.
const COLUMN_LIMIT: u64 = 10_000_000;
/// Most pixels of a grid. The whole world in MODIS pixels has 3.7 times as many.
const GRID_LIMIT: usize = 1_000_000_000;

/// Said of a result whose files cannot be read.
fn unreadable(here: &Path, e: impl std::fmt::Display) -> String {
    let (here, said) = (here.display(), e.to_string());
    match said.contains("(os error ") {
        true => format!("{here} cannot be read: check that its drive is connected ({said})"),
        false => format!("{here} is damaged or was copied only in part: some of its files cannot be read. Copy it again whole, or make the run again ({said})"),
    }
}

/// A small array as numbers, whatever integer or float type it is stored in.
fn column(files: &Arc<FilesystemStore>, root: &Value, name: &str) -> Res<Vec<f64>> {
    let array = Array::open(files.clone(), &format!("/{name}")).map_err(|e| format!("{name}: {e}"))?;
    // memory is taken for the size the file gives: an absurd one would end the program
    if array.shape().iter().try_fold(1u64, |n, side| n.checked_mul(*side)).is_none_or(|n| n > COLUMN_LIMIT) {
        return Err(format!("{name}: its size makes no sense").into());
    }
    let all = ArraySubset::new_with_shape(array.shape().to_vec());
    Ok(match root["consolidated_metadata"]["metadata"][name]["data_type"].as_str() {
        Some("float64") => array.retrieve_array_subset(&all)?,
        Some("int32") => array.retrieve_array_subset::<Vec<i32>>(&all)?.into_iter().map(f64::from).collect(),
        Some("int64") => array.retrieve_array_subset::<Vec<i64>>(&all)?.into_iter().map(|v| v as f64).collect(),
        other => return Err(format!("{name}: unsupported data type {other:?}").into()),
    })
}

/// Whether anything in a folder, at any depth, is a link to another place.
pub fn linked(folder: &Path) -> bool {
    let leads_out = |e: std::fs::DirEntry| e.file_type().is_ok_and(|t| t.is_symlink() || (t.is_dir() && linked(&e.path())));
    std::fs::read_dir(folder).into_iter().flatten().flatten().any(leads_out)
}

/// Bytes of the files in a folder and in its folders.
fn bytes(folder: &Path) -> u64 {
    let size = |e: std::fs::DirEntry| if e.path().is_dir() { bytes(&e.path()) } else { e.metadata().map_or(0, |m| m.len()) };
    std::fs::read_dir(folder).into_iter().flatten().flatten().map(size).sum()
}

/// A line of a CSV file. With `comma`, for spreadsheets on a computer that writes numbers with a
/// decimal comma: Excel then splits the columns at semicolons only.
fn csv_line(fields: &[String], comma: bool) -> String {
    match comma {
        true => fields.join(";").replace('.', ",") + "\n",
        false => fields.join(",") + "\n",
    }
}

/// A file or a store that could not be written, said with its place and what to do.
fn unsaved(out: &Path, e: Box<dyn std::error::Error + Send + Sync>) -> Box<dyn std::error::Error + Send + Sync> {
    let said = e.to_string();
    if !said.contains("(os error ") || said.contains("is open in another program") {
        return e;
    }
    let what = if said.contains("os error 112") { "free some space on that disk" } else { "check that the drive is connected and that you may write there" };
    format!("nothing was saved at {}: {what}, or choose another place ({said})", out.display()).into()
}

/// Write a file beside its place and give it its name once it is whole, then tell its size: a
/// program that ends meanwhile leaves no cut file that opens as a good one, and a file of that
/// name stays until the new one takes its place.
fn whole(out: &Path, write: impl FnOnce(&Path) -> Res<()>) -> Res<u64> {
    if out.parent().is_some_and(crate::in_a_result) {
        return Err(format!("{} lies inside a saved result: choose another folder", out.display()).into());
    }
    // a file of its own for each save: the same one may be saved twice at once
    static SAVES: AtomicU32 = AtomicU32::new(0);
    let mut part = out.as_os_str().to_owned();
    part.push(format!(".{}-{}.part", std::process::id(), SAVES.fetch_add(1, Relaxed)));
    let done = write(Path::new(&part)).and_then(|()| match std::fs::rename(&part, out) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && out.is_file() => {
            Err(format!("{} is open in another program: close it there, or choose another name ({e})", out.display()).into())
        }
        renamed => Ok(renamed.and_then(|()| std::fs::metadata(out))?.len()),
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done.map_err(|e| unsaved(out, e))
}

/// The pixel a position falls in, along one axis of pixel centres `c` that are `step` apart.
fn cell(c: &[f64], step: f64, at: f64) -> Option<usize> {
    let signed = if c[c.len() - 1] < c[0] { -step } else { step };
    let i = ((at - c[0]) / signed + 0.5).floor();
    (i >= 0.0 && (i as usize) < c.len()).then_some(i as usize)
}

fn dims(node: &Value) -> Vec<&str> {
    node["dimension_names"].as_array().map(|d| d.iter().filter_map(Value::as_str).collect()).unwrap_or_default()
}

fn mercator(lat: f64) -> f64 {
    lat.to_radians().tan().asinh()
}

impl Store {
    pub fn open(path: &Path) -> Res<Store> {
        let here = path.display();
        let head = path.join("zarr.json");
        let text = std::fs::symlink_metadata(&head).is_ok_and(|m| m.is_file()).then(|| std::fs::read_to_string(&head).ok()).flatten();
        let text = text.ok_or_else(|| match path.exists() {
            true => format!("{here} is not a SnowMapPy result: choose the folder a run made, its name ends in .zarr"),
            false => format!("{here} does not exist: it may have been moved, renamed or deleted, or its drive is not connected. If it was moved, open it in its new place"),
        })?;
        let root: Value = serde_json::from_str(&text).map_err(|e| format!("{here} is damaged: its zarr.json cannot be read ({e})"))?;
        let nodes = root["consolidated_metadata"]["metadata"].as_object().ok_or(format!("{here}: nothing is saved in it yet"))?;
        // A result may come from anyone: nothing in it leads to another folder or computer, neither
        // the name of an array, which is also a path (and is shown), nor a link in its folders.
        let plain = |name: &str| name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c));
        let on_grid = |axes: [&str; 3]| nodes.iter().find(|(name, node)| plain(name) && *name != "gap_fill_flag" && dims(node) == axes);
        let Some((var, _)) = on_grid(["time", "lat", "lon"]) else {
            return Err(if on_grid(["time", "y", "x"]).is_some() {
                format!("{here} is on a projected grid (written with a projected --crs): results are read back on a latitude and longitude grid only")
            } else if on_grid(["lat", "lon", "time"]).is_some() {
                format!("{here} was made by the Python package SnowMapPy 0.0.1, which stores the days in another order: make the run again with version 1.0 or this app, the values are the same")
            } else {
                format!("{here} holds no daily snow cover stored as (time, lat, lon), as SnowMapPy 1.0 writes it")
            }
            .into());
        };
        let not_ours = || format!("{here} is not the daily snow cover SnowMapPy writes: choose the folder a run made, its name ends in .zarr");
        if root["attributes"]["snowmappy_version"].is_null() {
            return Err(not_ours().into());
        }
        if linked(path) {
            return Err(format!("{here} holds a link to another place: it is not opened").into());
        }
        let files = Arc::new(FilesystemStore::new(path).map_err(|e| format!("{here}: {e}"))?);
        let read = |name: &str| column(&files, &root, name).map_err(|e| unreadable(path, e));
        let (lat, lon) = (read("lat")?, read("lon")?);
        if lat.is_empty() || lon.is_empty() {
            return Err(format!("{here}: the grid is empty").into());
        }
        // pixel size from the centres; a single row or column has only the attribute to go by
        let step = |c: &[f64], name: &str| match c.len() {
            1 => root["attributes"][format!("geospatial_{name}_resolution")].as_f64().ok_or(format!("{here}: no pixel size for {name}")),
            n => Ok(((c[n - 1] - c[0]) / (n - 1) as f64).abs()),
        };
        let step = [step(&lat, "lat")?, step(&lon, "lon")?];
        let units = nodes.get("time").and_then(|t| t["attributes"]["units"].as_str()).unwrap_or("");
        let (unit, base) = time::parse_cf_units(units).map_err(|_| format!("{here}: the units of its dates are not understood"))?;
        let days: Vec<i64> = read("time")?.iter().map(|t| (base + (t * unit as f64).round() as i64).div_euclid(time::DAY)).collect();
        if days.is_empty() {
            return Err(format!("{here}: it holds no day").into());
        }
        // the days are told from the first one on: a store of other steps would be read under wrong dates
        if days.windows(2).any(|w| w[1] != w[0] + 1) {
            return Err(not_ours().into());
        }
        let written = root["attributes"]["snowmappy_days_written"].as_u64().map_or(days.len(), |d| d as usize).min(days.len());
        let data = Array::open(files.clone(), &format!("/{var}")).map_err(|e| unreadable(path, format!("{var}: {e}")))?;
        // the values belong to that grid and hold those days (more, while a result that grows takes its new length)
        let shape = data.shape();
        if shape.len() != 3 || shape[1..] != [lat.len() as u64, lon.len() as u64] || shape[0] < written as u64 || lat.len() * lon.len() > GRID_LIMIT {
            return Err(unreadable(path, format!("{var}: its size makes no sense")).into());
        }
        // days whose file is gone would read as days without any value. The writer makes one file
        // for every so many days, also when they hold none
        let file = &nodes[var]["chunk_grid"]["configuration"]["chunk_shape"];
        let holds = |axis: usize| file[axis].as_u64().unwrap_or(0) as usize;
        if nodes[var]["codecs"][0]["name"] == "sharding_indexed" && holds(0) > 0 && holds(1) >= lat.len() && holds(2) >= lon.len() {
            let mut names = (0..written.div_ceil(holds(0))).map(|n| format!("{var}/c/{n}/0/0"));
            if let Some(gone) = names.find(|name| !path.join(name).is_file()) {
                return Err(unreadable(path, format!("{gone} is missing")).into());
            }
        }
        Ok(Store { path: path.to_path_buf(), data, files, var: var.clone(), root, lat, lon, step, days, written })
    }

    fn node(&self) -> &Value {
        &self.root["consolidated_metadata"]["metadata"][&self.var]
    }

    /// Whether the store holds fractional snow cover (`fsc_zarr`) and not the NDSI of a run.
    pub fn is_fsc(&self) -> bool {
        self.var == FSC
    }

    /// Fractional snow cover is computed from NDSI: from a store that already holds it, it would
    /// be computed twice.
    fn refuse_fsc(&self) -> Res<()> {
        if self.is_fsc() {
            return Err("this result already holds fractional snow cover: open the result of the run for its NDSI or another equation".into());
        }
        Ok(())
    }

    /// West, south, east, north: the outer edges of the pixels.
    fn bounds(&self) -> [f64; 4] {
        let edge = |c: &[f64], step: f64| {
            let (a, b) = (c[0].min(c[c.len() - 1]), c[0].max(c[c.len() - 1]));
            (a - step / 2.0, b + step / 2.0)
        };
        let ((south, north), (west, east)) = (edge(&self.lat, self.step[0]), edge(&self.lon, self.step[1]));
        [west, south, east, north]
    }

    /// The part of `bounds` a Web Mercator map can show.
    fn map_bounds(&self) -> [f64; 4] {
        let [west, south, east, north] = self.bounds();
        [west, south.max(-MERCATOR_LIMIT), east, north.min(MERCATOR_LIMIT)]
    }

    /// What the store holds, for a person: grid, days, the colour scale, and the per-day gap
    /// counters of the days written so far.
    pub fn info(&self) -> Res<Value> {
        let day = |i: usize| time::iso_date(self.days[i] * time::DAY);
        let counter = |name: &str| column(&self.files, &self.root, name).map(|v| json!(v[..self.written.min(v.len())]));
        let scale: Vec<String> = SCALE.iter().map(|[r, g, b]| format!("#{r:02x}{g:02x}{b:02x}")).collect();
        Ok(json!({
            "id": self.root["attributes"]["id"], "variable": self.var, "dtype": self.node()["data_type"],
            "rows": self.lat.len(), "cols": self.lon.len(), "bounds": self.bounds(), "map_bounds": self.map_bounds(),
            "days": self.days.len(), "written": self.written, "first_day": day(0), "last_day": day(self.days.len() - 1),
            "scale": scale,
            "pixels_in_region": column(&self.files, &self.root, "n_pixels_roi").ok().and_then(|v| v.first().copied()),
            "missing_initial": counter("n_missing_initial").unwrap_or(Value::Null),
            "filled_spatial": counter("n_filled_spatial").unwrap_or(Value::Null),
            "filled_temporal": counter("n_filled_temporal").unwrap_or(Value::Null),
        }))
    }

    /// Days in the result, and how many of them hold data so far.
    pub fn days(&self) -> (usize, usize) {
        (self.days.len(), self.written)
    }

    /// The ISO date of a time step.
    pub fn date(&self, step: usize) -> String {
        time::iso_date(self.days[step] * time::DAY)
    }

    /// The time step of an ISO date (`2020-02-14`).
    pub fn step_of(&self, date: &str) -> Res<usize> {
        let day = crate::date(date, "the day")?;
        self.days.binary_search(&day).map_err(|_| format!("{date} is not in the result, which runs from {} to {}", self.date(0), self.date(self.days.len() - 1)).into())
    }

    /// The attributes of the store and of its data variable, as written.
    pub fn attributes(&self) -> Value {
        json!({"store": self.root["attributes"], &self.var: self.node()["attributes"]})
    }

    /// The area of a pixel of each row in km2, on a sphere.
    fn cells(&self) -> Vec<f64> {
        self.lat.iter().map(|lat| self.step[0] * KM_PER_DEGREE * self.step[1] * KM_PER_DEGREE * lat.to_radians().cos()).collect()
    }

    /// Per calendar month of the time steps `steps`: the mean of the values, the share of the
    /// area with a value that was under snow (`snow` as whole pixels, the reading of `region`;
    /// fractional snow cover by its own values), the day with the largest area under snow, the gap
    /// counters summed, and the pixel-days of the region left without a value (outside the region
    /// nothing ever has one). Missing values count in neither mean nor share. Every value of
    /// those days is decoded, at most `BLOCK` values at a time, so what is held in memory does not
    /// grow with the grid or the days.
    pub fn monthly(&self, steps: Range<usize>, snow: Snow) -> Res<Vec<Value>> {
        let (cell, cols) = (self.cells(), self.lon.len());
        let under = |v: f32| if self.is_fsc() { f64::from(v) / 100.0 } else { f64::from(u8::from(snow.is_snow(v))) };
        let round = |v: f64| (v * 100.0).round() / 100.0;
        let counters = ["n_missing_initial", "n_filled_spatial", "n_filled_temporal"].map(|name| column(&self.files, &self.root, name).ok());
        let region = column(&self.files, &self.root, "n_pixels_roi").ok().and_then(|v| v.first().copied());
        let month = |t: usize| time::civil_from_days(self.days[t]);
        let (mut months, mut from) = (Vec::new(), steps.start);
        while from < steps.end {
            let (year, number, _) = month(from);
            let to = (from..steps.end).find(|&t| (month(t).0, month(t).1) != (year, number)).unwrap_or(steps.end);
            let (mut sum, mut values, mut valued, mut white) = (0f64, 0u64, 0f64, 0f64);
            let mut most = (0f64, Value::Null); // the largest area of a day under snow, and that day
            let days = (BLOCK / self.pixels()).max(1);
            for start in (from..to).step_by(days) {
                let block = self.values([start..(start + days).min(to), 0..self.lat.len(), 0..cols])?;
                for (t, day) in (start..).zip(block.chunks(self.pixels())) {
                    let (mut all, mut covered) = (0f64, 0f64);
                    for (row, line) in day.chunks(cols).enumerate() {
                        for &v in line.iter().filter(|v| !v.is_nan()) {
                            sum += f64::from(v);
                            values += 1;
                            all += cell[row];
                            covered += under(v) * cell[row];
                        }
                    }
                    valued += all;
                    white += covered;
                    if covered > most.0 {
                        most = (covered, json!({"date": self.date(t), "under_snow_km2": round(covered), "under_snow_percent": round(100.0 * covered / all)}));
                    }
                }
            }
            let total = |c: &Option<Vec<f64>>| c.as_ref().map(|c| c[from.min(c.len())..to.min(c.len())].iter().sum::<f64>());
            months.push(json!({
                "month": format!("{year:04}-{number:02}"), "days": to - from,
                "mean": (values > 0).then(|| sum / values as f64),
                "under_snow_percent": (values > 0).then(|| round(100.0 * white / valued)), "snowiest_day": most.1,
                "missing_initial": total(&counters[0]), "filled_spatial": total(&counters[1]), "filled_temporal": total(&counters[2]),
                "left_without_value": region.map(|pixels| pixels * (to - from) as f64 - values as f64),
            }));
            from = to;
        }
        Ok(months)
    }

    /// Values in one day of the grid.
    pub fn pixels(&self) -> usize {
        self.lat.len() * self.lon.len()
    }

    /// Stored values of a block as f32, NaN where there is none. Time, rows, columns. Refused when a run
    /// has gone on with the result since it was opened, or it was moved or replaced: the days cut back
    /// for that, or gone, read as days without any value. The root tells of it before a day is cut.
    fn values(&self, ranges: [Range<usize>; 3]) -> Res<Vec<f32>> {
        let read = self.read(ranges);
        let there = store::identity(&self.path);
        if there == store::who(&self.root["attributes"]) || there[0].is_null() && read.is_err() {
            return read.map_err(|e| unreadable(&self.path, e).into());
        }
        Err(format!("{} changed while it was read: a run is adding days to it, or it was moved or replaced. Try again in a moment", self.path.display()).into())
    }

    /// Refuses a time step the result does not hold, or not yet: also a day that an update computes again.
    fn holds(&self, t: usize) -> Res<()> {
        match self.days.get(t) {
            None => Err(format!("day {t}: the result has {} days", self.days.len()).into()),
            Some(_) if t >= self.written => Err(format!("{} is not saved in this result yet", self.date(t)).into()),
            Some(_) => Ok(()),
        }
    }

    fn read(&self, ranges: [Range<usize>; 3]) -> Res<Vec<f32>> {
        let block = ArraySubset::new_with_ranges(&ranges.map(|r| r.start as u64..r.end as u64));
        Ok(match self.node()["data_type"].as_str() {
            Some("float16") => self.data.retrieve_array_subset::<Vec<half::f16>>(&block)?.into_iter().map(f32::from).collect(),
            Some("float32") => self.data.retrieve_array_subset(&block)?,
            Some("float64") => self.data.retrieve_array_subset::<Vec<f64>>(&block)?.into_iter().map(|v| v as f32).collect(),
            Some("uint8") => {
                let none = self.node()["fill_value"].as_u64().unwrap_or(255) as u8;
                self.data.retrieve_array_subset::<Vec<u8>>(&block)?.into_iter().map(|v| if v == none { f32::NAN } else { f32::from(v) }).collect()
            }
            other => return Err(format!("{}: unsupported data type {other:?}", self.var).into()),
        })
    }

    /// Time step `t` drawn for a Web Mercator map, at most `max_px` on a side. The grid is
    /// regular in latitude and the map is not, so each picture row takes the grid row its
    /// latitude falls in (nearest neighbour): for looking at, never for reading values from.
    /// With `snow`, the picture shows the snow fraction of each pixel instead of its value.
    pub fn picture(&self, t: usize, max_px: usize, snow: Option<Snow>) -> Res<Picture> {
        self.holds(t)?;
        let mut grid = self.values([t..t + 1, 0..self.lat.len(), 0..self.lon.len()])?;
        if let Some(snow) = snow {
            self.refuse_fsc()?;
            grid.iter_mut().for_each(|v| *v = snow.percent(*v));
        }
        Ok(self.draw(&grid, max_px))
    }

    /// The share of its days with a value that each pixel spent under snow (see `Snow::is_snow`),
    /// in percent, as a picture like `picture`.
    pub fn snow_days(&self, region: &Region, max_px: usize) -> Picture {
        let share = |(&snow, &valued): (&u32, &u32)| if valued == 0 { f32::NAN } else { 100.0 * snow as f32 / valued as f32 };
        self.draw(&region.snow_days.iter().zip(&region.valued_days).map(share).collect::<Vec<_>>(), max_px)
    }

    /// The region day by day (see `Region`), both readings in one pass. Every value written so
    /// far is decoded, at most `BLOCK` at a time. Areas are those of the grid's cells on a sphere.
    pub fn region(&self, snow: Snow) -> Res<Region> {
        self.refuse_fsc()?;
        let (rows, cols, pixels) = (self.lat.len(), self.lon.len(), self.pixels());
        let cell = self.cells();
        let mut region = Region {
            mean: Vec::new(), valued_km2: Vec::new(), snow_km2: Vec::new(), fsc_km2: Vec::new(), mean_fsc: Vec::new(), fsc_pixels: Vec::new(),
            valued_days: vec![0; pixels], snow_days: vec![0; pixels], top: None,
        };
        let mut sums = vec![0f64; pixels];
        let together = (BLOCK / pixels).max(1);
        for start in (0..self.written).step_by(together) {
            let block = self.values([start..(start + together).min(self.written), 0..rows, 0..cols])?;
            // a day's sums run over its pixels in order, whatever the number of threads
            let days: Vec<(f64, u64, f64, f64, f64, f64, u64)> = block.par_chunks(pixels).map(|day| {
                let (mut sum, mut values, mut valued, mut under, mut fsc, mut fractions, mut above) = (0f64, 0u64, 0f64, 0f64, 0f64, 0f64, 0u64);
                for (row, line) in day.chunks(cols).enumerate() {
                    for &v in line.iter().filter(|v| !v.is_nan()) {
                        let fraction = snow.fraction(v);
                        sum += f64::from(v);
                        values += 1;
                        valued += cell[row];
                        if snow.is_snow(v) {
                            under += cell[row];
                        }
                        fsc += fraction * cell[row];
                        fractions += fraction;
                        above += u64::from(fraction > 0.0);
                    }
                }
                (sum, values, valued, under, fsc, fractions, above)
            }).collect();
            for (sum, values, valued, under, fsc, fractions, above) in days {
                region.mean.push((values > 0).then(|| sum / values as f64));
                region.valued_km2.push(valued);
                region.snow_km2.push(under);
                region.fsc_km2.push(fsc);
                region.mean_fsc.push((values > 0).then(|| 100.0 * fractions / values as f64));
                region.fsc_pixels.push(above);
            }
            for day in block.chunks(pixels) {
                for (i, v) in day.iter().enumerate().filter(|(_, v)| !v.is_nan()) {
                    region.valued_days[i] += 1;
                    region.snow_days[i] += u32::from(snow.is_snow(*v));
                    sums[i] += f64::from(*v);
                }
            }
        }
        // the first of the highest means, in row-major order
        let mean = |i: usize| sums[i] / f64::from(region.valued_days[i]);
        let top = (0..pixels).filter(|&i| region.valued_days[i] > 0).fold(None, |best: Option<usize>, i| match best {
            Some(b) if mean(b) >= mean(i) => best,
            _ => Some(i),
        });
        region.top = top.map(|i| [self.lon[i % cols], self.lat[i / cols]]);
        Ok(region)
    }

    /// A grid of values on 0 to 100 (NaN for none) drawn for a Web Mercator map.
    fn draw(&self, grid: &[f32], max_px: usize) -> Picture {
        let (rows, cols) = (self.lat.len(), self.lon.len());
        let (north, [west, bottom, east, top]) = (self.bounds()[3], self.map_bounds());
        let (m_top, m_bottom) = (mercator(top), mercator(bottom));
        // the picture rows that go with one picture column per grid column on the map; more of
        // both if that would leave grid rows out, fewer of both beyond `max_px`
        let tall = (m_top - m_bottom) / (east - west).to_radians() * cols as f64;
        let scale = (rows as f64 / tall).max(1.0).min(max_px as f64 / tall.max(cols as f64));
        // up to three times finer where there is room: a grid row is then drawn close to where it lies
        let scale = scale * (max_px as f64 / (scale * tall.max(cols as f64))).floor().clamp(1.0, 3.0);
        let (width, height) = (((cols as f64 * scale).round() as usize).max(1), ((tall * scale).round() as usize).max(1));
        let north_first = self.lat[0] >= self.lat[rows - 1];
        let mut index = vec![MISSING; width * height];
        for (j, line) in index.chunks_mut(width).enumerate() {
            let lat = (m_top - (j as f64 + 0.5) / height as f64 * (m_top - m_bottom)).sinh().atan().to_degrees();
            let down = (((north - lat) / self.step[0]).floor() as usize).min(rows - 1);
            let row = if north_first { down } else { rows - 1 - down };
            for (i, px) in line.iter_mut().enumerate() {
                let v = grid[row * cols + ((i as f64 + 0.5) / width as f64 * cols as f64) as usize];
                if !v.is_nan() {
                    *px = v.round().clamp(0.0, 100.0) as u8;
                }
            }
        }
        Picture { width, height, index, bounds: [west, bottom, east, top] }
    }

    /// The values of the pixel at a position, one per day written so far.
    pub fn pixel(&self, lon: f64, lat: f64) -> Res<Value> {
        let (Some(row), Some(col)) = (cell(&self.lat, self.step[0], lat), cell(&self.lon, self.step[1], lon)) else {
            let [west, south, east, north] = self.bounds();
            return Err(format!(
                "longitude {lon}, latitude {lat} is outside the result, which runs from {west:.2} to {east:.2} in longitude and from {south:.2} to {north:.2} in latitude (west and south take a minus sign)"
            )
            .into());
        };
        let values = self.values([0..self.written, row..row + 1, col..col + 1])?;
        Ok(json!({
            "row": row, "col": col, "lat": self.lat[row], "lon": self.lon[col],
            // NaN has no JSON form: it becomes null
            "values": values.iter().map(|&v| if v.is_nan() { Value::Null } else { json!(v) }).collect::<Vec<_>>(),
        }))
    }
}

/// Saving a result for programs that do not read Zarr. The numbers written are the stored ones.
impl Store {
    /// Days `steps` as one GeoTIFF for GIS programs: a band per day, named by its date; 32-bit
    /// floats, NaN where there is no value; rows from north to south; longitude and latitude
    /// on WGS 84; Deflate. float16 and uint8 values fit in 32-bit floats exactly, and a
    /// float64 store is refused rather than rounded. With `snow`, the bands hold the snow
    /// fraction of each pixel in percent instead of the stored values.
    pub fn geotiff(&self, steps: Range<usize>, out: &Path, snow: Option<Snow>) -> Res<Value> {
        let bands = steps.len();
        let most = (TIFF_LIMIT / (4 * self.pixels())).min(u16::MAX as usize);
        if bands > most {
            return Err(format!("{bands} days of this grid are more than one GeoTIFF file holds: save at most {most} days at a time").into());
        }
        self.save(steps, out, snow, "GeoTIFF", Self::tiff)
    }

    /// Days `steps` as one NetCDF file (the classic format with 64-bit offsets, which Python,
    /// R, Panoply, CDO and QGIS read): 32-bit floats on time, lat, lon in the stored order, NaN
    /// where there is no value, with CF names and units. With `snow`, the snow fraction of each
    /// pixel in percent instead of the stored values. Written a block of days at a time.
    pub fn netcdf(&self, steps: Range<usize>, out: &Path, snow: Option<Snow>) -> Res<Value> {
        self.save(steps, out, snow, "NetCDF", Self::nc)
    }

    /// What `geotiff` and `netcdf` share: the checks, no half file left behind, the answer.
    fn save(&self, steps: Range<usize>, out: &Path, snow: Option<Snow>, kind: &str, write: fn(&Self, Range<usize>, &Path, Option<Snow>) -> Res<()>) -> Res<Value> {
        self.refuse_float64(kind)?;
        if snow.is_some() {
            self.refuse_fsc()?;
        }
        if steps.is_empty() {
            return Err("nothing to save: the first day comes after the last".into());
        }
        self.holds(steps.end - 1)?;
        let written = whole(out, |part| write(self, steps.clone(), part, snow))?;
        Ok(json!({
            "file": out, "days": steps.len(), "first_day": self.date(steps.start), "last_day": self.date(steps.end - 1),
            "megabytes": (written as f64 / 1e4).round() / 100.0,
            "values": if snow.is_some() || self.is_fsc() { "fractional_snow_cover_percent" } else { "ndsi_snow_cover" },
        }))
    }

    /// A file of 32-bit numbers is not made from a store of 64-bit ones: they would be rounded.
    fn refuse_float64(&self, kind: &str) -> Res<()> {
        if self.node()["data_type"] == "float64" {
            return Err(format!("this result is stored as 64-bit numbers and the {kind} written here holds 32-bit ones: it is not saved rather than rounded").into());
        }
        Ok(())
    }

    /// Values of days `steps` a block at a time, as snow fraction in percent with `snow`.
    fn blocks(&self, steps: Range<usize>, snow: Option<Snow>, mut each: impl FnMut(Vec<f32>) -> Res<()>) -> Res<()> {
        let together = (BLOCK / self.pixels()).max(1);
        for start in steps.clone().step_by(together) {
            let mut block = self.values([start..(start + together).min(steps.end), 0..self.lat.len(), 0..self.lon.len()])?;
            if let Some(snow) = snow {
                block.iter_mut().for_each(|v| *v = snow.percent(*v));
            }
            each(block)?;
        }
        Ok(())
    }

    /// What a saved file says of its values: variable, name, unit and comment. With `snow`, they are
    /// read as fractional snow cover.
    fn told(&self, snow: Option<Snow>) -> (&str, &'static str, &'static str, String) {
        let comment = snow.map_or_else(|| self.node()["attributes"]["comment"].as_str().unwrap_or_default().to_owned(), |s| s.describe());
        match snow.is_some() || self.is_fsc() {
            true => (FSC, FSC_NAME, "percent", comment),
            false => (&self.var, "Gap-filled MODIS NDSI snow cover", "1", comment),
        }
    }

    /// The file of `netcdf`: the header, then each variable's values one after the other, big-endian.
    fn nc(&self, steps: Range<usize>, out: &Path, snow: Option<Snow>) -> Res<()> {
        enum Att<'a> {
            Text(&'a str),
            Double(f64),
            Float(f32),
        }
        fn pad(b: &mut Vec<u8>) {
            b.resize(b.len().next_multiple_of(4), 0);
        }
        fn name(b: &mut Vec<u8>, text: &str) {
            b.extend((text.len() as u32).to_be_bytes());
            b.extend(text.as_bytes());
            pad(b);
        }
        fn atts(b: &mut Vec<u8>, list: &[(&str, Att)]) {
            b.extend(if list.is_empty() { [0u32, 0] } else { [12, list.len() as u32] }.iter().flat_map(|w| w.to_be_bytes()));
            for (key, value) in list {
                name(b, key);
                match value {
                    Att::Text(t) => {
                        b.extend([2u32, t.len() as u32].iter().flat_map(|w| w.to_be_bytes()));
                        b.extend(t.as_bytes());
                        pad(b);
                    }
                    Att::Double(v) => b.extend([&[0, 0, 0, 6, 0, 0, 0, 1][..], &v.to_be_bytes()].concat()),
                    Att::Float(v) => b.extend([&[0, 0, 0, 5, 0, 0, 0, 1][..], &v.to_be_bytes()].concat()),
                }
            }
        }
        let (rows, cols, days) = (self.lat.len(), self.lon.len(), steps.len());
        let (var, long_name, units, comment) = self.told(snow);
        let mut data_atts = vec![("long_name", Att::Text(long_name)), ("units", Att::Text(units)), ("_FillValue", Att::Float(f32::NAN)), ("grid_mapping", Att::Text("crs")), ("comment", Att::Text(&comment))];
        if var == FSC {
            data_atts.push(("standard_name", Att::Text(FSC_CF)));
        }
        // where the numbers come from, in the words of the result they are saved from
        let mut about = vec![("Conventions", Att::Text("CF-1.8")), ("title", Att::Text("Daily snow cover, gaps filled")), ("creator", Att::Text("SnowMapPy"))];
        about.extend(["source", "history", "references", "license"].iter().filter_map(|key| Some((*key, Att::Text(self.root["attributes"][*key].as_str()?)))));
        // name, dimensions, attributes, type (4 int, 6 double, 5 float), bytes
        let vars: Vec<(&str, Vec<u32>, Vec<(&str, Att)>, u32, u64)> = vec![
            ("crs", vec![], vec![("grid_mapping_name", Att::Text("latitude_longitude")), ("semi_major_axis", Att::Double(6_378_137.0)), ("inverse_flattening", Att::Double(298.257_223_563))], 4, 4),
            ("time", vec![0], vec![("standard_name", Att::Text("time")), ("long_name", Att::Text("time")), ("units", Att::Text("days since 1970-01-01")), ("calendar", Att::Text("standard")), ("axis", Att::Text("T"))], 6, 8 * days as u64),
            ("lat", vec![1], vec![("standard_name", Att::Text("latitude")), ("long_name", Att::Text("latitude")), ("units", Att::Text("degrees_north")), ("axis", Att::Text("Y"))], 6, 8 * rows as u64),
            ("lon", vec![2], vec![("standard_name", Att::Text("longitude")), ("long_name", Att::Text("longitude")), ("units", Att::Text("degrees_east")), ("axis", Att::Text("X"))], 6, 8 * cols as u64),
            (var, vec![0, 1, 2], data_atts, 5, 4 * (days * rows * cols) as u64),
        ];
        let header = |begin: u64| {
            let mut b = b"CDF\x02".to_vec();
            b.extend([0u32, 10, 3].iter().flat_map(|w| w.to_be_bytes())); // no records; 3 dimensions
            for (dim, size) in [("time", days), ("lat", rows), ("lon", cols)] {
                name(&mut b, dim);
                b.extend((size as u32).to_be_bytes());
            }
            atts(&mut b, &about);
            b.extend([11u32, vars.len() as u32].iter().flat_map(|w| w.to_be_bytes()));
            let mut at = begin;
            for (var, dims, list, kind, bytes) in &vars {
                name(&mut b, var);
                b.extend((dims.len() as u32).to_be_bytes());
                b.extend(dims.iter().flat_map(|d| d.to_be_bytes()));
                atts(&mut b, list);
                b.extend(kind.to_be_bytes());
                b.extend(u32::try_from(*bytes).unwrap_or(u32::MAX).to_be_bytes()); // the last variable may be larger
                b.extend(at.to_be_bytes());
                at += bytes;
            }
            b
        };
        let size = header(0).len() as u64;
        let mut file = std::io::BufWriter::new(std::fs::File::create(out)?);
        file.write_all(&header(size))?;
        file.write_all(&0i32.to_be_bytes())?;
        let doubles = |v: &mut dyn Iterator<Item = f64>| v.flat_map(f64::to_be_bytes).collect::<Vec<u8>>();
        file.write_all(&doubles(&mut steps.clone().map(|t| self.days[t] as f64)))?;
        file.write_all(&doubles(&mut self.lat.iter().copied()))?;
        file.write_all(&doubles(&mut self.lon.iter().copied()))?;
        self.blocks(steps, snow, |block| Ok(file.write_all(&block.iter().flat_map(|v| v.to_be_bytes()).collect::<Vec<u8>>())?))?;
        Ok(file.flush()?)
    }

    /// The region day by day (see `region`) as a CSV file: a line per day written so far, with
    /// the `columns` asked for (see `REGION_COLUMNS`; none asked, the first five), in that
    /// order, the date first. An empty value where a day has none. The pixel counts are the
    /// run's counters: a result that has none refuses them. `comma`: see `csv_line`.
    pub fn region_csv(&self, region: &Region, columns: &[String], comma: bool, out: &Path) -> Res<Value> {
        if let Some(unknown) = columns.iter().find(|c| !REGION_COLUMNS.contains(&c.as_str())) {
            return Err(format!("{unknown:?} is not a column; the columns are {}", REGION_COLUMNS.join(", ")).into());
        }
        let chosen: Vec<&str> = (REGION_COLUMNS.iter().enumerate())
            .filter(|&(i, c)| i == 0 || if columns.is_empty() { i < 5 } else { columns.iter().any(|asked| asked == c) })
            .map(|(_, c)| *c)
            .collect();
        if chosen.len() == 1 {
            return Err("choose a column besides the date".into());
        }
        let counters: Vec<(&str, Vec<f64>)> = (chosen.iter().filter(|c| c.starts_with("n_")))
            .map(|&c| Ok((c, column(&self.files, &self.root, c).map_err(|_| format!("this result holds no {c} (the pixel counts a SnowMapPy run keeps): leave the pixel counts out"))?)))
            .collect::<Res<_>>()?;
        let number = |v: Option<f64>| v.map_or(String::new(), |v| v.to_string());
        let mut text = csv_line(&chosen.iter().map(|c| c.to_string()).collect::<Vec<_>>(), comma);
        for t in 0..region.mean.len() {
            let (valued, under) = (region.valued_km2[t], region.snow_km2[t]);
            let line: Vec<String> = (chosen.iter())
                .map(|&c| match c {
                    "date" => self.date(t),
                    "mean_ndsi_snow_cover" => number(region.mean[t]),
                    "area_with_value_km2" => number(Some(valued)),
                    "area_under_snow_km2" => number(Some(under)),
                    "share_under_snow_percent" => number((valued > 0.0).then(|| 100.0 * under / valued)),
                    "fsc_area_km2" => number(Some(region.fsc_km2[t])),
                    "mean_fsc_percent" => number(region.mean_fsc[t]),
                    "snow_cover_area_km2" => number(Some(region.fsc_pixels[t] as f64 * SNOW_PIXEL_KM2)),
                    // the pixels in the region are one number, the other counts one per day
                    counter => number(counters.iter().find(|(name, _)| *name == counter).and_then(|(name, v)| v.get(if *name == "n_pixels_roi" { 0 } else { t })).copied()),
                })
                .collect();
            text += &csv_line(&line, comma);
        }
        whole(out, |part| Ok(std::fs::write(part, text)?))?;
        Ok(json!({"file": out, "days": region.mean.len()}))
    }

    /// The fractional snow cover (see `Snow`) of the days written so far as a Zarr store of its
    /// own at `out`: `fractional_snow_cover` in percent as 32-bit floats (the numbers of the
    /// GeoTIFF and NetCDF files), stored as this result is (dimensions, chunks, growing or not),
    /// its coordinates copied, its attributes this result's with what was done. At `out` already:
    /// such a store of this result with the same reading, when the result grows, is continued
    /// (its last days computed again, as an update of the run does); one with another reading,
    /// or of a result that does not grow, is replaced; anything else is refused.
    pub fn fsc_zarr(&self, snow: Snow, out: &Path) -> Res<Value> {
        self.write_fsc(snow, out).map_err(|e| unsaved(out, e))
    }

    fn write_fsc(&self, snow: Snow, out: &Path) -> Res<Value> {
        self.refuse_fsc()?;
        self.refuse_float64("Zarr store of fractional snow cover")?;
        let (n, here, source) = (self.written, out.display(), &self.root["attributes"]);
        if n == 0 {
            return Err("nothing to save: the result has no saved day".into());
        }
        // never into a result: a folder in it would become part of it
        let mine = std::fs::canonicalize(&self.path)?;
        if std::fs::canonicalize(out).is_ok_and(|p| p == mine) || out.parent().is_some_and(crate::in_a_result) {
            return Err(format!("{here} is the result itself, or lies inside a saved result: choose another folder").into());
        }
        let old = crate::read_json(&out.join("zarr.json"));
        let ours = old["attributes"]["snowmappy_source_id"].as_str().is_some_and(|id| source["id"].as_str() == Some(id));
        if out.exists() && !ours {
            return Err(format!("{here} exists and is not fractional snow cover saved from this result: choose another place for it, or delete it").into());
        }

        let mut attrs = source.as_object().cloned().unwrap_or_default();
        for key in ["snowmappy_status", "snowmappy_days_written", "date_modified"] {
            attrs.remove(key);
        }
        let now = time::iso_datetime(time::now());
        let roi = source["snowmappy_roi_name"].as_str().unwrap_or_default();
        for (key, value) in [
            ("id", json!(meta::uuid4())),
            ("title", json!(format!("SnowMapPy fractional snow cover: {roi}"))),
            ("summary", json!(format!("Daily fractional snow cover in percent ({}), from the gap-filled NDSI snow cover of the SnowMapPy dataset {}.", snow.describe(), source["id"].as_str().unwrap_or_default()))),
            ("date_created", json!(now)),
            ("time_coverage_start", json!(time::iso_datetime(self.days[0] * time::DAY))),
            ("time_coverage_end", json!(time::iso_datetime(self.days[n - 1] * time::DAY))),
            ("time_coverage_duration", json!(format!("P{n}D"))),
            ("snowmappy_source_id", source["id"].clone()),
            ("snowmappy_fsc_threshold", json!(snow.threshold)),
            ("snowmappy_fsc_intercept", json!(snow.curve.map(|c| c.intercept))),
            ("snowmappy_fsc_slope", json!(snow.curve.map(|c| c.slope))),
            ("snowmappy_fsc_rate", json!(snow.curve.and_then(|c| c.rate))),
        ] {
            if !value.is_null() {
                attrs.insert(key.into(), value);
            }
        }
        // the same reading as the store at `out`, compared as written
        let reading = |a: &Value| ["snowmappy_fsc_threshold", "snowmappy_fsc_intercept", "snowmappy_fsc_slope", "snowmappy_fsc_rate"].map(|k| a[k].clone());
        let as_written: Value = serde_json::from_str(&Value::Object(attrs.clone()).to_string())?;
        let grow = grows(self.node());
        let continued = grow && ours && reading(&old["attributes"]) == reading(&as_written);
        // continued, the store's history grows by this line (`Writer::create`)
        let line = format!("{now} SnowMapPy {}: fractional_snow_cover, {}", meta::VERSION, snow.describe());
        let history = if continued { line } else { format!("{}\n{line}", source["history"].as_str().unwrap_or_default()) };
        attrs.insert("history".into(), json!(history));

        let variable = json!({
            "long_name": FSC_NAME, "standard_name": FSC_CF,
            "units": "percent", "valid_range": [0.0, 100.0], "grid_mapping": "spatial_ref", "coordinates": "spatial_ref",
            "coverage_content_type": "modelResult", "comment": snow.describe(),
        });
        let nodes = &self.root["consolidated_metadata"]["metadata"];
        let coords = ["lat", "lon", "time", "spatial_ref"].map(|name| nodes[name]["attributes"].as_object().cloned().unwrap_or_default());
        let node = self.node();
        let inner = match &node["codecs"][0]["configuration"]["chunk_shape"] {
            Value::Null => &node["chunk_grid"]["configuration"]["chunk_shape"],
            sharded => sharded,
        };
        let layout = Layout { chunk: [0, 1, 2].map(|a| inner[a].as_u64().unwrap_or(1) as usize), zstd_level: FSC_ZSTD_LEVEL, time_last: false, grow };
        let times: Vec<i64> = self.days[..n].iter().map(|d| d * time::DAY).collect();
        let (variable, lat_lon) = (variable.as_object().cloned().unwrap_or_default(), (&self.lat[..], &self.lon[..]));
        let (mut writer, kept) = Writer::create::<f32>((out, FSC, ["lat", "lon"], lat_lon, &times, layout, (variable, coords, attrs), continued))?;
        // from here a stop leaves a store that says what it holds
        writer.checkpoint(Some(kept))?;
        let days = writer.block_days();
        for t0 in (kept..n).step_by(days) {
            let mut block = self.values([t0..(t0 + days).min(n), 0..self.lat.len(), 0..self.lon.len()])?;
            block.iter_mut().for_each(|v| *v = snow.percent(*v));
            writer.write_days(t0, &block)?;
        }
        writer.sync_days(kept, n)?;
        writer.checkpoint(None)?;
        writer.settle()?;
        Ok(json!({"file": out, "days": n, "first_day": self.date(0), "last_day": self.date(n - 1), "megabytes": (bytes(out) as f64 / 1e4).round() / 100.0}))
    }

    /// The file of `geotiff`: the bands, each one compressed strip, then the directory.
    fn tiff(&self, steps: Range<usize>, out: &Path, snow: Option<Snow>) -> Res<()> {
        let (rows, cols, bands) = (self.lat.len(), self.lon.len(), steps.len());
        let mut file = std::io::BufWriter::new(std::fs::File::create(out)?);
        file.write_all(b"II*\0\0\0\0\0")?; // little-endian TIFF; where the directory is comes last
        let north_first = self.lat[0] >= self.lat[rows - 1];
        let (mut offsets, mut counts, mut at) = (Vec::with_capacity(bands), Vec::with_capacity(bands), 8u32);
        self.blocks(steps.clone(), snow, |block| {
            // compressing is most of the work: the bands of a block are packed side by side
            let pack = |band: &[f32]| -> std::io::Result<Vec<u8>> {
                let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                for row in 0..rows {
                    let line = &band[(if north_first { row } else { rows - 1 - row }) * cols..][..cols];
                    packed.write_all(&line.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>())?;
                }
                packed.finish()
            };
            for packed in block.par_chunks(rows * cols).map(pack).collect::<std::io::Result<Vec<_>>>()? {
                offsets.push(at);
                counts.push(packed.len() as u32);
                file.write_all(&packed)?;
                at += packed.len() as u32;
            }
            Ok(())
        })?;

        let [ascii, short, long, double] = [2u16, 3, 4, 12]; // the format's numbers for the types of values
        let shorts = |v: &[u16]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let longs = |v: &[u32]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let doubles = |v: &[f64]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let [west, _, _, north] = self.bounds();
        let names: String = steps.clone().enumerate().map(|(band, t)| format!("<Item name=\"DESCRIPTION\" sample=\"{band}\" role=\"description\">{}</Item>", self.date(t))).collect();
        // for the whole file, what the numbers are and where they come from
        let (_, long_name, units, comment) = self.told(snow);
        let xml = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;");
        let source = self.root["attributes"]["source"].as_str().unwrap_or_default();
        let about: String = [("long_name", long_name), ("units", units), ("comment", &comment), ("source", source), ("software", "SnowMapPy")].map(|(key, text)| format!("<Item name=\"{key}\">{}</Item>", xml(text))).concat();
        let names = format!("<GDALMetadata>{about}{names}</GDALMetadata>\0").into_bytes();
        // tag, type, number of values, values: in the order of the tags, as the format asks
        let mut tags: Vec<(u16, u16, usize, Vec<u8>)> = vec![
            (256, long, 1, longs(&[cols as u32])),
            (257, long, 1, longs(&[rows as u32])),
            (258, short, bands, shorts(&vec![32; bands])),
            (259, short, 1, shorts(&[8])), // Deflate
            (262, short, 1, shorts(&[1])), // grey values, 0 the darkest
            (273, long, bands, longs(&offsets)),
            (277, short, 1, shorts(&[bands as u16])),
            (278, long, 1, longs(&[rows as u32])), // a band is one strip
            (279, long, bands, longs(&counts)),
            (284, short, 1, shorts(&[2])), // the bands one after the other
            (338, short, bands - 1, shorts(&vec![0; bands - 1])), // the bands after the first are data, not transparency
            (339, short, bands, shorts(&vec![3; bands])), // floating point
            (33550, double, 3, doubles(&[self.step[1], self.step[0], 0.0])), // size of a pixel
            (33922, double, 6, doubles(&[0.0, 0.0, 0.0, west, north, 0.0])), // the top left corner
            (34735, short, 16, shorts(&[1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326])), // longitude and latitude on WGS 84; a value stands for a pixel's area
            (42112, ascii, names.len(), names),      // GDAL: what the file holds, and the name of each band
            (42113, ascii, 4, b"nan\0".to_vec()), // GDAL: the value that means none
        ];
        tags.retain(|tag| tag.2 > 0);
        let mut directory = (tags.len() as u16).to_le_bytes().to_vec();
        for (tag, kind, count, mut value) in tags {
            if value.len() > 4 {
                // too long for the directory: written here, on an even place, and pointed at
                file.write_all(&[0][..at as usize % 2])?;
                at += at % 2;
                file.write_all(&value)?;
                let place = at;
                at += value.len() as u32;
                value = place.to_le_bytes().to_vec();
            }
            value.resize(4, 0);
            directory.extend([&tag.to_le_bytes()[..], &kind.to_le_bytes(), &(count as u32).to_le_bytes(), &value].concat());
        }
        file.write_all(&[0][..at as usize % 2])?;
        at += at % 2;
        file.write_all(&directory)?;
        file.write_all(&[0; 4])?; // no other image follows
        file.seek(SeekFrom::Start(4))?;
        file.write_all(&at.to_le_bytes())?;
        Ok(file.flush()?)
    }

    /// The series of the pixel at a position as a CSV file: a line per day written so far, an
    /// empty value where the pixel has none. With `snow`, its snow fraction in percent in a last
    /// column. `comma`: see `csv_line`.
    pub fn pixel_csv(&self, lon: f64, lat: f64, snow: Option<Snow>, comma: bool, out: &Path) -> Res<Value> {
        if snow.is_some() {
            self.refuse_fsc()?;
        }
        let pixel = self.pixel(lon, lat)?;
        let (lat, lon) = (pixel["lat"].as_f64().unwrap_or(lat), pixel["lon"].as_f64().unwrap_or(lon));
        let percent = "fractional_snow_cover_percent";
        let mut head = vec!["date", "latitude", "longitude", if self.is_fsc() { percent } else { "ndsi_snow_cover" }];
        head.extend(snow.map(|_| percent));
        let mut text = csv_line(&head.iter().map(|h| h.to_string()).collect::<Vec<_>>(), comma);
        for (t, value) in pixel["values"].as_array().into_iter().flatten().enumerate() {
            let value = value.as_f64();
            let mut line = vec![self.date(t), lat.to_string(), lon.to_string(), value.map_or(String::new(), |v| v.to_string())];
            line.extend(snow.map(|s| value.map_or(String::new(), |v| s.percent(v as f32).to_string())));
            text += &csv_line(&line, comma);
        }
        whole(out, |part| Ok(std::fs::write(part, text)?))?;
        Ok(json!({"file": out, "days": self.written, "row": pixel["row"], "col": pixel["col"], "lat": lat, "lon": lon}))
    }
}

impl Picture {
    /// The same picture with every pixel `times` as wide and as high.
    pub fn enlarged(self, times: usize) -> Picture {
        let index = self.index.chunks(self.width).flat_map(|row| row.iter().flat_map(|&v| std::iter::repeat_n(v, times)).collect::<Vec<u8>>().repeat(times)).collect();
        Picture { width: self.width * times, height: self.height * times, index, bounds: self.bounds }
    }

    /// A PNG of the picture: 101 colours along `SCALE`, clear where there is no value.
    pub fn png(&self) -> Res<Vec<u8>> {
        let mut palette = Vec::with_capacity(3 * 102);
        for v in 0..=100usize {
            let (stop, part) = ((v / 25).min(3), (v - (v / 25).min(3) * 25) as f64 / 25.0);
            for channel in 0..3 {
                let (a, b) = (SCALE[stop][channel] as f64, SCALE[stop + 1][channel] as f64);
                palette.push((a + (b - a) * part).round() as u8);
            }
        }
        palette.extend([0, 0, 0]);
        let mut clear = vec![255u8; 102];
        clear[MISSING as usize] = 0;
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, self.width as u32, self.height as u32);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_palette(palette);
        encoder.set_trns(clear);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&self.index)?;
        writer.finish()?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    /// A result that a run goes on with after it was opened is not read any more: the days that are cut
    /// back for that would be shown and saved as days without any value.
    #[test]
    fn a_result_that_changes_is_not_read_on() {
        let dir = std::env::temp_dir().join(format!("snowread-{}", std::process::id()));
        let path = dir.join("r.zarr");
        let run = |made: &str| {
            let times: Vec<i64> = (0..8).map(|d| d * time::DAY).collect();
            let layout = Layout { chunk: [4, 2, 3], zstd_level: 3, time_last: false, grow: true };
            let attrs = json!({"id": "r", "date_created": made, "snowmappy_version": "1", "snowmappy_config": "{}"});
            let attrs = (Map::new(), std::array::from_fn(|_| Map::new()), attrs.as_object().unwrap().clone());
            let (writer, _) = Writer::create::<f32>((&path, "snow", ["lat", "lon"], (&[1.0, 0.0], &[0.0, 1.0, 2.0]), &times, layout, attrs, true)).unwrap();
            writer
        };
        let writer = run("2026-01-01");
        for t in [0, 4] {
            writer.write_days(t, &[50f32; 24]).unwrap();
        }
        writer.checkpoint(None).unwrap();
        let snow = Snow::from_json(&json!({"threshold": 0.4})).unwrap();
        let out = |name: &str| dir.join(name);
        let read = |store: &Store| {
            [
                store.region(snow).map(|_| ()),
                store.monthly(0..8, snow).map(|_| ()),
                store.picture(7, 64, None).map(|_| ()),
                store.pixel_csv(1.0, 1.0, None, false, &out("a.csv")).map(|_| ()),
                store.geotiff(0..8, &out("a.tif"), None).map(|_| ()),
                store.netcdf(0..8, &out("a.nc"), None).map(|_| ()),
                store.fsc_zarr(snow, &out("fsc.zarr")).map(|_| ()),
            ]
        };
        let files = || ["a.csv", "a.tif", "a.nc"].iter().filter(|name| out(name).exists()).count();
        let refused = |done: [Res<()>; 7], words: &str| done.into_iter().all(|one| one.is_err_and(|e| e.to_string().contains(words)));

        let store = Store::open(&path).unwrap();
        assert!(read(&store).iter().all(Res::is_ok) && files() == 3);
        for name in ["a.csv", "a.tif", "a.nc"] {
            std::fs::remove_file(out(name)).unwrap();
        }
        // moved away: its files that are gone would read as days without values too
        std::fs::rename(&path, out("elsewhere")).unwrap();
        assert!(refused(read(&store), "") && files() == 0);
        std::fs::rename(out("elsewhere"), &path).unwrap();
        run("2026-01-02"); // goes on with it: its last days are cut back
        assert!(refused(read(&store), "changed while it was read") && files() == 0);
        // the days cut back are not there, and are not drawn or saved as empty ones
        let store = Store::open(&path).unwrap();
        assert!(store.days() == (8, 0));
        assert!([store.picture(7, 64, None).map(|_| ()), store.geotiff(0..8, &out("a.tif"), None).map(|_| ())].into_iter().all(|one| one.is_err_and(|e| e.to_string().contains("1970-01-08 is not saved in this result yet"))));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

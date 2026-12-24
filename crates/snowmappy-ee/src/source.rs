//! MODIS snow cover and the DEM read from Earth Engine as the reference reads them
//! (`SnowMapPy/cloud/loader.py` on xee 0.0.24), fed to the core
//! while later days are still downloading.
//!
//! What is copied from the reference, step for step: the date clamps; the grid (bounds of the
//! region computed by the server, the scale from the first image's nominal scale, sizes rounded
//! half to even, rows from south to north); the coordinates as the server gives them, in xee's
//! tiles; `unmask(2147483647)` and float32 on our side; the region mask on each dataset's own
//! coordinates, then rows from north to south. What is not copied: how days are grouped into
//! requests (each band is computed on its own on the server, so the grouping cannot change a
//! pixel); comparing real downloads with the reference's covers it all the same.
//!
//! One thing goes further than the reference, whose days end with Terra's: after Terra's last
//! day (1 December 2026) the series goes on with Aqua's images. To the core these are days
//! without a Terra image, which the reference fills from Aqua too; before July 2002 it is the
//! other way round. No day the reference can give changes.
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};

use serde_json::{Value, json};
use snowmappy_core::pipeline::Source;
use snowmappy_core::time::{DAY, TERRA_LAST, days_from_civil, iso_date};
use snowmappy_core::{Res, kernels, roi};

use crate::rest::expr::{c, call, list, root};
use crate::rest::Client;
use crate::shp::Region;

const TERRA: &str = "MODIS/061/MOD10A1";
const AQUA: &str = "MODIS/061/MYD10A1";
const DEM: &str = "USGS/SRTMGL1_003";
pub const NO_ELEVATION: &str = "there is no elevation for this region: SnowMapPy uses SRTM, which covers the land from 56° S to 60° N. Choose a region inside these latitudes";
const BANDS: [&str; 2] = ["NDSI_Snow_Cover", "NDSI_Snow_Cover_Class"];
const AQUA_FIRST: i64 = days_from_civil(2002, 7, 4);
/// The day of the first MODIS image, in days since 1970-01-01.
pub fn first_day() -> i64 {
    days_from_civil(2000, 2, 24)
}
/// xee's mask value, and what it becomes in float32
const MASK: i64 = 2147483647;
const MASKED: f32 = 2147483648.0;
/// computePixels answers at most 48 MiB
const REQUEST_BYTES: usize = 48 << 20;
/// A MODIS image travels as one u16 per pixel (`packed`): the snow cover, `SNOW_NONE` where it
/// is masked, plus `CLASS_INVALID` where the class is one the ingest rule drops.
const SNOW_NONE: u32 = 256;
const CLASS_INVALID: u32 = 512;
/// Memory for the windows held at once (the one computed and those queued ahead), in bytes:
/// frames of f64 in the core and u16 values here.
const WINDOW_BYTES: usize = 1 << 30;
/// Windows downloaded ahead of the one being computed
const AHEAD: usize = 3;
const NONE: u16 = u16::MAX;

/// A run's inputs, as asked for: the region and the first and last day (YYYY-MM-DD).
pub struct Ask<'a> {
    pub shapefile: &'a Path,
    pub start: &'a str,
    pub end: &'a str,
}

struct Sensor {
    ids: Vec<String>,
    days: Vec<i64>,
}

struct Window {
    first: i64,
    terra: std::ops::Range<usize>,
    aqua: Vec<usize>,
}

#[derive(Default)]
struct Shared {
    /// downloaded values per window: Terra images then Aqua images, `npx` each
    ready: std::collections::HashMap<usize, (Vec<u16>, usize)>, // values, requests still out
    queue: VecDeque<Task>,
    consumed: usize,
    started: Option<usize>,
    error: Option<String>,
}

#[derive(Clone)]
struct Task {
    window: usize,
    aqua: bool,
    images: Vec<usize>, // indices into the sensor's images
    slots: Vec<usize>,  // where each image goes in the window's values
    tile: [usize; 4],   // x0, y0, x1, y1 in pixels, rows from the south
}

pub struct Earth {
    client: Arc<Client>,
    terra: Sensor,
    aqua: Option<Sensor>,
    /// the days of the series: those of Terra's images, then those of Aqua's after Terra's last day
    secs: Vec<i64>,
    lat: Vec<f64>, // north to south
    lon: Vec<f64>,
    grid: [f64; 3], // x_min, y_min, scale
    dem: Vec<f64>,
    /// outside the region on the MODIS coordinates (north to south)
    outside: Arc<[bool]>,
    windows: Vec<Window>,
    days_per_request: usize,
    window_days: usize,
    tile: [usize; 2],
    shared: Arc<(Mutex<Shared>, Condvar)>,
    stop: Arc<AtomicBool>,
    pub region: String,
}

fn date(text: &str) -> Res<i64> {
    let p: Vec<i64> = text.split('-').filter_map(|s| s.parse().ok()).collect();
    match p[..] {
        [y, m, d] if (1..=12).contains(&m) && (1..=31).contains(&d) => Ok(days_from_civil(y, m, d)),
        _ => Err(format!("{text} is not a date like 2020-01-31").into()),
    }
}

fn millis(day: i64) -> Value {
    json!(day * DAY * 1000)
}

/// `ee.ImageCollection(id).select(BANDS).filterDate(start, end)`, `end` excluded.
fn collection(id: &str, start: i64, end: i64) -> Value {
    let range = call("DateRange", &[("start", call("Date", &[("value", c(millis(start)))])), ("end", call("Date", &[("value", c(millis(end)))]))]);
    let filter = call("Filter.dateRangeContains", &[("leftValue", range), ("rightField", c(json!("system:time_start")))]);
    call("Collection.filter", &[("collection", call("ImageCollection.load", &[("id", c(json!(id)))])), ("filter", filter)])
}

fn unmask(image: Value) -> Value {
    call("Image.unmask", &[("input", image), ("value", call("Image.constant", &[("value", c(json!(MASK)))])), ("sameFootprint", c(json!(false)))])
}

fn select(image: Value, bands: &[&str]) -> Value {
    call("Image.select", &[("input", image), ("bandSelectors", c(json!(bands)))])
}

/// One MODIS image as a single u16 band, a quarter of the bytes of its two bands as xee reads
/// them (int32 each), and lossless for what the ingest rule (`kernels::masked`) looks at: the
/// snow cover or its absence, and whether the class is one of the invalid ones. Every step is
/// integer arithmetic on the image's own pixels, done before the one resampling to the grid.
fn packed(id: &str) -> Value {
    let image = call("Image.load", &[("id", c(json!(id)))]);
    let constant = |v: u32| call("Image.constant", &[("value", c(json!(v)))]);
    let fill = |image: Value, v: u32| call("Image.unmask", &[("input", image), ("value", constant(v)), ("sameFootprint", c(json!(false)))]);
    let invalid: Vec<i64> = kernels::INVALID_CLASSES.iter().map(|&c| c as i64).collect();
    let flag = call(
        "Image.remap",
        &[("image", select(image.clone(), &[BANDS[1]])), ("from", c(json!(invalid))), ("to", c(json!(vec![1; invalid.len()]))), ("defaultValue", c(json!(0)))],
    );
    let flag = call("Image.multiply", &[("image1", fill(flag, 0)), ("image2", constant(CLASS_INVALID))]);
    call("Image.toUint16", &[("value", call("Image.add", &[("image1", fill(select(image, &[BANDS[0]]), SNOW_NONE)), ("image2", flag)]))])
}

/// `system:time_start` of the newest image of a collection, in milliseconds. Not filtered by date:
/// on an empty collection `Element.get` fails instead of giving nothing.
fn newest(id: &str) -> Value {
    let newest = call("Collection.limit", &[("collection", call("ImageCollection.load", &[("id", c(json!(id)))])), ("key", c(json!("system:time_start"))), ("ascending", c(json!(false)))]);
    call("Element.get", &[("object", call("Collection.first", &[("collection", newest)])), ("property", c(json!("system:time_start")))])
}

/// The latest day of the series, from the `newest` of Terra and of Aqua: that of Terra, as in the
/// reference, and once Terra has ended that of Aqua.
fn latest(terra: &Value, aqua: &Value) -> Res<i64> {
    let day = |ms: &Value| ms.as_i64().map(|ms| ms.div_euclid(DAY * 1000)).ok_or("Earth Engine gave no latest MODIS date");
    let (terra, aqua) = (day(terra)?, day(aqua)?);
    Ok(if terra < TERRA_LAST { terra } else { terra.max(aqua) })
}

/// The day of the newest image in Earth Engine (days since 1970-01-01), in one small request.
/// A run ends before it, as in the reference: its last output day is 3 days earlier.
pub fn latest_day(client: &Client) -> Res<i64> {
    let both = client.value(root(list(vec![newest(TERRA), newest(AQUA)])))?;
    latest(&both[0], &both[1])
}

impl Earth {
    pub fn open(ask: &Ask, client: Client) -> Res<Earth> {
        let client = Arc::new(client);
        let region = Region::read(ask.shapefile)?;
        let (mut start, mut end) = (date(ask.start)?, date(ask.end)?);
        if start > end {
            return Err(format!("the first day ({}) is after the last ({})", ask.start, ask.end).into());
        }
        start = start.max(first_day());

        // 1. the latest images, and the bounds of the region as the server computes them
        let features: Vec<Value> = region
            .ee_geometries()
            .into_iter()
            .map(|g| {
                let ctor = format!("GeometryConstructors.{}", g["type"].as_str().unwrap_or("Polygon"));
                let geometry = call(&ctor, &[("coordinates", c(g["coordinates"].clone())), ("geodesic", c(json!(true)))]);
                call("Feature", &[("geometry", geometry), ("metadata", c(json!({})))])
            })
            .collect();
        let geometry = call("Collection.geometry", &[("collection", call("Collection", &[("features", list(features))]))]);
        let bounds = call("Geometry.bounds", &[("geometry", geometry), ("maxError", call("ErrorMargin", &[("value", c(json!(1)))]))]);
        let latest_and_bounds = root(list(vec![newest(TERRA), newest(AQUA), bounds]));

        // 2. the images of the dates and the scale, asked at the same time as step 1: the end is
        // clamped once the latest date is known, and the images from that day on are dropped then
        let aqua_coll = (end >= AQUA_FIRST).then(|| collection(AQUA, start.max(AQUA_FIRST), end));
        let props = |coll: Value| {
            let reducer = call("Reducer.repeat", &[("reducer", call("Reducer.toList", &[])), ("count", c(json!(2)))]);
            let table = call("Collection.reduceColumns", &[("collection", coll), ("reducer", reducer), ("selectors", c(json!(["system:id", "system:time_start"])))]);
            call("Dictionary.get", &[("dictionary", table), ("key", c(json!("list")))])
        };
        let terra_coll = collection(TERRA, start, end);
        // the images of both satellites lie on one grid: after Terra's last day it is read from Aqua's
        let gridded = aqua_coll.as_ref().filter(|_| start > TERRA_LAST).unwrap_or(&terra_coll).clone();
        let scale = call("Image.projection", &[("image", select(call("Collection.first", &[("collection", gridded)]), &BANDS))]);
        let scale = call("Projection.nominalScale", &[("proj", scale)]);
        let mut asks = vec![props(terra_coll), scale];
        asks.extend(aqua_coll.map(props));
        let (first, second) = std::thread::scope(|s| {
            let first = s.spawn(|| client.value(latest_and_bounds));
            let second = client.value(root(list(asks)));
            (first.join().unwrap(), second)
        });
        let first = first?;
        let latest_day = latest(&first[0], &first[1])?;
        // the reference clamps the end to the latest image's date, which filterDate then excludes
        end = end.min(latest_day);
        if start > end {
            return Err(format!("no MODIS image for these dates: Earth Engine has them from {} to {}", iso_date(first_day() * DAY), iso_date(latest_day * DAY)).into());
        }
        if end - start < 6 {
            let why = if start == first_day() { " (MODIS begins on 2000-02-24)" } else if end == latest_day { " (the latest MODIS image is from then)" } else { "" };
            return Err(format!("the dates must span at least 6 days for the 6-day window, here {} to {}{why}", iso_date(start * DAY), iso_date(end * DAY)).into());
        }
        let ring = first[2]["coordinates"][0].as_array().ok_or("Earth Engine gave no bounds for the region")?;
        let xy: Vec<[f64; 2]> = ring.iter().filter_map(|p| Some([p[0].as_f64()?, p[1].as_f64()?])).collect();
        let fold = |i: usize, f: fn(f64, f64) -> f64| xy.iter().map(|p| p[i]).reduce(f).unwrap_or(f64::NAN);
        let (x_min, y_min, x_max, y_max) = (fold(0, f64::min), fold(1, f64::min), fold(0, f64::max), fold(1, f64::max));
        let second = second?;
        // a sensor's images before the (clamped) end, and their times in milliseconds
        let sensor = |v: &Value| -> Res<(Sensor, Vec<i64>)> {
            let ids: Vec<String> = v[0].as_array().ok_or("no image list")?.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect();
            let ms: Vec<i64> = v[1].as_array().ok_or("no image times")?.iter().filter_map(Value::as_i64).collect();
            if ids.len() != ms.len() || ms.windows(2).any(|w| w[0] > w[1]) {
                return Err("Earth Engine listed the images out of time order".into());
            }
            let keep = ms.iter().take_while(|m| m.div_euclid(DAY * 1000) < end).count();
            Ok((Sensor { ids: ids[..keep].to_vec(), days: ms[..keep].iter().map(|m| m.div_euclid(DAY * 1000)).collect() }, ms[..keep].to_vec()))
        };
        let (terra, mut ms) = sensor(&second[0])?;
        let mut aqua = None;
        if second.get(2).is_some() {
            let (images, times) = sensor(&second[2])?;
            // the days of the series after Terra's last one: those of Aqua's images
            let last = terra.days.last().map_or(TERRA_LAST, |day| TERRA_LAST.max(*day));
            ms.extend(images.days.iter().zip(times).filter(|(day, _)| **day > last).map(|(_, ms)| ms));
            aqua = Some(images).filter(|s| !s.ids.is_empty());
        }
        let days: Vec<i64> = ms.iter().map(|m| m.div_euclid(DAY * 1000)).collect();
        if days.is_empty() {
            return Err("no MODIS image for these dates".into());
        }
        let scale = second[1].as_f64().ok_or("Earth Engine gave no scale")? * 0.00001;

        // 3. the grid, its coordinates and the DEM, every request at once. xee's tiles are 512 wide
        // and 256 high for MODIS and the DEM alike: xee sizes them for 4-byte values, since Earth
        // Engine calls every integer band "int" (xee _parse_dtype, _auto_chunks). The coordinates
        // come in 1-pixel strips of the same tiles: Earth Engine computes each one from its
        // tile's origin, and another origin can change the last bit (seen on a real basin).
        let size = |span: f64| ((span / scale).round_ties_even() as i64).max(1) as usize;
        let (nx, ny) = (size(x_max - x_min), size(y_max - y_min));
        // the core holds a few dozen days of the whole grid in 8-byte values: past 25 million
        // pixels (a region some 2,500 km across) a run would not fit in a usual computer
        if nx * ny > 25_000_000 {
            return Err(format!("the region is {nx} x {ny} MODIS pixels of about 500 m: too large for one run, split it into smaller regions").into());
        }
        let grid = [x_min, y_min, scale];
        let spans = |n: usize, step: usize| -> Vec<(usize, usize)> { (0..n).step_by(step).map(|a| (a, (a + step).min(n))).collect() };
        let coord_image = root(unmask(call("Image.pixelCoordinates", &[("projection", call("Projection", &[("crs", c(json!("EPSG:4326")))]))])));
        let dem_image = root(unmask(select(call("Image.load", &[("id", c(json!(DEM)))]), &["elevation"])));
        let mut jobs: Vec<(Option<&str>, [usize; 4])> = Vec::new();
        jobs.extend(spans(nx, TILE[0]).into_iter().map(|(a, b)| (Some("x"), [a, 0, b, 1])));
        jobs.extend(spans(ny, TILE[1]).into_iter().map(|(a, b)| (Some("y"), [0, a, 1, b])));
        for (y0, y1) in spans(ny, TILE[1]) {
            jobs.extend(spans(nx, TILE[0]).into_iter().map(|(x0, x1)| (None, [x0, y0, x1, y1])));
        }
        let answers: Vec<Res<crate::npy::Npy>> = std::thread::scope(|s| {
            let asked: Vec<_> = jobs
                .iter()
                .map(|(band, t)| {
                    let (image, bands) = match band {
                        Some(b) => (&coord_image, Some([*b])),
                        None => (&dem_image, None),
                    };
                    let (client, grid) = (&client, &grid);
                    s.spawn(move || crate::npy::Npy::parse(client.pixels(image.clone(), grid_of(grid, *t), bands.as_ref().map(|b| &b[..]), "NPY")?))
                })
                .collect();
            asked.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let (mut lon, mut lat_up, mut dem) = (Vec::with_capacity(nx), Vec::with_capacity(ny), vec![f64::NAN; nx * ny]);
        let mut dem_tiles = Vec::new();
        for ((band, t), npy) in jobs.iter().zip(answers) {
            let npy = npy?;
            match band {
                Some("x") => lon.extend((0..npy.height * npy.width).map(|i| npy.f64(0, i))),
                Some(_) => lat_up.extend((0..npy.height * npy.width).map(|i| npy.f64(0, i))),
                None => dem_tiles.push((*t, npy)),
            }
        }
        if lon.len() != nx || lat_up.len() != ny {
            return Err("Earth Engine gave coordinates for another grid".into());
        }
        // the region mask; MODIS and the DEM are masked each on its own coordinates in the
        // reference, and with the same tiles they are the same coordinates
        let kept = roi::mask(&lat_up, &lon, region.first());
        let outside: Vec<bool> = (0..ny).rev().flat_map(|y| kept[y * nx..(y + 1) * nx].iter().map(|k| !k).collect::<Vec<_>>()).collect();

        // 4. the DEM, clipped
        for ([x0, y0, ..], npy) in dem_tiles {
            for yy in 0..npy.height {
                for xx in 0..npy.width {
                    let v = npy.f32(0, yy * npy.width + xx);
                    let p = (ny - 1 - (y0 + yy)) * nx + x0 + xx;
                    dem[p] = if v == MASKED || outside[p] { f64::NAN } else { v as f64 };
                }
            }
        }

        // without one elevation every pixel counts as outside: days of nothing would be computed
        if dem.iter().all(|z| z.is_nan()) {
            return Err(if outside.iter().all(|out| *out) { "the region holds the centre of no MODIS pixel (about 500 m wide): choose a larger one" } else { NO_ELEVATION }.into());
        }

        // 5. the windows of days the core will ask for, and how many days one request holds
        let tile = [nx.min(TILE[0]), ny.min(TILE[1])];
        // 8 days a request was the fastest over a year of a real basin (4: 14 s, 8: 12 s, 16: 12 s, 48: 17 s)
        let days_per_request = (REQUEST_BYTES / (tile[0] * tile[1] * 2)).clamp(1, 8);
        let window_days = (WINDOW_BYTES / (nx * ny * (8 + 2 * (AHEAD + 1)))).clamp(1, 48);
        // the series begins with the days of Terra's images: the first `n_terra` are theirs
        let (n, n_terra) = (days.len(), terra.days.len());
        let windows = (0..n)
            .step_by(window_days)
            .map(|i| {
                let first = days[i];
                let end = if i + window_days < n { days[i + window_days] } else { first.max(days[n - 1] + 1) };
                let aqua = aqua.as_ref().map(|a| (0..a.days.len()).filter(|&k| a.days[k] >= first && a.days[k] < end).collect()).unwrap_or_default();
                Window { first, terra: i.min(n_terra)..(i + window_days).min(n_terra), aqua }
            })
            .collect();
        Ok(Earth {
            client,
            secs: ms.iter().map(|m| m.div_euclid(1000)).collect(),
            terra,
            aqua,
            lat: lat_up.into_iter().rev().collect(),
            lon,
            grid,
            dem,
            outside: outside.into(),
            windows,
            days_per_request,
            window_days,
            tile,
            shared: Arc::default(),
            stop: Arc::default(),
            region: region.name,
        })
    }

    pub fn days(&self) -> (i64, i64) {
        (self.secs[0].div_euclid(DAY), self.secs[self.secs.len() - 1].div_euclid(DAY))
    }

    /// Queue the downloads of the windows from `w0` on, a few ahead of the one being computed,
    /// on as many threads as requests may be in flight.
    fn start(&self, w0: usize) {
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        if s.started.is_some() {
            return;
        }
        s.started = Some(w0);
        s.consumed = w0;
        drop(s);
        let tasks: Vec<Vec<Task>> = self.windows.iter().enumerate().map(|(w, win)| self.tasks(w, win)).collect();
        let (shared, stop) = (self.shared.clone(), self.stop.clone());
        let npx = self.lat.len() * self.lon.len();
        let sizes: Vec<usize> = self.windows.iter().map(|w| (w.terra.len() + w.aqua.len()) * npx).collect();
        std::thread::spawn(move || {
            let (lock, cv) = &*shared;
            for (w, list) in tasks.into_iter().enumerate().skip(w0) {
                let mut s = lock.lock().unwrap();
                while w > s.consumed + AHEAD && !stop.load(Relaxed) && s.error.is_none() {
                    s = cv.wait(s).unwrap();
                }
                if stop.load(Relaxed) || s.error.is_some() {
                    return;
                }
                s.ready.insert(w, (vec![NONE; sizes[w]], list.len()));
                s.queue.extend(list);
                cv.notify_all();
            }
        });
        for _ in 0..24 {
            let (shared, stop, me) = (self.shared.clone(), self.stop.clone(), self.worker());
            std::thread::spawn(move || {
                let (lock, cv) = &*shared;
                loop {
                    let task = {
                        let mut s = lock.lock().unwrap();
                        loop {
                            if stop.load(Relaxed) || s.error.is_some() {
                                return;
                            }
                            if let Some(t) = s.queue.pop_front() {
                                break t;
                            }
                            s = cv.wait(s).unwrap();
                        }
                    };
                    let got = me.fetch(&task);
                    let mut s = lock.lock().unwrap();
                    match got {
                        Ok(values) => {
                            if let Some((buf, left)) = s.ready.get_mut(&task.window) {
                                me.place(&task, &values, buf);
                                *left -= 1;
                            }
                        }
                        Err(e) => s.error = Some(e.to_string()),
                    }
                    cv.notify_all();
                }
            });
        }
        cv.notify_all();
    }

    fn tasks(&self, w: usize, win: &Window) -> Vec<Task> {
        let [tw, th] = self.tile;
        let (nx, ny) = (self.lon.len(), self.lat.len());
        let mut out = Vec::new();
        let terra: Vec<usize> = win.terra.clone().collect();
        let n_terra = terra.len();
        for (aqua, images, slot0) in [(false, terra, 0), (true, win.aqua.clone(), n_terra)] {
            for (k, part) in images.chunks(self.days_per_request).enumerate() {
                for y0 in (0..ny).step_by(th) {
                    for x0 in (0..nx).step_by(tw) {
                        let slots = (0..part.len()).map(|i| slot0 + k * self.days_per_request + i).collect();
                        out.push(Task { window: w, aqua, images: part.to_vec(), slots, tile: [x0, y0, (x0 + tw).min(nx), (y0 + th).min(ny)] });
                    }
                }
            }
        }
        out
    }

    fn worker(&self) -> Fetcher {
        Fetcher {
            client: self.client.clone(),
            terra: self.terra.ids.clone(),
            aqua: self.aqua.as_ref().map(|a| a.ids.clone()).unwrap_or_default(),
            grid: self.grid,
            nx: self.lon.len(),
            ny: self.lat.len(),
            outside: self.outside.clone(),
        }
    }
}

/// What one download thread needs.
struct Fetcher {
    client: Arc<Client>,
    terra: Vec<String>,
    aqua: Vec<String>,
    grid: [f64; 3],
    nx: usize,
    ny: usize,
    outside: Arc<[bool]>,
}

impl Fetcher {
    /// The masked values of the task's images over its tile, image after image, rows from the
    /// south, as u16 (`NONE` for none).
    fn fetch(&self, t: &Task) -> Res<Vec<u16>> {
        let ids = if t.aqua { &self.aqua } else { &self.terra };
        let images: Vec<Value> = t.images.iter().map(|&i| packed(&ids[i])).collect();
        let stack = call("ImageCollection.toBands", &[("collection", call("ImageCollection.fromImages", &[("images", list(images))]))]);
        let tif = crate::tiff::Tiff::parse(&self.client.pixels(root(stack), grid_of(&self.grid, t.tile), None, "GEO_TIFF")?)?;
        let [x0, y0, x1, y1] = t.tile;
        if (tif.width, tif.height, tif.bands) != (x1 - x0, y1 - y0, t.images.len()) {
            return Err("Earth Engine answered with another tile than the one asked for".into());
        }
        let px = tif.width * tif.height;
        let mut out = vec![NONE; px * t.images.len()];
        for k in 0..t.images.len() {
            for i in 0..px {
                let (yy, xx) = (i / tif.width, i % tif.width);
                let p = (self.ny - 1 - (y0 + yy)) * self.nx + x0 + xx;
                let u = tif.get(k, i) as u32;
                let snow = u % CLASS_INVALID;
                if u >= 2 * CLASS_INVALID || snow > SNOW_NONE {
                    return Err(format!("unexpected value {u} from Earth Engine").into());
                }
                let value = if snow == SNOW_NONE { f64::NAN } else { snow as f64 };
                // any invalid class drops the pixel alike: 200 stands for all of them
                let class = if u >= CLASS_INVALID { kernels::INVALID_CLASSES[0] } else { f64::NAN };
                let v = kernels::masked(value, class, self.outside[p]);
                out[k * px + i] = if v.is_nan() {
                    NONE
                } else if v >= 0.0 && v < NONE as f64 && v.fract() == 0.0 {
                    v as u16
                } else {
                    return Err(format!("unexpected snow cover value {v} from Earth Engine").into());
                };
            }
        }
        Ok(out)
    }

    fn place(&self, t: &Task, values: &[u16], buf: &mut [u16]) {
        let [x0, y0, x1, y1] = t.tile;
        let (w, px, npx) = (x1 - x0, (x1 - x0) * (y1 - y0), self.nx * self.ny);
        for (k, &slot) in t.slots.iter().enumerate() {
            for i in 0..px {
                let p = (self.ny - 1 - (y0 + i / w)) * self.nx + x0 + i % w;
                buf[slot * npx + p] = values[k * px + i];
            }
        }
    }
}

/// xee's `project`: the grid of a tile, with a positive y scale (rows from the south).
/// xee's tile, width and height in pixels (see `Earth::open`).
const TILE: [usize; 2] = [512, 256];

fn grid_of(grid: &[f64; 3], [x0, y0, x1, y1]: [usize; 4]) -> Value {
    let [x_min, y_min, scale] = *grid;
    json!({
        "dimensions": {"width": x1 - x0, "height": y1 - y0},
        "affineTransform": {"translateX": scale * x0 as f64 + x_min, "translateY": scale * y0 as f64 + y_min, "scaleX": scale, "scaleY": scale},
        "crsCode": "EPSG:4326",
    })
}

impl Drop for Earth {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        self.shared.1.notify_all();
    }
}

impl Source for Earth {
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
        &self.secs
    }
    fn has_aqua(&self) -> bool {
        self.aqua.is_some()
    }
    fn window(&self) -> usize {
        self.window_days
    }
    fn fill(&self, first: i64, frames: &mut [Vec<f64>], outside: &[bool], pool: &rayon::ThreadPool) -> Res<()> {
        let w = self.windows.iter().position(|w| w.first == first).ok_or("asked for days that do not start a window")?;
        self.start(w);
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        let values = loop {
            if let Some(e) = &s.error {
                return Err(e.clone().into());
            }
            if s.ready.get(&w).is_some_and(|(_, left)| *left == 0) {
                break s.ready.remove(&w).unwrap().0;
            }
            s = cv.wait(s).unwrap();
        };
        s.consumed = w + 1;
        cv.notify_all();
        drop(s);
        let (win, npx) = (&self.windows[w], self.lat.len() * self.lon.len());
        let n_terra = win.terra.len();
        let value = |v: u16| if v == NONE { f64::NAN } else { v as f64 };
        let day_of = |slot: usize| if slot < n_terra { self.terra.days[win.terra.start + slot] } else { self.aqua.as_ref().unwrap().days[win.aqua[slot - n_terra]] };
        pool.install(|| {
            use rayon::prelude::*;
            let mut by_frame: Vec<Vec<usize>> = vec![Vec::new(); frames.len()];
            for slot in 0..n_terra + win.aqua.len() {
                let d = day_of(slot);
                if d >= first && d < first + frames.len() as i64 {
                    by_frame[(d - first) as usize].push(slot);
                }
            }
            frames.par_iter_mut().zip(by_frame).for_each(|(frame, slots)| {
                if slots.first().is_none_or(|&slot| slot >= n_terra) {
                    frame.fill(f64::NAN); // no Terra image: this frame still holds another day
                }
                for slot in slots {
                    let src = &values[slot * npx..(slot + 1) * npx];
                    // NaN outside the region: on the MODIS grid's own mask (in `values`) and,
                    // as for every source, where the DEM is NaN
                    let cells = frame.iter_mut().zip(src).zip(outside);
                    if slot < n_terra {
                        cells.for_each(|((d, &v), &out)| *d = if out { f64::NAN } else { value(v) });
                    } else {
                        cells.for_each(|((d, &v), &out)| *d = kernels::merge(*d, if out { f64::NAN } else { value(v) }));
                    }
                }
            });
        });
        Ok(())
    }
}

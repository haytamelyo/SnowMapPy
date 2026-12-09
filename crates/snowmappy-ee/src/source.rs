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
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};

use serde_json::{Value, json};
use snowmappy_core::pipeline::Source;
use snowmappy_core::time::{DAY, days_from_civil, iso_date};
use snowmappy_core::{Res, kernels, roi};

use crate::rest::expr::{c, call, list, root};
use crate::rest::Client;
use crate::shp::Region;

const TERRA: &str = "MODIS/061/MOD10A1";
const AQUA: &str = "MODIS/061/MYD10A1";
const DEM: &str = "USGS/SRTMGL1_003";
const BANDS: [&str; 2] = ["NDSI_Snow_Cover", "NDSI_Snow_Cover_Class"];
const FIRST_DAY: (i64, i64, i64) = (2000, 2, 24);
const AQUA_FIRST_DAY: (i64, i64, i64) = (2002, 7, 4);
/// xee's mask value, and what it becomes in float32
const MASK: i64 = 2147483647;
const MASKED: f32 = 2147483648.0;
/// computePixels answers at most 48 MiB; pixels are counted at 4 bytes once unmasked
const REQUEST_BYTES: usize = 48 << 20;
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
    secs: Vec<i64>,
    lat: Vec<f64>, // north to south
    lon: Vec<f64>,
    grid: [f64; 3], // x_min, y_min, scale
    dem: Vec<f64>,
    /// outside the region on the MODIS coordinates (north to south)
    outside: Arc<[bool]>,
    windows: Vec<Window>,
    days_per_request: usize,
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
    call("Image.unmask", &[("input", image), ("value", c(json!(MASK))), ("sameFootprint", c(json!(false)))])
}

fn select(image: Value, bands: &[&str]) -> Value {
    call("Image.select", &[("input", image), ("bandSelectors", c(json!(bands)))])
}

impl Earth {
    pub fn open(ask: &Ask, client: Client) -> Res<Earth> {
        let client = Arc::new(client);
        let region = Region::read(ask.shapefile)?;
        let (mut start, mut end) = (date(ask.start)?, date(ask.end)?);
        if start > end {
            return Err(format!("the first day ({}) is after the last ({})", ask.start, ask.end).into());
        }
        start = start.max(days_from_civil(FIRST_DAY.0, FIRST_DAY.1, FIRST_DAY.2));

        // 1. the latest Terra image, and the bounds of the region as the server computes them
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
        let latest = call("Collection.limit", &[("collection", call("ImageCollection.load", &[("id", c(json!(TERRA)))])), ("key", c(json!("system:time_start"))), ("ascending", c(json!(false)))]);
        let latest = call("Element.get", &[("object", call("Collection.first", &[("collection", latest)])), ("property", c(json!("system:time_start")))]);
        let bounds = call("Geometry.bounds", &[("geometry", geometry), ("maxError", c(json!(1)))]);
        let first = client.value(root(list(vec![latest, bounds])))?;
        let latest_day = first[0].as_i64().ok_or("Earth Engine gave no latest MODIS date")?.div_euclid(DAY * 1000);
        // the reference clamps the end to the latest image's date, which filterDate then excludes
        end = end.min(latest_day);
        if start > end {
            return Err(format!("no MODIS image yet for these dates: the latest is from {}", iso_date(latest_day * DAY)).into());
        }
        if end - start < 6 {
            return Err(format!("the dates must span at least 6 days for the 6-day window, here {} to {}", iso_date(start * DAY), iso_date(end * DAY)).into());
        }
        let ring = first[1]["coordinates"][0].as_array().ok_or("Earth Engine gave no bounds for the region")?;
        let xy: Vec<[f64; 2]> = ring.iter().filter_map(|p| Some([p[0].as_f64()?, p[1].as_f64()?])).collect();
        let fold = |i: usize, f: fn(f64, f64) -> f64| xy.iter().map(|p| p[i]).reduce(f).unwrap_or(f64::NAN);
        let (x_min, y_min, x_max, y_max) = (fold(0, f64::min), fold(1, f64::min), fold(0, f64::max), fold(1, f64::max));

        // 2. the images of the dates, and the scale
        let aqua_first = days_from_civil(AQUA_FIRST_DAY.0, AQUA_FIRST_DAY.1, AQUA_FIRST_DAY.2);
        let aqua_range = (end >= aqua_first).then(|| (start.max(aqua_first), end));
        let props = |coll: Value| {
            let reducer = call("Reducer.repeat", &[("reducer", call("Reducer.toList", &[])), ("count", c(json!(2)))]);
            let table = call("Collection.reduceColumns", &[("collection", coll), ("reducer", reducer), ("selectors", c(json!(["system:id", "system:time_start"])))]);
            call("Dictionary.get", &[("dictionary", table), ("key", c(json!("list")))])
        };
        let terra_coll = collection(TERRA, start, end);
        let scale = call("Image.projection", &[("image", select(call("Collection.first", &[("collection", terra_coll.clone())]), &BANDS))]);
        let scale = call("Projection.nominalScale", &[("proj", scale)]);
        let mut asks = vec![props(terra_coll), scale];
        if let Some((a0, a1)) = aqua_range {
            asks.push(props(collection(AQUA, a0, a1)));
        }
        let second = client.value(root(list(asks)))?;
        let sensor = |v: &Value| -> Res<Sensor> {
            let ids: Vec<String> = v[0].as_array().ok_or("no image list")?.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect();
            let ms: Vec<i64> = v[1].as_array().ok_or("no image times")?.iter().filter_map(Value::as_i64).collect();
            if ids.len() != ms.len() || ms.windows(2).any(|w| w[0] > w[1]) {
                return Err("Earth Engine listed the images out of time order".into());
            }
            Ok(Sensor { ids, days: ms.iter().map(|m| m.div_euclid(DAY * 1000)).collect() })
        };
        let terra = sensor(&second[0])?;
        let ms: Vec<i64> = second[0][1].as_array().map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
        if terra.ids.is_empty() {
            return Err("no Terra image for these dates".into());
        }
        let aqua = if aqua_range.is_some() { Some(sensor(&second[2])?).filter(|s| !s.ids.is_empty()) } else { None };
        let scale = second[1].as_f64().ok_or("Earth Engine gave no scale")? * 0.00001;

        // 3. the grid, its coordinates and the region masks (MODIS and DEM each on their own)
        let size = |span: f64| ((span / scale).round_ties_even() as i64).max(1) as usize;
        let (nx, ny) = (size(x_max - x_min), size(y_max - y_min));
        let grid = [x_min, y_min, scale];
        let coords = |chunk: [usize; 2]| -> Res<(Vec<f64>, Vec<f64>)> {
            let image = unmask(call("Image.pixelCoordinates", &[("projection", call("Projection", &[("crs", c(json!("EPSG:4326")))]))]));
            let axis = |n: usize, step: usize, band: &str| -> Res<Vec<f64>> {
                let tiles: Vec<[usize; 4]> = (0..n.div_ceil(step)).map(|i| (i * step, (i * step + step).min(n))).map(|(a, b)| if band == "x" { [a, 0, b, 1] } else { [0, a, 1, b] }).collect();
                let got: Res<Vec<Vec<f64>>> = tiles.iter().map(|t| {
                    let npy = crate::npy::Npy::parse(client.pixels(root(image.clone()), grid_of(&grid, *t), Some(&[band]))?)?;
                    Ok((0..npy.height * npy.width).map(|i| npy.f64(0, i)).collect())
                }).collect();
                Ok(got?.concat())
            };
            Ok((axis(nx, chunk[0], "x")?, axis(ny, chunk[1], "y")?))
        };
        // xee's tiles: 1024 x 512 for the 1-byte MODIS bands, 512 x 512 for the 2-byte DEM
        let (lon, lat_up) = coords([1024, 512])?;
        let (dem_lon, dem_lat_up) = coords([512, 512])?;
        if lon.len() != nx || lat_up.len() != ny || dem_lon.len() != nx || dem_lat_up.len() != ny {
            return Err("Earth Engine gave coordinates for another grid".into());
        }
        let outside_of = |lat_up: &[f64], lon: &[f64]| -> Vec<bool> {
            let kept = roi::mask(lat_up, lon, region.first());
            (0..ny).rev().flat_map(|y| kept[y * nx..(y + 1) * nx].iter().map(|k| !k).collect::<Vec<_>>()).collect()
        };
        let outside = outside_of(&lat_up, &lon);
        let dem_outside = outside_of(&dem_lat_up, &dem_lon);

        // 4. the DEM, clipped
        let dem_image = root(unmask(select(call("Image.load", &[("id", c(json!(DEM)))]), &["elevation"])));
        let mut dem = vec![f64::NAN; nx * ny];
        for y0 in (0..ny).step_by(512) {
            for x0 in (0..nx).step_by(512) {
                let t = [x0, y0, (x0 + 512).min(nx), (y0 + 512).min(ny)];
                let npy = crate::npy::Npy::parse(client.pixels(dem_image.clone(), grid_of(&grid, t), None)?)?;
                for yy in 0..npy.height {
                    for xx in 0..npy.width {
                        let v = npy.f32(0, yy * npy.width + xx);
                        let p = (ny - 1 - (y0 + yy)) * nx + x0 + xx;
                        dem[p] = if v == MASKED || dem_outside[p] { f64::NAN } else { v as f64 };
                    }
                }
            }
        }

        // 5. the windows of days the core will ask for, and how many days one request holds
        let tile = [nx.min(1024), ny.min(512)];
        let days_per_request = (REQUEST_BYTES / (tile[0] * tile[1] * 2 * 4)).clamp(1, 48);
        let n = terra.days.len();
        let windows = (0..n)
            .step_by(days_per_request)
            .map(|i| {
                let first = terra.days[i];
                let end = if i + days_per_request < n { terra.days[i + days_per_request] } else { first.max(terra.days[n - 1] + 1) };
                let aqua = aqua.as_ref().map(|a| (0..a.days.len()).filter(|&k| a.days[k] >= first && a.days[k] < end).collect()).unwrap_or_default();
                Window { first, terra: i..(i + days_per_request).min(n), aqua }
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
            tile,
            shared: Arc::default(),
            stop: Arc::default(),
            region: region.name,
        })
    }

    pub fn days(&self) -> (i64, i64) {
        (self.terra.days[0], *self.terra.days.last().unwrap())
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
        let images: Vec<Value> = t.images.iter().map(|&i| select(call("Image.load", &[("id", c(json!(ids[i])))]), &BANDS)).collect();
        let stack = call("ImageCollection.toBands", &[("collection", call("ImageCollection.fromImages", &[("images", list(images))]))]);
        let npy = crate::npy::Npy::parse(self.client.pixels(root(unmask(stack)), grid_of(&self.grid, t.tile), None)?)?;
        let [x0, y0, x1, y1] = t.tile;
        if (npy.width, npy.height, npy.bands()) != (x1 - x0, y1 - y0, 2 * t.images.len()) {
            return Err("Earth Engine answered with another tile than the one asked for".into());
        }
        let px = npy.width * npy.height;
        let mut out = vec![NONE; px * t.images.len()];
        for k in 0..t.images.len() {
            for i in 0..px {
                let (yy, xx) = (i / npy.width, i % npy.width);
                let p = (self.ny - 1 - (y0 + yy)) * self.nx + x0 + xx;
                let f = |b: usize| -> f64 {
                    let v = npy.f32(b, i);
                    if v == MASKED { f64::NAN } else { v as f64 }
                };
                let v = kernels::masked(f(2 * k), f(2 * k + 1), self.outside[p]);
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
        self.days_per_request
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

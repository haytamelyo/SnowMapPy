//! The Earth Engine source against a stand-in server on 127.0.0.1 that answers the way Earth
//! Engine does (same requests, same answer formats), with pixel values made up from their
//! place and day. Checks: the requests (dates, grid, tiles, bands), coordinates, the DEM and
//! its mask, the frames given to the core (rows north to south, the class mask, the mask
//! value, Aqua only where Terra has none, NaN outside the region), the date clamps, the days
//! after Terra's last one (Aqua's alone), that a region without elevation is refused, and that the
//! project id never shows in an error.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use snowmappy_core::pipeline::Source;
use snowmappy_core::{kernels, roi};
use snowmappy_ee::auth::Tokens;
use snowmappy_ee::rest::Client;
use snowmappy_ee::source::{Ask, Earth, latest_day};

const SCALE: f64 = 463.312716528 ; // nominal scale in metres
const DAY_MS: i64 = 86_400_000;
const PROJECT: &str = "secret-project-123";

struct Fixed;
impl Tokens for Fixed {
    fn token(&self) -> snowmappy_core::Res<String> {
        Ok("token-abc".into())
    }
    fn expire(&self) {}
}

fn day(y: i64, m: i64, d: i64) -> i64 {
    snowmappy_core::time::days_from_civil(y, m, d)
}

/// The made-up pixels: value and class of image `day` at column `x`, row from the south `y`.
fn pixel(aqua: bool, day: i64, x: usize, y: usize) -> (i64, i64) {
    let h = (x * 7 + y * 13 + day as usize * 5 + aqua as usize * 3) as i64;
    let v = if h % 17 == 0 { 2147483647 } else { h % 130 };
    let c = if h % 5 == 0 { 250 } else if h % 7 == 0 { 200 } else { h % 4 };
    (v, c)
}
fn elevation(x: usize, y: usize) -> i64 {
    if (x + y) % 19 == 0 { 2147483647 } else { 500 + (x * 37 + y * 11) as i64 % 2500 }
}

/// The days the server has: Terra every day but two, up to its last one, Aqua every other day.
fn has(aqua: bool, d: i64) -> bool {
    if aqua { d % 2 == 0 } else { (d - day(2020, 1, 1)) % 9 != 4 && d <= day(2026, 12, 1) }
}

fn npy(fields: &[(String, &str)], h: usize, w: usize, data: &[u8]) -> Vec<u8> {
    let descr: Vec<String> = fields.iter().map(|(n, t)| format!("('{n}', '{t}')")).collect();
    let mut header = format!("{{'descr': [{}], 'fortran_order': False, 'shape': ({h}, {w}), }}", descr.join(", "));
    while (10 + header.len() + 1) % 64 != 0 {
        header.push(' ');
    }
    header.push('\n');
    let mut out = b"\x93NUMPY\x01\x00".to_vec();
    out.extend((header.len() as u16).to_le_bytes());
    out.extend(header.as_bytes());
    out.extend(data);
    out
}

fn find_all<'a>(v: &'a Value, name: &str, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(m) => {
            if m.get("functionName").and_then(Value::as_str) == Some(name) {
                out.push(v);
            }
            m.values().for_each(|x| find_all(x, name, out));
        }
        Value::Array(a) => a.iter().for_each(|x| find_all(x, name, out)),
        _ => {}
    }
}

/// The stand-in server, whose newest images are of the days `latest` (Terra, Aqua). Returns its
/// address and the request bodies it saw.
fn serve(latest: [i64; 2], bounds: [f64; 4]) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/v1", listener.local_addr().unwrap().port());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let log = log.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut line, mut len, mut auth, mut charged) = (String::new(), 0usize, String::new(), String::new());
                reader.read_line(&mut line).unwrap();
                let path = line.split(' ').nth(1).unwrap_or("").to_owned();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if lower.starts_with("authorization:") {
                        auth = h.trim().to_owned();
                    }
                    if let Some(v) = lower.strip_prefix("x-goog-user-project:") {
                        charged = v.trim().to_owned();
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                log.lock().unwrap().push(format!("{path} {body}"));
                let (status, bytes) = if path.starts_with(&format!("/v1/projects/{charged}/")) {
                    answer(&path, &auth, &body, latest, bounds)
                } else {
                    // Google checks and charges the project of this header, not the one in the address
                    ("403 Forbidden", json!({"error": {"message": "Not signed up for Earth Engine or project is not registered."}}).to_string().into_bytes())
                };
                let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                let _ = stream.write_all(&bytes);
            });
        }
    });
    (url, seen)
}

/// Earth Engine's own checks of an expression, from its published function list
/// (`tests/ee_signatures.json`, saved from `projects/*/algorithms` on 2026-12-09): every function
/// exists, every argument is one of its own, the required ones are there, and a bare value is
/// given only where the type takes one (an Image, an ErrorMargin, a Projection... must be built
/// by a call: Earth Engine answers "Invalid type" otherwise).
fn typed(node: &Value) -> Result<(), String> {
    static SIGS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let sigs = SIGS.get_or_init(|| serde_json::from_str(include_str!("ee_signatures.json")).unwrap());
    if let Some(items) = node.get("arrayValue") {
        return items["values"].as_array().unwrap().iter().try_for_each(typed);
    }
    if let Some(entries) = node.get("dictionaryValue") {
        return entries["values"].as_object().unwrap().values().try_for_each(typed);
    }
    let Some(call) = node.get("functionInvocationValue") else { return Ok(()) };
    let name = call["functionName"].as_str().unwrap();
    let sig = sigs.get(name).ok_or(format!("Unknown function: {name}"))?["arguments"].as_array().unwrap();
    let args = call["arguments"].as_object().unwrap();
    for (arg, value) in args {
        let ty = sig.iter().find(|s| s["name"] == arg.as_str()).ok_or(format!("{name}: unknown argument '{arg}'"))?["type"].as_str().unwrap();
        let bare = ["Object", "Integer", "Long", "Float", "Double", "Number", "Boolean", "String", "<any>"].contains(&ty) || ty.starts_with("List<") || ty.starts_with("Dictionary<");
        if value.get("constantValue").is_some() && !bare {
            return Err(format!("{name}, argument '{arg}': Invalid type. Expected type: {ty}. Actual value: {}", value["constantValue"]));
        }
        typed(value)?;
    }
    match sig.iter().find(|s| s["optional"] == false && !args.contains_key(s["name"].as_str().unwrap())) {
        Some(s) => Err(format!("{name}: argument '{}' is required", s["name"])),
        None => Ok(()),
    }
}

fn answer(path: &str, auth: &str, body: &str, latest: [i64; 2], [x0, y0, x1, y1]: [f64; 4]) -> (&'static str, Vec<u8>) {
    if auth != "Authorization: Bearer token-abc" || !path.starts_with(&format!("/v1/projects/{PROJECT}/")) {
        // like Google's: the project number first, then the project asked for, from character 295 on
        let asked = path.strip_prefix("/v1/projects/").and_then(|p| p.split('/').next()).unwrap_or("");
        let lead = "Earth Engine API has not been used in project 123456789012 before (?project=123456789012).";
        let message = format!("{lead}{}projects/{asked} may not do this", " ".repeat(286 - lead.len()));
        return ("403 Forbidden", json!({"error": {"message": message}}).to_string().into_bytes());
    }
    let req: Value = serde_json::from_str(body).unwrap();
    let e = &req["expression"];
    if let Err(why) = typed(&e["values"]["0"]) {
        return ("400 Bad Request", json!({"error": {"message": why}}).to_string().into_bytes());
    }
    if path.ends_with("value:compute") {
        let mut found = Vec::new();
        find_all(e, "Element.get", &mut found);
        if !found.is_empty() {
            // the newest image of Terra, that of Aqua, and the bounds when they are asked for too
            let asked: Vec<bool> = found.iter().map(|f| f.to_string().contains("MYD")).collect();
            assert_eq!(asked, [false, true]);
            let mut out: Vec<Value> = latest.iter().map(|d| json!(d * DAY_MS + 3_600_000)).collect();
            if e["values"]["0"]["arrayValue"]["values"].as_array().unwrap().len() > 2 {
                out.push(json!({"type": "Polygon", "coordinates": [[[x0, y0], [x1, y0], [x1, y1], [x0, y1], [x0, y0]]]}));
            }
            return ("200 OK", json!({"result": out}).to_string().into_bytes());
        }
        let props = |item: &Value| -> Value {
            let mut filters = Vec::new();
            find_all(item, "Collection.filter", &mut filters);
            let args = &filters[0]["arguments"];
            let id = args["collection"]["functionInvocationValue"]["arguments"]["id"]["constantValue"].as_str().unwrap().to_owned();
            let range = &args["filter"]["functionInvocationValue"]["arguments"]["leftValue"]["functionInvocationValue"]["arguments"];
            let ms = |k: &str| range[k]["functionInvocationValue"]["arguments"]["value"]["constantValue"].as_i64().unwrap();
            let aqua = id.contains("MYD");
            let days: Vec<i64> = (ms("start") / DAY_MS..ms("end") / DAY_MS).filter(|d| has(aqua, *d)).collect();
            let ids: Vec<String> = days.iter().map(|d| format!("{id}/{d}")).collect();
            json!([ids, days.iter().map(|d| d * DAY_MS + 3_600_000).collect::<Vec<_>>()])
        };
        // Terra's images, the scale, then Aqua's images
        let items = e["values"]["0"]["arrayValue"]["values"].as_array().unwrap();
        // the grid is read from an image there is
        let first = props(&items[1]);
        assert!(!first[0].as_array().unwrap().is_empty(), "the scale of no image");
        let mut out = vec![props(&items[0]), json!(SCALE)];
        if items.len() > 2 {
            out.push(props(&items[2]));
        }
        return ("200 OK", json!({"result": out}).to_string().into_bytes());
    }
    // computePixels: the REST name of the NumPy format is NPY (NUMPY_NDARRAY is the Python client's)
    if !["NPY", "GEO_TIFF"].contains(&req["fileFormat"].as_str().unwrap_or("")) {
        return ("400 Bad Request", br#"{"error": {"message": "Invalid value at 'file_format'"}}"#.to_vec());
    }
    let g = &req["grid"];
    let (w, h) = (g["dimensions"]["width"].as_u64().unwrap() as usize, g["dimensions"]["height"].as_u64().unwrap() as usize);
    let t = &g["affineTransform"];
    let (tx, ty, s) = (t["translateX"].as_f64().unwrap(), t["translateY"].as_f64().unwrap(), t["scaleX"].as_f64().unwrap());
    assert_eq!(t["scaleY"].as_f64().unwrap(), s, "rows must run from the south");
    assert_eq!(g["crsCode"], "EPSG:4326");
    // the column and row of the tile's first pixel in the whole grid
    let (gx, gy) = (((tx - x0) / s).round() as usize, ((ty - y0) / s).round() as usize);
    let mut data = Vec::new();
    if let Some(band) = req["bandIds"][0].as_str() {
        for i in 0..w * h {
            let (xx, yy) = (i % w, i / w);
            let v = if band == "x" { tx + s * (xx as f64 + 0.5) } else { ty + s * (yy as f64 + 0.5) };
            data.extend(v.to_le_bytes());
        }
        return ("200 OK", npy(&[(band.into(), "<f8")], h, w, &data));
    }
    let mut loads = Vec::new();
    find_all(e, "Image.load", &mut loads);
    let mut ids: Vec<String> = loads.iter().map(|l| l["arguments"]["id"]["constantValue"].as_str().unwrap().to_owned()).collect();
    ids.dedup(); // a packed image loads its image once per band
    if ids == ["USGS/SRTMGL1_003"] {
        for i in 0..w * h {
            // SRTM ends at 60° N
            let there = ty + s * (i / w) as f64 <= 60.0;
            data.extend((if there { elevation(gx + i % w, gy + i / w) } else { 2147483647 } as i32).to_le_bytes());
        }
        return ("200 OK", npy(&[("elevation".into(), "<i4")], h, w, &data));
    }
    assert!(ids.len() * w * h * 2 <= 48 << 20, "a request over 48 MiB");
    // each image packed into one u16 as the client asks (source.rs, `packed`): the snow cover or
    // 256 where masked, plus 512 where the class is invalid
    let mut remaps = Vec::new();
    find_all(e, "Image.remap", &mut remaps);
    assert_eq!(remaps.len(), ids.len());
    let from: Vec<i64> = serde_json::from_value(remaps[0]["arguments"]["from"]["constantValue"].clone()).unwrap();
    assert_eq!(req["fileFormat"], "GEO_TIFF", "MODIS travels compressed");
    let mut values = Vec::new();
    for i in 0..w * h {
        for id in &ids {
            let d: i64 = id.rsplit('/').next().unwrap().parse().unwrap();
            let (v, c) = pixel(id.contains("MYD"), d, gx + i % w, gy + i / w);
            values.push((if v == 2147483647 { 256 } else { v } + if from.contains(&c) { 512 } else { 0 }) as u16);
        }
    }
    ("200 OK", geotiff(w, h, ids.len(), &values))
}

/// A TIFF as Earth Engine writes one (big-endian, 256 x 256 tiles, deflate, the bands of a pixel
/// together), the tiles padded with zeros past the image's edges.
fn geotiff(w: usize, h: usize, bands: usize, values: &[u16]) -> Vec<u8> {
    use std::io::Write;
    const T: usize = 256;
    let across = w.div_ceil(T);
    let mut tiles = Vec::new();
    for k in 0..across * h.div_ceil(T) {
        let (y0, x0) = (k / across * T, k % across * T);
        let mut raw = vec![0u8; T * T * bands * 2];
        for r in 0..T.min(h - y0) {
            for c in 0..T.min(w - x0) {
                for b in 0..bands {
                    let v = values[((y0 + r) * w + x0 + c) * bands + b];
                    raw[2 * ((r * T + c) * bands + b)..][..2].copy_from_slice(&v.to_be_bytes());
                }
            }
        }
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&raw).unwrap();
        tiles.push(z.finish().unwrap());
    }
    // tag, type (3 SHORT, 4 LONG), values; the tile offsets are set once the layout is known
    let mut entries: Vec<(u16, u16, Vec<u32>)> = vec![
        (256, 3, vec![w as u32]),
        (257, 3, vec![h as u32]),
        (258, 3, vec![16; bands]),
        (259, 3, vec![32946]),
        (262, 3, vec![1]),
        (277, 3, vec![bands as u32]),
        (322, 3, vec![T as u32]),
        (323, 3, vec![T as u32]),
        (324, 4, vec![0; tiles.len()]),
        (325, 4, tiles.iter().map(|t| t.len() as u32).collect()),
        (339, 3, vec![1; bands]),
    ];
    let size = |kind: u16| if kind == 3 { 2 } else { 4 };
    let ifd_end = 8 + 2 + 12 * entries.len() + 4;
    let outside: usize = entries.iter().map(|(_, k, v)| if v.len() * size(*k) > 4 { v.len() * size(*k) } else { 0 }).sum();
    let mut at = ifd_end + outside;
    entries[8].2 = tiles.iter().map(|t| { at += t.len(); (at - t.len()) as u32 }).collect();
    let mut out = b"MM\0*".to_vec();
    out.extend(8u32.to_be_bytes());
    out.extend((entries.len() as u16).to_be_bytes());
    let mut extra = Vec::new();
    for (tag, kind, v) in &entries {
        let bytes: Vec<u8> = v.iter().flat_map(|&x| if *kind == 3 { (x as u16).to_be_bytes().to_vec() } else { x.to_be_bytes().to_vec() }).collect();
        out.extend(tag.to_be_bytes());
        out.extend(kind.to_be_bytes());
        out.extend((v.len() as u32).to_be_bytes());
        if bytes.len() <= 4 {
            out.extend(&bytes);
            out.extend(vec![0; 4 - bytes.len()]);
        } else {
            out.extend(((ifd_end + extra.len()) as u32).to_be_bytes());
            extra.extend(bytes);
        }
    }
    out.extend(0u32.to_be_bytes());
    out.extend(extra);
    tiles.iter().for_each(|t| out.extend(t));
    out
}

/// A one-feature shapefile in WGS 84: a pentagon, clockwise, with a square hole.
fn shapefile(dir: &Path, k: f64) -> PathBuf {
    shapefile_at(dir, k, [-7.55, 31.0])
}

/// The same `k` times as large, around the place `at`.
fn shapefile_at(dir: &Path, k: f64, at: [f64; 2]) -> PathBuf {
    let grow = |[x, y]: [f64; 2]| [at[0] + (x + 7.55) * k, at[1] + (y - 31.0) * k];
    let rings: Vec<Vec<[f64; 2]>> = vec![
        vec![[-7.9, 31.0], [-7.6, 31.25], [-7.2, 31.1], [-7.3, 30.85], [-7.8, 30.8], [-7.9, 31.0]],
        vec![[-7.6, 31.0], [-7.5, 31.0], [-7.5, 30.95], [-7.6, 30.95], [-7.6, 31.0]],
    ];
    let rings: Vec<Vec<[f64; 2]>> = rings.into_iter().map(|r| r.into_iter().map(grow).collect()).collect();
    let n: usize = rings.iter().map(Vec::len).sum();
    let mut content = Vec::new();
    content.extend(5i32.to_le_bytes());
    content.extend([0u8; 32]);
    content.extend((rings.len() as i32).to_le_bytes());
    content.extend((n as i32).to_le_bytes());
    let mut start = 0;
    for r in &rings {
        content.extend((start as i32).to_le_bytes());
        start += r.len();
    }
    for p in rings.iter().flatten() {
        content.extend(p[0].to_le_bytes());
        content.extend(p[1].to_le_bytes());
    }
    let mut file = vec![0u8; 100];
    file[..4].copy_from_slice(&9994i32.to_be_bytes());
    file.extend(1i32.to_be_bytes());
    file.extend(((content.len() / 2) as i32).to_be_bytes());
    file.extend(content);
    let path = dir.join("basin.shp");
    std::fs::write(&path, file).unwrap();
    std::fs::write(dir.join("basin.prj"), r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]"#).unwrap();
    path
}

#[test]
fn earth_source_against_a_stand_in_server() {
    // the end is after the latest image: clamped to its date, which is then left out. Aqua's newest
    // day says nothing while Terra goes on
    check([-7.9, 30.8, -7.2, 31.25], 1.0, ["2020-01-01", "2020-04-30"], [day(2020, 3, 20), day(2020, 3, 26)], [day(2020, 1, 1), day(2020, 3, 19)], "small");
}

/// After Terra's last day the series goes on with the days of Aqua's images (here every other
/// day: 3, 5 ... 21 December), up to the day before its newest.
#[test]
fn earth_source_after_terras_last_day() {
    let newest = [day(2026, 12, 1), day(2026, 12, 22)];
    check([-7.9, 30.8, -7.2, 31.25], 1.0, ["2026-10-20", "2027-02-01"], newest, [day(2026, 10, 20), day(2026, 12, 21)], "across");
    check([-7.9, 30.8, -7.2, 31.25], 1.0, ["2026-12-05", "2026-12-20"], newest, [day(2026, 12, 5), day(2026, 12, 19)], "after");
}

/// A grid of 2 x 2 tiles and several requests per window.
#[test]
fn earth_source_on_several_tiles() {
    check([-11.0, 28.5, -5.0, 31.5], 8.0, ["2020-01-01", "2020-01-20"], [day(2020, 3, 20); 2], [day(2020, 1, 1), day(2020, 1, 19)], "tiles");
}

/// A run from `start` to `end` on a server with the newest images `latest` (Terra, Aqua): its first
/// and last day are `ends`.
fn check(bounds: [f64; 4], k: f64, [start, end]: [&str; 2], latest: [i64; 2], ends: [i64; 2], label: &str) {
    let dir = std::env::temp_dir().join(format!("snowee-{}-{label}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let shp = shapefile(&dir, k);
    let (url, seen) = serve(latest, bounds);

    let ask = Ask { shapefile: &shp, start, end };
    let earth = Earth::open(&ask, Client::at(&url, PROJECT, Box::new(Fixed)).unwrap()).unwrap();
    let newest = if latest[0] < day(2026, 12, 1) { latest[0] } else { latest[1] };
    assert_eq!(latest_day(&Client::at(&url, PROJECT, Box::new(Fixed)).unwrap()).unwrap(), newest, "the latest day alone");
    let scale = SCALE * 0.00001;
    let (nx, ny) = (((bounds[2] - bounds[0]) / scale).round_ties_even() as usize, ((bounds[3] - bounds[1]) / scale).round_ties_even() as usize);
    assert_eq!((earth.lon().len(), earth.lat().len()), (nx, ny));
    assert_eq!(earth.days(), (ends[0], ends[1]), "the first and the last day");
    assert!(earth.has_aqua());
    // coordinates: lon west to east, lat north to south, as the server computed them
    assert_eq!(earth.lon()[0], bounds[0] + scale * 0.5);
    assert_eq!(*earth.lat().last().unwrap(), bounds[1] + scale * 0.5);
    let lat_up: Vec<f64> = earth.lat().iter().rev().copied().collect();
    let region = snowmappy_ee::shp::Region::read(&shp).unwrap();
    let kept = roi::mask(&lat_up, earth.lon(), region.first());
    let at = |row_north: usize, x: usize| (row_north, x, ny - 1 - row_north);
    // the DEM: NaN where the server had none and outside the region
    let dem = earth.dem().unwrap();
    for (rn, x) in [(0, 0), (ny / 2, nx / 2), (ny / 3, nx / 4), (ny - 1, nx - 1)] {
        let (_, _, y) = at(rn, x);
        let e = elevation(x, y);
        let want = if e == 2147483647 || !kept[y * nx + x] { f64::NAN } else { e as f64 };
        assert!(dem[rn * nx + x].to_bits() == want.to_bits(), "DEM at row {rn} column {x}");
    }
    let outside: Vec<bool> = dem.iter().map(|z| z.is_nan()).collect();

    // the frames, window after window, as the pipeline asks for them
    let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
    let days: Vec<i64> = earth.terra_times().iter().map(|s| s.div_euclid(86_400)).collect();
    let steps = earth.window();
    let mut checked = 0;
    for i in (0..days.len()).step_by(steps) {
        let (first, end) = (days[i], if i + steps < days.len() { days[i + steps] } else { days[days.len() - 1] + 1 });
        let mut frames: Vec<Vec<f64>> = (first..end).map(|d| vec![if days.contains(&d) { 7.0 } else { f64::NAN }; nx * ny]).collect();
        earth.fill(first, &mut frames, &outside, &pool).unwrap();
        for (d, frame) in (first..end).zip(&frames) {
            for p in (0..nx * ny).step_by(37) {
                let (rn, x) = (p / nx, p % nx);
                let y = ny - 1 - rn;
                let f = |v: i64| if v == 2147483647 { f64::NAN } else { v as f64 };
                let one = |aqua: bool| -> f64 {
                    if !has(aqua, d) {
                        return f64::NAN;
                    }
                    let (v, c) = pixel(aqua, d, x, y);
                    kernels::masked(f(v), f(c), !kept[y * nx + x] || outside[p])
                };
                let want = if has(false, d) { kernels::merge(one(false), one(true)) } else { kernels::merge(f64::NAN, one(true)) };
                assert!(frame[p].to_bits() == want.to_bits(), "day {d} pixel {p}: {} instead of {want}", frame[p]);
                checked += 1;
            }
        }
    }
    assert!(checked > 1000);

    // the requests: the dates as asked, and the token never in a body
    let log = seen.lock().unwrap();
    assert!(log.iter().all(|r| !r.contains("token-abc")));
    let starts = |d: i64| log.iter().any(|r| r.contains(&format!("\"constantValue\":{}", d * DAY_MS)));
    // the end clamp is checked on the days above: the listing asks up to the end given, then drops
    // the images from the latest date on
    assert!(starts(ends[0]), "filterDate(start, end)");
    drop(log); // the server takes this lock for every request

    // errors from the server never show the project id
    let refused = Client::at(&url, PROJECT, Box::new(Fixed)).unwrap();
    let wrong = Client::at(&url, "other-project", Box::new(Fixed)).unwrap();
    assert!(Client::at("https://example.com/v1", PROJECT, Box::new(Fixed)).is_err(), "tokens to another host");
    let err = wrong.value(json!({})).unwrap_err().to_string();
    assert!(err.contains("403") && !err.contains("othe") && !err.contains("123456"), "{err}");
    assert!(err.contains("project <project> before (?project=<project>)"), "{err}");
    assert_eq!(refused.redact(&format!("projects/{PROJECT}/x")), "projects/<project>/x");
    assert_eq!(refused.redact("2020-01-01: 3 images, 1 project"), "2020-01-01: 3 images, 1 project");
    for (said, shown) in [
        ("for consumer 'project_number:123456789012'.", "for consumer 'project_number:<project>'."),
        ("project:123456789 and Project #123456789", "project:<project> and Project #<project>"),
        ("in project \"123456789012\"", "in project \"<project>\""),
        ("tile 1234567 of the project area", "tile 1234567 of the project area"),
    ] {
        assert_eq!(refused.redact(said), shown);
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Files that hold no region, whatever is in them: refused in words, and the program goes on.
#[test]
fn files_without_a_region() {
    let dir = std::env::temp_dir().join(format!("snowee-{}-files", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let said = |shp: &Path| snowmappy_ee::shp::Region::read(shp).err().map(|e| e.to_string()).unwrap_or_default();
    for (longitude, words) in [(179.9, "past the 180° line"), (190.0, "past the 180° line"), (400.0, "not on the globe")] {
        let refused = said(&shapefile_at(&dir, 1.0, [longitude, 31.0]));
        assert!(refused.contains(words), "around {longitude}: {refused:?}");
    }
    // the numbers of rings and of points of the first shape: after the 100 bytes of the file's
    // header, the 8 of the record's, its type and its bounds
    for (at, count, words) in [(144, 0, "is empty"), (144, -1, "is damaged"), (144, i32::MAX, "cut short"), (148, 0, "is empty"), (148, -1, "is damaged"), (148, i32::MAX, "cut short")] {
        let shp = shapefile(&dir, 1.0);
        let mut bytes = std::fs::read(&shp).unwrap();
        bytes[at..at + 4].copy_from_slice(&i32::to_le_bytes(count));
        std::fs::write(&shp, bytes).unwrap();
        let refused = said(&shp);
        assert!(refused.contains(words), "{count} at byte {at}: {refused:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two regions no run can be made for: one where SRTM has no elevation, and one between the
/// centres of the pixels.
#[test]
fn regions_without_a_pixel_to_fill() {
    for (label, at, k, said) in [("north", [10.0, 65.0], 1.0, "no elevation for this region"), ("tiny", [-7.55, 31.0], 0.002, "the centre of no MODIS pixel")] {
        let dir = std::env::temp_dir().join(format!("snowee-{}-{label}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shp = shapefile_at(&dir, k, at);
        let bounds = [at[0] - 0.35 * k, at[1] - 0.2 * k, at[0] + 0.35 * k, at[1] + 0.25 * k];
        let (url, _) = serve([day(2020, 3, 20); 2], bounds);
        let ask = Ask { shapefile: &shp, start: "2020-01-01", end: "2020-02-15" };
        let refused = Earth::open(&ask, Client::at(&url, PROJECT, Box::new(Fixed)).unwrap()).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(refused.contains(said), "{label}: {refused:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Download and compute together: the core runs on the Earth Engine source to the end, and
/// every output day is written (all days but the 3 first and 2 last).
#[test]
fn a_whole_run_from_the_stand_in_server() {
    use snowmappy_core::kernels::{Method, Spatial};
    use snowmappy_core::pipeline::{Options, Progress, run};
    let dir = std::env::temp_dir().join(format!("snowee-{}-run", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let shp = shapefile(&dir, 1.0);
    let bounds = [-8.0, 31.0, -7.5, 31.4];
    let (url, _) = serve([day(2020, 3, 20); 2], bounds);
    let ask = Ask { shapefile: &shp, start: "2020-01-01", end: "2020-02-15" };
    let earth = Earth::open(&ask, Client::at(&url, PROJECT, Box::new(Fixed)).unwrap()).unwrap();
    let last = Mutex::new(None);
    let progress = |p: Progress| {
        *last.lock().unwrap() = Some(p);
        true
    };
    let layout = snowmappy_core::store::Layout { chunk: [32, 64, 64], zstd_level: 3, time_last: false, grow: false };
    let opt = Options {
        method: Method::Nearest, spatial: Spatial::ElevationMean, threads: 2, layout, crs: "EPSG:4326", projection: None,
        roi_name: "test", id: None, var_name: snowmappy_core::store::VAR, counters_csv: true, resume: false,
        checkpoint: std::time::Duration::ZERO, progress: Some(&progress),
    };
    run::<half::f16>(&earth, &dir.join("out"), "run", &opt).unwrap();
    let p = last.into_inner().unwrap().unwrap();
    assert_eq!((p.days_in, p.days_out, p.written), (45, 40, 40));
    // neither the project id nor the token is in any file of the result
    fn files(d: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            if e.path().is_dir() { files(&e.path(), out) } else { out.push(e.path()) }
        }
    }
    let mut written = Vec::new();
    files(&dir.join("out"), &mut written);
    assert!(written.len() > 3);
    for f in written {
        let bytes = std::fs::read(&f).unwrap();
        for secret in [PROJECT, "token-abc"] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()), "{secret} in {}", f.display());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run stopped part way and resumed: the source starts again at the download window that holds
/// the first day not yet on disk (here the second of two), and the result is the run straight
/// through, bit for bit.
#[test]
fn a_run_stopped_and_resumed() {
    use snowmappy_core::kernels::{Method, Spatial};
    use snowmappy_core::pipeline::{Options, Progress, run};
    let dir = std::env::temp_dir().join(format!("snowee-{}-resume", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let shp = shapefile(&dir, 1.0);
    let (url, _) = serve([day(2020, 3, 20); 2], [-8.0, 31.0, -7.5, 31.4]);
    let ask = Ask { shapefile: &shp, start: "2020-01-01", end: "2020-03-19" };
    let go = |name: &str, resume: bool, stop_at: usize| -> bool {
        let earth = Earth::open(&ask, Client::at(&url, PROJECT, Box::new(Fixed)).unwrap()).unwrap();
        assert_eq!(earth.window(), 48, "78 days in two windows");
        let progress = |p: Progress| p.written < stop_at;
        let layout = snowmappy_core::store::Layout { chunk: [32, 64, 64], zstd_level: 3, time_last: false, grow: false };
        let opt = Options {
            method: Method::Nearest, spatial: Spatial::ElevationMean, threads: 2, layout, crs: "EPSG:4326", projection: None,
            roi_name: "test", id: None, var_name: snowmappy_core::store::VAR, counters_csv: true, resume,
            checkpoint: std::time::Duration::ZERO, progress: Some(&progress),
        };
        run::<half::f16>(&earth, &dir.join("out"), name, &opt).is_ok()
    };
    assert!(go("straight", false, usize::MAX));
    assert!(!go("resumed", false, 64), "stops once 64 of the 73 days are on disk");
    assert!(go("resumed", true, usize::MAX));
    // every chunk and the counters, byte for byte (the metadata holds the time of the run)
    fn chunks(d: &Path, root: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            let path = e.path();
            if path.is_dir() {
                chunks(&path, root, out);
            } else if path.file_name().unwrap() != "zarr.json" {
                out.push((path.strip_prefix(root).unwrap().to_owned(), std::fs::read(&path).unwrap()));
            }
        }
    }
    let read = |name: &str| {
        let root = dir.join("out").join(format!("{name}.zarr"));
        let mut out = Vec::new();
        chunks(&root, &root, &mut out);
        out.sort();
        out.push((PathBuf::from("counters"), std::fs::read(dir.join("out").join(format!("{name}_pixel_counters.csv"))).unwrap()));
        out
    };
    let (a, b) = (read("straight"), read("resumed"));
    assert!(a.len() > 5);
    assert_eq!(a.iter().map(|f| &f.0).collect::<Vec<_>>(), b.iter().map(|f| &f.0).collect::<Vec<_>>());
    for (x, y) in a.iter().zip(&b) {
        assert!(x.1 == y.1, "{} differs after the resume", x.0.display());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

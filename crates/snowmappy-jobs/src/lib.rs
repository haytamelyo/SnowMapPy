//! Jobs on disk: one folder per job under a jobs folder that the MCP server, the command
//! line and other programs share. A job runs in its own worker process, so it
//! outlives whoever started it; everything known about a job is read from its folder:
//!
//!   job.json       the validated request, written once (no token, no project id)
//!   lock           held by the worker while it lives
//!   status.json    state and progress, replaced by the worker about once a second
//!   cancel         empty marker: the worker stops at the next block and keeps what is written
//!   log.txt        what happened, one line per event
//!   region/        the region's files, copied at the start (Earth Engine runs)
//!
//! A run kept up to date (`follow`) grows as the source gets days; it also has:
//!   paused         empty marker: its updates are off
//!   updates.jsonl  one line per update that added days: {"at", "first", "last", "days"}
//!   seen           how many of those lines the person has seen (set by the program showing them)
//!   checked        the last look for new days: {"at", "latest", "error"?: {"kind", "message", "at"}}
//!   fsc.json       stores of fractional snow cover that grow with it: [{"out", "snow"}] (`fsc`)
//!   saving         held while such a store is saved, and by the worker while it computes
//!
//! States: queued, computing, done, failed, cancelled, and interrupted (the worker is gone and
//! the job is not finished). Cancelled, failed and interrupted jobs can be resumed; a done run
//! kept up to date is resumed by `check` when its source has new days.

pub mod results;

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use snowmappy_core::kernels::{Method, Spatial};
use snowmappy_core::pipeline::{Options, Progress, Source, run as compute};
use snowmappy_core::store::{self, Cached, Layout, VAR};
pub use snowmappy_core::Res;
use snowmappy_core::{meta, time};

const FINISHED: [&str; 3] = ["done", "failed", "cancelled"];
/// A job that was just started shows as queued for this long before a free lock means "interrupted".
const START_GRACE: i64 = 15;

/// The jobs folder: `SNOWMAPPY_JOBS` if set, else `%LOCALAPPDATA%\SnowMapPy\jobs` on Windows
/// and `~/.local/share/SnowMapPy/jobs` elsewhere.
pub fn default_folder() -> Res<PathBuf> {
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    var("SNOWMAPPY_JOBS")
        .or_else(|| var("LOCALAPPDATA").map(|d| d.join("SnowMapPy").join("jobs")))
        .or_else(|| var("HOME").map(|d| d.join(".local/share/SnowMapPy/jobs")))
        .ok_or_else(|| "no place for the jobs folder: set SNOWMAPPY_JOBS".into())
}

fn text<'a>(request: &'a Value, key: &str, default: &'a str) -> Res<&'a str> {
    match &request[key] {
        Value::Null => Ok(default),
        Value::String(s) => Ok(s),
        other => Err(format!("{key} must be text, got {other}").into()),
    }
}

/// Days since 1970-01-01 of a date like 2020-01-31, a day its month has; `what` names it in the error.
fn date(d: &str, what: &str) -> Res<i64> {
    let p: Vec<i64> = d.split('-').filter_map(|s| s.parse().ok()).collect();
    match p[..] {
        [y, m, dd] if d.len() == 10 => Some(time::days_from_civil(y, m, dd)),
        _ => None,
    }
    .filter(|&day| iso(day) == d)
    .ok_or_else(|| format!("{what} must be a date like 2020-01-31, got {d:?}").into())
}

fn iso(day: i64) -> String {
    time::iso_date(day * time::DAY)
}

/// A status, or anything read from the jobs folder, with its times (`at`, `heartbeat`: seconds
/// since 1970) as UTC ISO times, for a person or an assistant.
pub fn utc(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => map.iter_mut().for_each(|(key, v)| {
            *v = match v.as_i64() {
                Some(secs) if key == "at" || key == "heartbeat" => json!(time::iso_datetime(secs)),
                _ => utc(v.take()),
            }
        }),
        Value::Array(items) => items.iter_mut().for_each(|v| *v = utc(v.take())),
        _ => {}
    }
    value
}

fn today() -> i64 {
    time::now().div_euclid(time::DAY)
}

/// The end given to the source of a run kept up to date, left out as `filterDate` leaves out
/// its end: 3 days after `until` (the last output day wanted) and at most tomorrow (UTC). Earth
/// Engine then clamps it to its newest image.
fn follow_end(until: Option<i64>) -> i64 {
    until.map_or(today() + 1, |u| (u + 3).min(today() + 1))
}

/// A small JSON file, or null when it is missing or unreadable.
fn read_json(path: &Path) -> Value {
    fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// What a folder of saved inputs holds: its days, its grid and its sensors.
pub fn inspect(input: &Path) -> Res<Value> {
    if let Some(missing) = ["MOD.zarr", "MOD_class.zarr", "DEM.zarr"].iter().find(|n| !input.join(n).is_dir()) {
        return Err(format!("{missing} not found in {}", input.display()).into());
    }
    // a run labels its grid EPSG:4326: inputs saved in another system (metres under the names
    // lat and lon, with the `spatial_ref` rioxarray writes) would be labelled wrongly
    let dem = std::sync::Arc::new(zarrs::filesystem::FilesystemStore::new(input.join("DEM.zarr"))?);
    if let Ok(saved) = zarrs::array::Array::open(dem, "/spatial_ref")
        && let Some(wkt) = saved.attributes().get("crs_wkt").and_then(Value::as_str)
        && !wkt.starts_with("GEOGCS[\"WGS 84\"")
        && !wkt.starts_with("GEOGCRS[\"WGS 84\"")
    {
        return Err(format!("{} was saved in a coordinate system other than EPSG:4326: runs read inputs saved with the default --crs", input.display()).into());
    }
    let source = Cached::in_dir(input, None)?;
    let times = source.terra_times();
    let (first, last) = (*times.first().ok_or("no Terra image")?, times[times.len() - 1]);
    Ok(json!({
        "first_day": time::iso_date(first), "last_day": time::iso_date(last), "days": (last - first) / time::DAY + 1,
        "rows": source.lat().len(), "cols": source.lon().len(), "aqua": source.has_aqua(),
    }))
}

/// Check a request and fill in its defaults: what `job.json` holds (with `input`, what
/// `inspect` found, and the first and last day the result can have). Runs nothing.
/// Inputs: `shapefile` (a region in any coordinate system, with its .prj), `start` and `end`
/// (YYYY-MM-DD), downloaded from Earth Engine under the signed-in account; or `from_cached` (a
/// folder of raw stores saved in EPSG:4326).
/// Other keys: `out_dir`, `name` (default "out"), `method`
/// (nearest, linear, cubic), `spatial` (elevation_mean, neighbor_based, none), `dtype`
/// (float16, float32, float64, uint8), `threads` (compute threads; 0, the default: all cores),
/// `crs` (EPSG:4326 only), `overwrite`, `follow` (keep the result up to date: no `end`;
/// from Earth Engine, a `start` at least 10 days back) and with it `until` (the last output day
/// to add).
pub fn validate(request: &Value) -> Res<Value> {
    let known = ["shapefile", "start", "end", "from_cached", "out_dir", "name", "method", "spatial", "dtype", "threads", "crs", "overwrite", "follow", "until"];
    if let Some(key) = request.as_object().ok_or("the request must be a JSON object")?.keys().find(|k| !known.contains(&k.as_str())) {
        return Err(format!("unknown key {key:?}; known keys: {}", known.join(", ")).into());
    }
    let follow = match &request["follow"] {
        Value::Null => false,
        v => v.as_bool().ok_or(format!("follow must be true or false, got {v}"))?,
    };
    let until = match text(request, "until", "")? {
        "" => None,
        _ if !follow => return Err("until is the last day of a run kept up to date: it goes with follow".into()),
        u => Some(date(u, "until")?),
    };
    if follow && !text(request, "end", "")?.is_empty() {
        return Err("a run kept up to date has no end: leave end out (until stops it at a day)".into());
    }
    let (input, shapefile) = (text(request, "from_cached", "")?, text(request, "shapefile", "")?);
    let mut found = match (input.is_empty(), shapefile.is_empty()) {
        (true, false) => {
            let region = snowmappy_ee::shp::Region::read(Path::new(shapefile))?;
            if region.features.iter().flatten().flatten().flatten().all(|[_, lat]| !(-56.0..=60.0).contains(lat)) {
                return Err(snowmappy_ee::source::NO_ELEVATION.into());
            }
            let (start, end) = (text(request, "start", "")?, text(request, "end", "")?);
            let a = date(start, "start")?;
            let b = if follow {
                // the first run then always has the 6 days a window needs
                if a > today() - 10 {
                    return Err(format!("A run kept up to date starts at least 10 days back: choose a start date on or before {}", iso(today() - 10)).into());
                }
                // Earth Engine is at times further behind (15 days on 2026-12-16): asked when it
                // can be, so the run waits for no image; offline or signed out, the run says so
                if let Ok(latest) = earth_latest()
                    && a > latest - 6
                {
                    return Err(format!("Earth Engine's newest MODIS day is {}, and a run needs 6 days from its start: choose a start date on or before {}", iso(latest), iso(latest - 6)).into());
                }
                follow_end(until) // the first run's, as far as can be known without asking Earth Engine
            } else {
                let b = date(end, "end")?;
                if b < a {
                    return Err(format!("the end ({end}) is before the start ({start})").into());
                }
                if b - a < 6 {
                    return Err(format!("from {start} to {end} is too short: the 6-day window needs at least 6 days between the first and the last").into());
                }
                b
            };
            // only days that can have an image count, from the first one's to yesterday's
            let first = snowmappy_ee::source::first_day();
            let (a, b) = (a.max(first), if follow { b } else { b.min(today()) });
            if !follow && b - a < 6 {
                return Err(format!("there are not 6 days of MODIS images from {start} to {end}: the first is from {}, the newest a few days old", iso(first)).into());
            }
            // the end date is left out, as in the reference (Earth Engine's filterDate)
            json!({"source": "earth_engine", "region": region.name, "features": region.features.len(), "first_day": iso(a), "last_day": iso(b - 1), "days": b - a})
        }
        (false, true) => {
            if !text(request, "start", "")?.is_empty() || !text(request, "end", "")?.is_empty() {
                return Err("start and end go with a region (shapefile): saved inputs are used from their first day to their last".into());
            }
            let found = inspect(Path::new(input))?;
            if found["days"].as_i64().unwrap_or(0) < 6 {
                return Err(format!("{input} holds {} days: at least 6 are needed (3 before and 2 after each output day)", found["days"]).into());
            }
            found
        }
        _ => return Err("give the region and the dates (shapefile, start, end), or a folder of saved inputs (from_cached), not both".into()),
    };
    // the window needs 3 days before and 2 after each day of the result
    let day = |key: &str| date(found[key].as_str().unwrap_or_default(), key);
    let (first, last) = (day("first_day")? + 3, (day("last_day")? - 2).min(until.unwrap_or(i64::MAX)));
    (found["result_first_day"], found["result_last_day"], found["result_days"]) = (json!(iso(first)), json!(iso(last)), json!(last - first + 1));
    if let Some(u) = until {
        if u < first {
            return Err(format!("until ({}) is before the first day of the result ({}), 3 days after the first input day", iso(u), iso(first)).into());
        }
    }
    let (out_dir, name) = (text(request, "out_dir", "")?, text(request, "name", "out")?);
    if out_dir.is_empty() {
        return Err("out_dir is required: the folder that will hold <name>.zarr".into());
    }
    if in_a_result(Path::new(out_dir)) {
        return Err(format!("{out_dir} is a saved result, or lies inside one: choose another folder").into());
    }
    let plain = matches!(Path::new(name).components().collect::<Vec<_>>()[..], [std::path::Component::Normal(_)]);
    if !plain || name.contains(['/', '\\', '<', '>', ':', '"', '|', '?', '*']) || name.contains(char::is_control) || name.chars().count() > 150 {
        return Err(format!("the name {name:?} cannot be used for a folder: leave out \\ / : * ? \" < > | and keep it under 150 characters").into());
    }
    let method = text(request, "method", "nearest")?;
    if !["nearest", "linear", "cubic"].contains(&method) {
        return Err(format!("method must be nearest, linear or cubic, got {method:?}").into());
    }
    let spatial = match text(request, "spatial", "elevation_mean")? {
        "old" | "elevation_mean" => "elevation_mean",
        "new" | "neighbor_based" => "neighbor_based",
        "none" => "none",
        s => return Err(format!("spatial must be elevation_mean, neighbor_based or none, got {s:?}").into()),
    };
    let dtype = text(request, "dtype", "float16")?;
    if !["float16", "float32", "float64", "uint8"].contains(&dtype) {
        return Err(format!("dtype must be float16, float32, float64 or uint8, got {dtype:?}").into());
    }
    if dtype == "uint8" && method != "nearest" {
        return Err("dtype uint8 is for the nearest method only: the other methods give fractions".into());
    }
    let threads = match &request["threads"] {
        Value::Null => 0,
        n => n.as_u64().ok_or(format!("threads must be a whole number, 0 for all cores, got {n}"))?,
    };
    let crs = text(request, "crs", "EPSG:4326")?;
    if crs != "EPSG:4326" {
        return Err(format!("crs {crs}: jobs run in EPSG:4326 (the Python package handles other coordinate systems)").into());
    }
    let overwrite = request["overwrite"].as_bool().unwrap_or(false);
    let output = Path::new(out_dir).join(format!("{name}.zarr"));
    if output.exists() && !["zarr.json", ".zgroup"].iter().any(|root| output.join(root).is_file()) {
        return Err(format!("something else is named {name}.zarr in {out_dir}, and it is not a result: choose another name").into());
    }
    if output.exists() && !overwrite {
        return Err(format!("{} exists: choose another name, or set overwrite to replace it (what is there now is then lost)", output.display()).into());
    }
    let same_folder = || fs::canonicalize(out_dir).is_ok_and(|dir| fs::canonicalize(input).is_ok_and(|i| i == dir));
    if !input.is_empty() && ["MOD", "MOD_class", "MYD", "MYD_class", "DEM"].iter().any(|n| n.eq_ignore_ascii_case(name)) && same_folder() {
        return Err(format!("{} is one of the saved inputs of this run: choose another name or folder", output.display()).into());
    }
    // full paths: an update may start from another folder
    let mut checked = json!({
        "input": found, "out_dir": std::path::absolute(out_dir)?, "name": name, "method": method, "spatial": spatial,
        "dtype": dtype, "threads": threads, "crs": crs, "overwrite": overwrite,
    });
    for (key, path) in [("from_cached", input), ("shapefile", shapefile)] {
        if !path.is_empty() {
            checked[key] = json!(std::path::absolute(path)?);
        }
    }
    for key in ["start", "end", "until"] {
        if !text(request, key, "")?.is_empty() {
            checked[key] = request[key].clone();
        }
    }
    if follow {
        checked["follow"] = json!(true);
    }
    Ok(checked)
}

/// Whether a folder is a saved result or lies inside one, links followed. Nothing is saved there: it
/// would go with that result, without a word, once another takes its place.
fn in_a_result(folder: &Path) -> bool {
    let real = std::path::absolute(folder).ok().and_then(|p| p.ancestors().find_map(|p| fs::canonicalize(p).ok()));
    real.is_some_and(|p| p.ancestors().any(|p| ["zarr.json", ".zgroup"].iter().any(|root| p.join(root).is_file())))
}

/// The result of a run: `<out_dir>/<name>.zarr` of its request.
fn output_of(request: &Value) -> PathBuf {
    Path::new(request["out_dir"].as_str().unwrap_or_default()).join(format!("{}.zarr", request["name"].as_str().unwrap_or_default()))
}

/// Refuses a run (`id`; empty when it is not made yet) whose result `<out_dir>/<name>.zarr`, however
/// the folder is written (letter case, separators, links), is another run's that still needs it: that
/// one waits or computes, or is kept up to date (with its updates off, once it has saved days there).
fn free(jobs: &Path, id: &str, out_dir: &str, name: &str) -> Res<()> {
    let output = |dir: &str, name: &str| fs::canonicalize(dir).ok().map(|d| d.join(format!("{name}.zarr")).to_string_lossy().to_lowercase());
    let Some(wanted) = output(out_dir, name) else { return Ok(()) };
    let needs = |job: &Value| {
        let r = &job["request"];
        let kept_up = || r["follow"] == true && (job["follow"]["on"] == true || begun(job, &job["result_id"], &output_of(r)));
        job["id"] != id
            && (["queued", "computing"].contains(&job["state"].as_str().unwrap_or_default()) || kept_up())
            && output(r["out_dir"].as_str().unwrap_or_default(), r["name"].as_str().unwrap_or_default()).as_ref() == Some(&wanted)
    };
    let Some(run) = list(jobs).ok().and_then(|runs| runs.into_iter().find(needs)) else { return Ok(()) };
    let who = format!("{} ({})", run["request"]["name"].as_str().unwrap_or_default(), run["id"].as_str().unwrap_or_default());
    Err(match run["request"]["follow"] == true {
        true => format!("This result is kept up to date by the run {who}: choose another name or folder."),
        false => format!("The run {who} is still making this result: choose another name or folder, or cancel that run first."),
    }
    .into())
}

/// Whether a run has a result of its own: days of it are saved, or were before the update in work.
/// Until then what is at its place, `output`, is another's, which it may have been asked to replace.
/// The status does not tell of the first days when the worker ended right after it had saved them:
/// they are in the result with the identity `own` then.
fn begun(status: &Value, own: &Value, output: &Path) -> bool {
    status["written"].as_u64() > Some(0) || status["last_day"].is_string() || own.is_string() && store::identity(output)[0] == *own && taken(output)
}

/// Whether something is at the place of a result: anything but a store that holds no day yet.
fn taken(output: &Path) -> bool {
    let root = read_json(&output.join("zarr.json"));
    let empty = root.is_object() && (root["attributes"].is_null() || root["attributes"]["snowmappy_days_written"] == 0);
    output.exists() && !empty
}

/// The end for the source of a run that goes on with the result it began, `days_out` days long:
/// the day after the last input day of that series. Earth Engine may have newer images by now, and
/// with them the series would be another one than the one begun.
fn begun_end(output: &Path, days_out: &Value) -> Option<i64> {
    let config: Value = serde_json::from_str(read_json(&output.join("zarr.json"))["attributes"]["snowmappy_config"].as_str()?).ok()?;
    let day = |key: &str| config[key].as_str().and_then(|d| date(d, key).ok());
    let (first, last) = (day("start_date")?, day("end_date")?);
    (days_out.as_i64()? == last - first - 4).then_some(last + 1)
}

/// Whether a result that was complete once (`before`: the status then) holds those days again, with
/// `written` days saved: an update first cuts it back to whole blocks.
fn whole(before: &Value, written: usize) -> bool {
    let day = |key: &str| before[key].as_str().and_then(|d| date(d, key).ok());
    !matches!((day("first_day"), day("last_day")), (Some(first), Some(last)) if written as i64 <= last - first)
}

/// Replace a small file in one step, whole on the disk before it takes the place: a computer that
/// stops leaves the old one or the new one. Another process may be reading it: Windows then
/// refuses the rename for a moment, so it is tried again.
fn replace(path: &Path, content: &str) -> Res<()> {
    // each write has a file of its own: two programs may resume one run at the same moment
    static WRITES: AtomicU32 = AtomicU32::new(0);
    let tmp = path.with_extension(format!("{}-{}.tmp", std::process::id(), WRITES.fetch_add(1, Relaxed)));
    let mut file = File::create(&tmp)?;
    file.write_all(content.as_bytes()).and_then(|()| file.sync_all())?;
    drop(file);
    for _ in 0..100 {
        match fs::rename(&tmp, path) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => std::thread::sleep(Duration::from_millis(20)),
            done => return Ok(done?),
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(format!("cannot replace {}", path.display()).into())
}

fn log(dir: &Path, line: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(dir.join("log.txt")) {
        let _ = writeln!(file, "{} {line}", time::iso_datetime(time::now()));
    }
}

/// A job folder must be a plain name under the jobs folder.
fn folder(jobs: &Path, id: &str) -> Res<PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(format!("{id:?} is not a job id").into());
    }
    Ok(jobs.join(id))
}

/// Start the worker of a job, detached: it goes on when this process ends.
fn spawn(worker: &[OsString], jobs: &Path, id: &str, resume: bool) -> Res<()> {
    let [program, words @ ..] = worker else { return Err("no worker command".into()) };
    let mut cmd = Command::new(program);
    cmd.args(words).arg("job-run").arg(jobs).arg(id).args(resume.then_some("--resume"));
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::{io::AsRawHandle, process::CommandExt};
        unsafe extern "system" {
            fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
        }
        // A child gets every inheritable handle of its parent. If this process writes to a
        // pipe, the worker would hold that pipe open and its reader would wait for the worker.
        for handle in [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()] {
            unsafe { SetHandleInformation(handle, 1, 0) }; // HANDLE_FLAG_INHERIT off
        }
        // no console window, its own process group, and out of the job object of a host that ends
        // its programs with itself (as the MCP SDK for Python does), where that object allows it
        cmd.creation_flags(0x0800_0000 | 0x0000_0200 | 0x0100_0000);
        if cmd.spawn().is_ok() {
            return Ok(());
        }
        cmd.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // its own process group: Ctrl-C in the terminal that started it does not reach it
    }
    cmd.spawn().map_err(|e| format!("cannot start the worker {}: {e}", program.display()))?;
    Ok(())
}

/// Validate a request, write its job folder and start its worker. `worker` is a command that
/// answers `job-run <jobs> <id>` after its own words: the program calling this, or Python
/// with the module to run. Returns the job id.
pub fn start(jobs: &Path, request: &Value, worker: &[OsString]) -> Res<String> {
    // an assistant may ask for several at once: one after the other, each sees the ones before it
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock();
    // whatever `overwrite` says (and worded without " exists", which offers to replace it)
    let (out_dir, name) = (text(request, "out_dir", "")?, text(request, "name", "out")?);
    free(jobs, "", out_dir, name)?;
    // a result that a killed run had moved aside is there again before it is looked at
    let _ = store::restore(&Path::new(out_dir).join(format!("{name}.zarr")));
    let mut request = validate(request)?;
    // Known from here on, whenever its worker ends: the identity its own result will have, and the
    // one of the result it may replace. What is saved there later is another's.
    request["result_id"] = json!(meta::uuid4());
    request["replaces"] = store::identity(&output_of(&request));
    // the output folder, made if missing and written to once: a folder that cannot take the
    // result is said now, not after the download
    let out = Path::new(request["out_dir"].as_str().unwrap_or_default());
    let probe = out.join(format!(".snowmappy-write-test-{}", std::process::id()));
    fs::create_dir_all(out)
        .and_then(|_| fs::write(&probe, b""))
        .and_then(|_| fs::remove_file(&probe))
        .map_err(|e| format!("SnowMapPy cannot save in {}: check that the drive is connected and that you may write there, or choose another folder ({e})", out.display()))?;
    fs::create_dir_all(jobs)?;
    let (id, dir) = loop {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let stamp: String = time::iso_datetime(since.as_secs() as i64).chars().filter(char::is_ascii_digit).collect();
        let id = format!("{}-{}-{:03}", &stamp[..8], &stamp[8..14], since.subsec_millis());
        let dir = folder(jobs, &id)?;
        match fs::create_dir(&dir) {
            Ok(()) => break (id, dir),
            // another program took this millisecond
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(format!("cannot make the job folder {}: {e}", dir.display()).into()),
        }
    };
    fs::write(dir.join("job.json"), serde_json::to_string_pretty(&request)?)?;
    // the region's files, so that a region moved or edited later never stops an update or a resume
    if let Some(shapefile) = request["shapefile"].as_str().map(Path::new) {
        fs::create_dir(dir.join("region"))?;
        for part in ["shp", "shx", "dbf", "prj", "cpg"].map(|ext| shapefile.with_extension(ext)).iter().filter(|p| p.is_file()) {
            fs::copy(part, dir.join("region").join(part.file_name().unwrap_or_default()))?;
        }
    }
    replace(&dir.join("status.json"), &json!({"state": "queued", "heartbeat": time::now()}).to_string())?;
    log(&dir, "queued");
    spawn(worker, jobs, &id, false)?;
    Ok(id)
}

/// The content of `status.json`, with the job id, its request and the identity of its result. A job
/// whose worker is gone before the end reads as "interrupted". So does one whose `status.json` is
/// damaged, with the days its result holds, so that it can go on from them; one without a readable
/// request is no job.
pub fn status(jobs: &Path, id: &str) -> Res<Value> {
    let dir = folder(jobs, id)?;
    let mut request = read_json(&dir.join("job.json"));
    if !request["out_dir"].is_string() || !request["name"].is_string() {
        return Err(format!("no job {id}").into());
    }
    // what `start` noted there is not part of what was asked for
    let mut noted = |key: &str| request.as_object_mut().and_then(|asked| asked.remove(key)).unwrap_or_default();
    let (own, _) = (noted("result_id"), noted("replaces"));
    let read = || -> Res<Value> {
        let text = fs::read(dir.join("status.json")).map_err(|_| format!("no job {id}"))?;
        let status: Value = serde_json::from_slice(&text).unwrap_or_default();
        if status["state"].is_string() {
            return Ok(status);
        }
        let output = output_of(&request);
        // the days of its own result only: the one it was to replace may still be there
        let days = results::Store::open(&output).ok().filter(|_| store::identity(&output)[0] == own).map(|s| s.days());
        Ok(json!({"state": "computing", "output": output, "days_out": days.map(|d| d.0), "written": days.map(|d| d.1)}))
    };
    let mut status = read()?;
    let unfinished = |status: &Value| {
        let state = status["state"].as_str().unwrap_or("");
        let just_started = state == "queued" && time::now() - status["heartbeat"].as_i64().unwrap_or(0) < START_GRACE;
        !FINISHED.contains(&state) && !just_started
    };
    if unfinished(&status) {
        // the worker holds the lock for as long as it lives, and writes its last state before it lets go
        let free = OpenOptions::new().write(true).create(true).truncate(false).open(dir.join("lock")).is_ok_and(|f| f.try_lock().is_ok());
        if free {
            // it may have ended between the two looks: with the lock free, what the file says now is its last word
            status = read()?;
            if unfinished(&status) {
                status["state"] = json!("interrupted");
            }
        }
    }
    status["id"] = json!(id);
    status["request"] = request;
    status["result_id"] = own;
    if status["request"]["follow"] == true {
        status["follow"] = following(&dir, &status);
    }
    Ok(status)
}

/// The lines of a run's `updates.jsonl`, oldest first.
fn update_lines(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join("updates.jsonl")).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Days from the newest day of a run's source (`checked.latest`) to the newest output day it
/// allows: 2 for saved inputs (their last Terra day), 3 for Earth Engine (its newest image, which
/// the end rule leaves out).
fn lag(request: &Value) -> i64 {
    if request["from_cached"].is_string() { 2 } else { 3 }
}

/// Where a run kept up to date stands: `on` unless paused, `finished` once its last day reaches
/// `until` (or, done, once its last check found its source past `until`: a day with no Terra
/// image can end it short), `active` when both allow updates; `until`, the last check, its
/// updates (all, unseen, the newest), and the last problem with its stores of fractional snow cover.
fn following(dir: &Path, status: &Value) -> Value {
    let (until, checked) = (&status["request"]["until"], read_json(&dir.join("checked")));
    let day = |v: &Value| v.as_str().and_then(|d| date(d, "").ok());
    let finished = day(until).is_some_and(|u| {
        day(&status["last_day"]).is_some_and(|last| last >= u)
            || status["state"] == "done" && day(&checked["latest"]).is_some_and(|latest| latest - lag(&status["request"]) >= u)
    });
    let on = !dir.join("paused").exists();
    let lines = update_lines(dir);
    let seen: usize = fs::read_to_string(dir.join("seen")).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
    let mut follow = json!({"active": on && !finished, "on": on, "finished": finished, "updates": lines.len(), "unseen": lines.len().saturating_sub(seen)});
    for (key, value) in [("until", until.clone()), ("checked", checked), ("last", lines.last().cloned().unwrap_or_default()), ("fsc_error", status["fsc_error"].clone())] {
        if !value.is_null() {
            follow[key] = value;
        }
    }
    follow
}

/// What a status keeps of the one before it: the days of the last complete result, the last
/// known counts and the time taken until the worker gives new ones, and the last problem with the
/// stores of fractional snow cover until the next update brings them up to date.
fn carry(status: &mut Value, before: &Value) {
    for key in ["first_day", "last_day", "written", "days_out", "elapsed_s", "fsc_error"] {
        if status[key].is_null() && !before[key].is_null() {
            status[key] = before[key].clone();
        }
    }
}

/// Ask a job to stop. Its worker finishes the block in work; what is written stays readable.
/// A run kept up to date has its updates switched off too (`paused`): no check starts it. An
/// update that has cut its result back stops once the days it held are there again.
pub fn cancel(jobs: &Path, id: &str) -> Res<Value> {
    let current = status(jobs, id)?;
    let dir = folder(jobs, id)?;
    if current["request"]["follow"] == true {
        File::create(dir.join("paused"))?;
    }
    if !FINISHED.contains(&current["state"].as_str().unwrap_or("")) {
        File::create(dir.join("cancel"))?;
    }
    status(jobs, id)
}

/// Switch the updates of a run kept up to date (`current`: its status) back on: a cancelled,
/// failed or interrupted run is resumed, a done one is checked for new days at once, and a queued
/// or computing one goes on (a stop asked a moment ago is taken back). A done run that `may_start`
/// refuses is switched back on without that check.
fn unpause(jobs: &Path, id: &str, worker: &[OsString], current: &Value, may_start: &dyn Fn(&Value) -> Res<()>) -> Res<Value> {
    let state = current["state"].as_str().unwrap_or("");
    let restart = ["cancelled", "failed", "interrupted"].contains(&state);
    let look = state == "done" && may_start(current).is_ok();
    let dir = folder(jobs, id)?;
    let _ = fs::remove_file(dir.join("paused"));
    let _ = fs::remove_file(dir.join("cancel"));
    if restart {
        requeue(jobs, id, worker, current)?;
    } else if look {
        check(jobs, worker, Some(id))?;
    }
    status(jobs, id)
}

/// Go on with a cancelled, failed or interrupted job from what its output already holds. A run
/// kept up to date is unpaused (`unpause`).
pub fn resume(jobs: &Path, id: &str, worker: &[OsString]) -> Res<Value> {
    resume_if(jobs, id, worker, &|_| Ok(()))
}

/// `resume`, where `may_start` is asked, with the status acted on, before the run's worker is
/// started again or Earth Engine asked for new days; what it refuses is not done. For a program
/// that cannot download, as the Python package's MCP server: its error is the answer.
pub fn resume_if(jobs: &Path, id: &str, worker: &[OsString], may_start: &dyn Fn(&Value) -> Res<()>) -> Res<Value> {
    let current = status(jobs, id)?;
    let (state, follow) = (current["state"].as_str().unwrap_or(""), current["request"]["follow"] == true);
    if ["cancelled", "failed", "interrupted"].contains(&state) {
        // a run asked for since then waits to replace this result: it would replace the whole one as well
        let place = |key: &str| current["request"][key].as_str().unwrap_or_default();
        free(jobs, id, place("out_dir"), place("name"))?;
        may_start(&current)?;
    } else if !follow {
        return Err(format!("job {id} is {state}: only a cancelled, failed or interrupted job can be resumed").into());
    }
    if follow {
        return unpause(jobs, id, worker, &current, may_start);
    }
    requeue(jobs, id, worker, &current)?;
    status(jobs, id)
}

/// Start a job's worker again, to go on from what its output holds (`before`: its status).
fn requeue(jobs: &Path, id: &str, worker: &[OsString], before: &Value) -> Res<()> {
    let dir = folder(jobs, id)?;
    let _ = fs::remove_file(dir.join("cancel"));
    let mut queued = json!({"state": "queued", "heartbeat": time::now()});
    carry(&mut queued, before);
    replace(&dir.join("status.json"), &queued.to_string())?;
    log(&dir, "queued again (resume)");
    spawn(worker, jobs, id, true)
}

/// Look for new days for the runs kept up to date (or only `only`) and resume those that can
/// grow. Skipped: updates off, finished, queued or computing. The newest output day possible is,
/// from Earth Engine, 3 days before its newest image (one request for all runs) and, from saved
/// inputs, 2 days before their last Terra day; never after `until`. A done run, and a failed one
/// whose result still holds its last day or is gone, are not run again until their source has a
/// newer day, unless the failure may pass by itself (Earth Engine busy, no connection, a file in
/// use) or was a sign-in that ended, as there is one again; an interrupted one whose result holds more than its
/// status says is resumed.
/// Each run looked at gets `checked`: a success sets `at` and `latest` (the source's newest day)
/// and clears `error`; a failure, of the check or of starting the run, keeps the last success
/// and sets `error`. Returns the runs started, and the kind of the first failure: `offline`,
/// `signin` (no sign-in is stored: no request is sent, or Google refused it) or `other`.
pub fn check(jobs: &Path, worker: &[OsString], only: Option<&str>) -> Res<Value> {
    let (mut earth, mut started, mut failure) = (None, Vec::new(), None);
    for run in list(jobs)? {
        let (id, state, request) = (run["id"].as_str().unwrap_or_default(), run["state"].as_str().unwrap_or_default(), &run["request"]);
        if run["follow"]["active"] != true || only.is_some_and(|only| only != id) || ["queued", "computing"].contains(&state) {
            continue;
        }
        let dir = folder(jobs, id)?;
        let mut checked = read_json(&dir.join("checked"));
        let latest = match request["from_cached"].as_str() {
            Some(input) => last_terra_day(input).map_err(|e| ("other", e.to_string())),
            None => earth.get_or_insert_with(earth_latest).clone(),
        };
        match latest {
            Ok(latest) => {
                let until = request["until"].as_str().and_then(|u| date(u, "until").ok());
                let newest = (latest - lag(request)).min(until.unwrap_or(i64::MAX));
                // the last day the result holds (its days written); a run that has begun none has
                // none, whatever it was asked to replace
                let output = output_of(request);
                let result = if begun(&run, &run["result_id"], &output) { results::Store::open(&output).ok() } else { None };
                let held = result.and_then(|s| s.days().1.checked_sub(1).map(|t| s.date(t))).and_then(|d| date(&d, "").ok());
                // a failed update that already cut the result, or whose failure may pass by
                // itself, is tried again at once; one whose result is gone waits for a newer day,
                // like a done run
                let held_day = held.map(iso);
                let error = run["error"].as_str().unwrap_or_default();
                let passing = snowmappy_ee::rest::passing(error) || error.contains(IN_USE);
                let stuck = state == "failed" && !passing && kind(error) != "signin" && (held.is_none() || held_day.as_deref() == run["last_day"].as_str());
                let tried = checked["latest"] == iso(latest) && (state == "done" || stuck);
                // an interrupted run whose result went further than its status says is finished by a resume
                let behind = state == "interrupted" && held_day.as_deref() != run["last_day"].as_str();
                let before = checked.clone();
                checked["at"] = json!(time::now());
                checked["latest"] = json!(iso(latest));
                checked.as_object_mut().map(|c| c.remove("error"));
                // `paused` is looked at again: a run may be switched off or deleted while Earth Engine answers
                if (held.is_none_or(|held| held < newest) || behind) && !tried && !dir.join("paused").exists() {
                    match requeue(jobs, id, worker, &run) {
                        Ok(()) => started.push(id.to_owned()),
                        Err(e) => {
                            // not marked as looked at: the next check starts it again
                            checked = before;
                            checked["error"] = json!({"kind": "other", "message": e.to_string(), "at": time::now()});
                            failure.get_or_insert("other");
                        }
                    }
                }
            }
            Err((kind, message)) => {
                checked["error"] = json!({"kind": kind, "message": message, "at": time::now()});
                failure.get_or_insert(kind);
            }
        }
        replace(&dir.join("checked"), &checked.to_string())?;
    }
    Ok(json!({"started": started, "error": failure}))
}

/// The last Terra day of a folder of saved inputs.
fn last_terra_day(input: &str) -> Res<i64> {
    Ok(Cached::in_dir(Path::new(input), None)?.terra_times().last().ok_or("no Terra image")?.div_euclid(time::DAY))
}

/// The day of Earth Engine's newest image, or the kind of failure and its words. With no
/// sign-in stored, no request is sent.
fn earth_latest() -> Result<i64, (&'static str, String)> {
    let ask = || -> Res<Option<i64>> {
        if snowmappy_ee::auth::status()?["signed_in"] != true {
            return Ok(None);
        }
        Ok(Some(snowmappy_ee::source::latest_day(&snowmappy_ee::connect()?)?))
    };
    match ask() {
        Ok(Some(day)) => Ok(day),
        Ok(None) => Err(("signin", snowmappy_ee::auth::NOT_SIGNED_IN.into())),
        Err(e) => Err((kind(&e.to_string()), e.to_string())),
    }
}

/// The kind of an Earth Engine failure: `signin` (Google ended the sign-in, or there is none),
/// `offline` or `other`.
fn kind(error: &str) -> &'static str {
    if [snowmappy_ee::auth::SIGN_IN_ENDED, snowmappy_ee::auth::NOT_SIGNED_IN].iter().any(|s| error.contains(s)) {
        "signin"
    } else if error.contains("cannot reach") {
        "offline"
    } else {
        "other"
    }
}

/// Mark as seen the updates of a run kept up to date, or of every one (`seen` = their count).
pub fn mark_seen(jobs: &Path, id: Option<&str>) -> Res<()> {
    for run in list(jobs)? {
        let rid = run["id"].as_str().unwrap_or_default();
        if run["follow"].is_object() && id.is_none_or(|id| id == rid) {
            replace(&folder(jobs, rid)?.join("seen"), &run["follow"]["updates"].to_string())?;
        }
    }
    Ok(())
}

/// Every update of every run kept up to date, newest first: its line of `updates.jsonl` with
/// the run's `id` and `name`, and whether it was `seen`.
pub fn updates(jobs: &Path) -> Res<Vec<Value>> {
    let mut all = Vec::new();
    for run in list(jobs)? {
        let follow = &run["follow"];
        let Some(id) = run["id"].as_str().filter(|_| follow.is_object()) else { continue };
        let seen = follow["updates"].as_u64().unwrap_or(0) - follow["unseen"].as_u64().unwrap_or(0);
        for (i, mut line) in update_lines(&folder(jobs, id)?).into_iter().enumerate() {
            line["id"] = json!(id);
            line["name"] = run["request"]["name"].clone();
            line["seen"] = json!((i as u64) < seen);
            all.push(line);
        }
    }
    all.sort_by_key(|line| std::cmp::Reverse(line["at"].as_i64()));
    Ok(all)
}

/// Stores of fractional snow cover that grow with a run kept up to date (`results::Store::fsc_zarr`):
/// `fsc.json` in the run's folder lists them, `[{"out", "snow"}]`, one entry per store.
pub mod fsc {
    use super::*;

    /// Save the fractional snow cover of the result of the run `id`, read with `snow`, as a
    /// Zarr store at `out` (`results::Store::fsc_zarr`, whose answer this is, with
    /// `grows_with_run`): a run kept up to date grows it at each update (an entry of the same
    /// store is replaced). Refused while the run adds days; an update that starts meanwhile
    /// waits for the end of it (`saving`), so the two never write the store at the same time.
    pub fn save(jobs: &Path, id: &str, snow: &Value, out: &Path) -> Res<Value> {
        let (current, dir) = (status(jobs, id)?, folder(jobs, id)?);
        let saving = OpenOptions::new().write(true).create(true).truncate(false).open(dir.join("saving"))?;
        if ["queued", "computing"].contains(&current["state"].as_str().unwrap_or("")) || saving.try_lock().is_err() {
            return Err("the run is adding days: save once it has added them".into());
        }
        let (job, output) = (&current["request"], output_of(&current["request"]));
        let there = &store::identity(&output)[0];
        if there.is_string() && current["result_id"].is_string() && *there != current["result_id"] {
            return Err(format!("{} is no longer the result of this run: another one has been saved there since", output.display()).into());
        }
        let mut saved = results::Store::open(&output)?.fsc_zarr(results::Snow::from_json(snow)?, out)?;
        let grows = job["follow"] == true;
        if grows {
            let out = std::path::absolute(out)?.to_string_lossy().into_owned();
            let mut entries = read_json(&dir.join("fsc.json")).as_array().cloned().unwrap_or_default();
            entries.retain(|e| e["out"] != out.as_str());
            entries.push(json!({"out": out, "snow": snow}));
            replace(&dir.join("fsc.json"), &Value::Array(entries).to_string())?;
        }
        saved["grows_with_run"] = json!(grows);
        Ok(saved)
    }

    /// After an update of the run in `dir`, bring its stores up to date with its result at
    /// `output`. An entry whose store was deleted (its drive is there, the store is not) is
    /// dropped; one on a drive that is not there now is kept and said not reachable. Every store
    /// is tried; their problems are said together.
    pub(crate) fn update(dir: &Path, output: &Path) -> Res<()> {
        let path = dir.join("fsc.json");
        let Value::Array(entries) = read_json(&path) else { return Ok(()) };
        let deleted = |e: &&Value| {
            let out = Path::new(e["out"].as_str().unwrap_or_default());
            !out.exists() && out.ancestors().last().is_some_and(Path::exists)
        };
        let kept: Vec<Value> = entries.iter().filter(|e| !deleted(e)).cloned().collect();
        if kept.len() < entries.len() {
            replace(&path, &Value::Array(kept.clone()).to_string())?;
        }
        if kept.is_empty() {
            return Ok(());
        }
        let store = results::Store::open(output)?;
        let problems: Vec<String> = (kept.iter())
            .filter_map(|e| {
                let out = e["out"].as_str().unwrap_or_default();
                if !Path::new(out).exists() {
                    return Some(format!("{out}: not reachable"));
                }
                let saved = results::Snow::from_json(&e["snow"]).and_then(|snow| store.fsc_zarr(snow, Path::new(out)));
                // most of the errors name the store already
                saved.err().map(|err| err.to_string()).map(|err| if err.contains(out) { err } else { format!("{out}: {err}") })
            })
            .collect();
        if problems.is_empty() { Ok(()) } else { Err(problems.join("; ").into()) }
    }
}

/// Every job of the folder, newest first.
pub fn list(jobs: &Path) -> Res<Vec<Value>> {
    let mut ids: Vec<String> = match fs::read_dir(jobs) {
        Ok(entries) => entries.flatten().filter(|e| e.path().join("job.json").is_file()).map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(_) => Vec::new(),
    };
    ids.sort_by(|a, b| b.cmp(a));
    Ok(ids.iter().filter_map(|id| status(jobs, id).ok()).collect())
}

/// Forget a job that is not running: its folder goes, its result stays where it is.
pub fn remove(jobs: &Path, id: &str) -> Res<()> {
    let state = status(jobs, id)?["state"].as_str().unwrap_or("").to_owned();
    if ["queued", "computing"].contains(&state.as_str()) {
        return Err(format!("job {id} is {state}: cancel it before removing it").into());
    }
    fs::remove_dir_all(folder(jobs, id)?).map_err(|e| format!("cannot remove job {id}: {e}").into())
}

/// The worker: run one job to its end, keeping `status.json` current. One job computes at a
/// time; the others wait as "queued".
pub fn run(jobs: &Path, id: &str, resume: bool) -> Res<()> {
    let dir = folder(jobs, id)?;
    // an unexpected error ends the worker at once, in whatever thread it happens: the run then
    // reads as interrupted, and its log says why
    let panicked = dir.clone();
    std::panic::set_hook(Box::new(move |panic| {
        log(&panicked, &format!("stopped by an unexpected error: {panic}"));
        std::process::exit(101);
    }));
    let open = |path: PathBuf| OpenOptions::new().write(true).create(true).truncate(false).open(path);
    let (lock, queue) = (open(dir.join("lock"))?, open(jobs.join("queue.lock"))?);
    // `status` takes this lock for an instant to see if a worker lives, hence the second tries
    let mut tries = 0;
    while lock.try_lock().is_err() {
        tries += 1;
        if tries == 20 {
            return Err(format!("job {id} is already running").into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // a store being saved from the result (`fsc::save`) is finished first
    let saving = open(dir.join("saving"))?;
    saving.lock()?;
    // the status before this run: its days and counts stay until this run has new ones
    let before = read_json(&dir.join("status.json"));
    // runs that wait go in the order they were asked for, whichever of them finds the queue free
    let earlier = || list(jobs).is_ok_and(|runs| runs.iter().any(|run| run["state"] == "queued" && run["id"].as_str() < Some(id)));
    let my_turn = || queue.try_lock().is_ok() && (!earlier() || queue.unlock().is_err());
    while !my_turn() {
        if dir.join("cancel").exists() {
            let _ = fs::remove_file(dir.join("cancel"));
            let mut status = json!({"state": "cancelled", "heartbeat": time::now()});
            carry(&mut status, &before);
            replace(&dir.join("status.json"), &status.to_string())?;
            log(&dir, "cancelled while queued");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    let job: Value = serde_json::from_str(&fs::read_to_string(dir.join("job.json"))?)?;
    let field = |key: &str| job[key].as_str().unwrap_or_default();
    let output = output_of(&job);
    let _ = store::restore(&output); // the result there, if a run was killed while it took its place
    // a run without a saved day has begun no result: it starts as new
    let begun = begun(&before, &job["result_id"], &output);
    let resume = resume && begun;
    // the time a run took before it was stopped counts; an update of a complete result has its own
    let earlier = before["elapsed_s"].as_f64().filter(|_| !before["last_day"].is_string()).unwrap_or(0.0);
    let (start, cancelled, peak) = (Instant::now(), AtomicBool::new(false), Mutex::new(0u64));
    let (written_at, last, known) = (Mutex::new(None::<Instant>), Mutex::new(None::<Progress>), Mutex::new(before.clone()));
    let from = OnceLock::new(); // the days computed before this worker, for its speed
    let write = |state: &str, p: Option<Progress>, error: Option<&str>| {
        let ram = memory_stats::memory_stats().map_or(0, |m| m.physical_mem as u64);
        let mut peak = peak.lock().unwrap();
        *peak = ram.max(*peak);
        let mut status = json!({
            "state": state, "heartbeat": time::now(), "elapsed_s": ((earlier + start.elapsed().as_secs_f64()) * 10.0).round() / 10.0,
            "ram_mb": ram >> 20, "peak_ram_mb": *peak >> 20, "pid": std::process::id(), "output": output,
        });
        if let Some(p) = p {
            for (key, days) in [("days_in", p.days_in), ("days_out", p.days_out), ("ingested", p.ingested), ("computed", p.computed), ("written", p.written)] {
                status[key] = json!(days);
            }
            if state == "computing" {
                status["days_per_s"] = json!((p.computed - from.get_or_init(|| p.computed)) as f64 / start.elapsed().as_secs_f64());
            }
        }
        if let Some(error) = error {
            status["error"] = json!(error);
        }
        carry(&mut status, &known.lock().unwrap());
        let _ = replace(&dir.join("status.json"), &status.to_string());
    };
    // about once a second: the status, and a look at the cancel marker
    let progress = |p: Progress| {
        *last.lock().unwrap() = Some(p);
        let mut at = written_at.lock().unwrap();
        if at.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            *at = Some(Instant::now());
            write("computing", Some(p), None);
            if dir.join("cancel").exists() && whole(&before, p.written) {
                cancelled.store(true, Relaxed);
            }
        }
        !cancelled.load(Relaxed)
    };
    log(&dir, if resume { "started (resume)" } else { "started" });
    write("computing", None, None);

    let original = Path::new(field("shapefile"));
    let roi_name = if field("shapefile").is_empty() { Path::new(field("from_cached")).file_name() } else { original.file_stem() };
    let roi_name = roi_name.map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // the copy made at the start; a run made before there were copies reads the region itself
    let copy = dir.join("region").join(original.file_name().unwrap_or_default());
    let shapefile = if copy.is_file() { copy.as_path() } else { original };
    // a run kept up to date grows, and reaches as far as its source has days, up to `until`; one
    // that goes on keeps the series it began
    let follow = job["follow"] == true;
    let end = match follow {
        true => Some(follow_end(job["until"].as_str().and_then(|u| date(u, "until").ok()))),
        false if resume => begun_end(&output, &before["days_out"]),
        false => None,
    };
    let opt = Options {
        method: match field("method") {
            "linear" => Method::Linear,
            "cubic" => Method::Cubic,
            _ => Method::Nearest,
        },
        spatial: match field("spatial") {
            "neighbor_based" => Spatial::NeighborBased,
            "none" => Spatial::None,
            _ => Spatial::ElevationMean,
        },
        threads: job["threads"].as_u64().unwrap_or(0) as usize,
        layout: Layout { chunk: [32, 64, 64], zstd_level: 15, time_last: false, grow: follow },
        crs: field("crs"),
        projection: None,
        roi_name: &roi_name,
        id: job["result_id"].as_str(),
        var_name: VAR,
        counters_csv: true,
        resume,
        checkpoint: Duration::from_secs(1),
        progress: Some(&progress),
    };
    let (out, name) = (Path::new(field("out_dir")), field("name"));
    // what is at the place is this run's own, or what it was asked to replace; the runs of an earlier
    // version do not know their own, and the core compares what the results were made with
    let ours = || -> Res<()> {
        let there = store::identity(&output);
        let another = match begun {
            true => there[0].is_string() && job["result_id"].is_string() && there[0] != job["result_id"],
            false => taken(&output) && (job["overwrite"] != true || there != job["replaces"]),
        };
        if another { Err(store::another(&output).into()) } else { Ok(()) }
    };
    // the inputs: from Earth Engine (the grid, coordinates and DEM first, then the days while
    // the core computes) or from saved stores
    let source = || -> Res<Box<dyn Source>> {
        // a run that saved days goes on from them: it never downloads the whole series again unasked
        if begun && !output.exists() {
            return Err(format!("The result is no longer at {}: move it back, then resume this run, or start a new one.", output.display()).into());
        }
        ours()?;
        if field("shapefile").is_empty() {
            return Ok(Box::new(Cached::in_dir(Path::new(field("from_cached")), end)?));
        }
        log(&dir, "connecting to Earth Engine");
        let end = end.map_or(field("end").to_owned(), iso);
        let ask = snowmappy_ee::source::Ask { shapefile, start: field("start"), end: &end };
        Ok(Box::new(snowmappy_ee::source::Earth::open(&ask, snowmappy_ee::connect()?)?))
    };
    // nothing is replaced or cut back yet: a stop asked while this connects ends the worker at once
    let connected = AtomicBool::new(false);
    let source = std::thread::scope(|s| {
        let watch = s.spawn(|| {
            while !connected.load(Relaxed) {
                if dir.join("cancel").exists() {
                    let _ = fs::remove_file(dir.join("cancel"));
                    write("cancelled", None, None);
                    log(&dir, "cancelled");
                    std::process::exit(0);
                }
                std::thread::park_timeout(Duration::from_millis(250));
            }
        });
        let source = source();
        connected.store(true, Relaxed);
        watch.thread().unpark();
        source
    });
    let done = source.and_then(|source| {
        if dir.join("cancel").exists() {
            cancelled.store(true, Relaxed);
            return Err("cancelled".into());
        }
        ours()?; // again: connecting can take a while
        match field("dtype") {
            "float32" => compute::<f32>(&*source, out, name, &opt),
            "float64" => compute::<f64>(&*source, out, name, &opt),
            "uint8" => compute::<u8>(&*source, out, name, &opt),
            _ => compute::<half::f16>(&*source, out, name, &opt),
        }
        .and_then(|_| results::Store::open(&output).map_err(|e| format!("the result cannot be read back: it was moved, deleted or damaged while the run worked. Put it back and resume the run, or start a new one ({e})").into()))
    });
    let last = *last.lock().unwrap();
    match done {
        Ok(store) => {
            // the days of the result; an update also notes the days it added
            let mut added = None;
            let (first, last_day) = (store.date(0), store.date(store.days().0 - 1));
            let old = before["last_day"].as_str().and_then(|d| date(d, "").ok());
            if let (Some(old), Ok(new)) = (old, date(&last_day, ""))
                && new > old
            {
                added = Some(json!({"at": time::now(), "first": iso(old + 1), "last": last_day, "days": new - old}));
                log(&dir, &format!("{} new days, to {last_day}", new - old));
            }
            {
                let mut known = known.lock().unwrap();
                known["first_day"] = json!(first);
                known["last_day"] = json!(last_day);
            }
            // the stores of fractional snow cover that grow with the run: a problem there is
            // said in the status, and the run stays done
            let fsc_error = fsc::update(&dir, &output).err().map(|e| e.to_string());
            known.lock().unwrap()["fsc_error"] = json!(fsc_error);
            // the update's line last: a stop before `done` leaves its days to the next update's line
            if let Some(line) = added {
                let _ = OpenOptions::new().create(true).append(true).open(dir.join("updates.jsonl")).and_then(|mut f| writeln!(f, "{line}"));
            }
            // the source answered: a failed check before this run is no longer the run's problem
            let mut checked = read_json(&dir.join("checked"));
            if checked.as_object_mut().and_then(|c| c.remove("error")).is_some() {
                let _ = replace(&dir.join("checked"), &checked.to_string());
            }
            write("done", last, None);
            log(&dir, "done");
        }
        Err(_) if cancelled.load(Relaxed) => {
            let _ = fs::remove_file(dir.join("cancel"));
            write("cancelled", last, None);
            log(&dir, "cancelled");
        }
        Err(e) => {
            let e = plain(&e.to_string());
            // a sign-in that ended during an update is told as one that a check finds ended
            if follow && kind(&e) == "signin" {
                let mut checked = read_json(&dir.join("checked"));
                checked["error"] = json!({"kind": "signin", "message": e, "at": time::now()});
                let _ = replace(&dir.join("checked"), &checked.to_string());
            }
            write("failed", last, Some(&e));
            log(&dir, &format!("failed: {e}"));
        }
    }
    Ok(())
}

/// Said when a file of the result is open elsewhere (`plain`): `check` tries again, as that passes.
const IN_USE: &str = "another program is using the result's files";

/// The system's words for the failures a person can fix, said with what to do.
fn plain(e: &str) -> String {
    let full = ["os error 112", "os error 39", "No space left", "not enough space"].iter().any(|s| e.contains(s));
    let busy = ["os error 32", "os error 33", "being used by another process"].iter().any(|s| e.contains(s));
    let denied = ["(os error 5)", "Permission denied"].iter().any(|s| e.contains(s)) && !e.contains("cannot be replaced");
    if full {
        format!("the disk is full: free some space, then resume the run ({e})")
    } else if busy {
        format!("{IN_USE}: close it, then resume the run ({e})")
    } else if denied {
        format!("SnowMapPy can no longer write in the result's folder: check that you may write there, then resume the run ({e})")
    } else {
        e.to_owned()
    }
}

/// The command line (`snowmappy-job`), also what a host program hands its arguments to so that
/// it can serve as the worker. Answers are JSON.
///   start --shapefile FILE.shp --start YYYY-MM-DD --end YYYY-MM-DD --out DIR [--name N]
///         (or --from-cached DIR in place of the region and dates) [--method M] [--spatial S] [--dtype D] [--threads N] [--overwrite]
///         [--follow [--until YYYY-MM-DD]]       (kept up to date: no --end; --until is the last day to add)
///   status ID | cancel ID | resume ID | list        (all take [--jobs DIR])
///   check [ID]                                      (new days for the runs kept up to date, or for one)
///   account | sign-in | sign-out | project ID       (the Earth Engine account on this computer)
///   job-run JOBS ID [--resume]                      (the worker; started by start and resume)
///   info STORE | pixel STORE LON LAT | picture STORE STEP OUT.png      (reading a result back)
///   geotiff|netcdf STORE FIRST_STEP LAST_STEP OUT | pixel-csv STORE LON LAT OUT.csv [SNOW]      (saving it for other programs;
///                                                    a CSV file with --decimal-comma has semicolons between its columns)
///   region STORE SNOW [OUT.csv] [--columns a,b,c]      (the region day by day; the CSV's columns: results::REGION_COLUMNS)
///   snow-days STORE SNOW OUT.png      (the share of its days each pixel spent under snow)
///   fsc STORE SNOW OUT.zarr | fsc SNOW OUT.zarr --job ID      (fractional snow cover as a Zarr store; with --job, of the result of the run ID, which grows it if it is kept up to date)
/// SNOW is JSON, `{"threshold": 0.4}` or with `"intercept"` and `"slope"` (and `"rate"` for an
/// exponential) for fractional snow cover; `picture`, `geotiff` and `netcdf` take it as an
/// optional last word.
pub fn cli(args: &[String]) -> Res<String> {
    let get = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str);
    let jobs = || get("--jobs").map_or_else(default_folder, |d| Ok(PathBuf::from(d)));
    let id = || args.get(1).map(String::as_str).ok_or("which job? give its id");
    let arg = |i: usize, what: &str| args.get(i).map(String::as_str).ok_or(format!("{what} is missing"));
    let me = [std::env::current_exe()?.into_os_string()];
    let pretty = |v: Value| Ok(serde_json::to_string_pretty(&v)?);
    let comma = args.iter().any(|a| a == "--decimal-comma");
    match args.first().map(String::as_str) {
        Some("job-run") => {
            let (jobs, id) = (args.get(1).ok_or("job-run JOBS ID")?, args.get(2).ok_or("job-run JOBS ID")?);
            run(Path::new(jobs), id, args.iter().any(|a| a == "--resume"))?;
            Ok(String::new())
        }
        Some("start") => {
            let mut request = json!({"overwrite": args.iter().any(|a| a == "--overwrite")});
            if args.iter().any(|a| a == "--follow") {
                request["follow"] = json!(true);
            }
            for (flag, key) in [("--shapefile", "shapefile"), ("--start", "start"), ("--end", "end"), ("--from-cached", "from_cached"), ("--out", "out_dir"), ("--name", "name"), ("--method", "method"), ("--spatial", "spatial"), ("--dtype", "dtype"), ("--crs", "crs"), ("--until", "until")] {
                if let Some(value) = get(flag) {
                    request[key] = json!(value);
                }
            }
            if let Some(n) = get("--threads") {
                request["threads"] = json!(n.parse::<u64>().map_err(|_| format!("--threads must be a whole number, got {n:?}"))?);
            }
            let jobs = jobs()?;
            fs::create_dir_all(&jobs)?;
            pretty(json!({"id": start(&jobs, &request, &me)?}))
        }
        Some("account") => pretty(snowmappy_ee::auth::status()?),
        Some("sign-in") => {
            let open = |url: &str| -> Res<()> {
                eprintln!("Sign in with Google on this page (opening it in your browser):
{url}");
                open_in_browser(url);
                Ok(())
            };
            pretty(snowmappy_ee::auth::sign_in(open, &std::sync::atomic::AtomicBool::new(false))?)
        }
        Some("sign-out") => {
            snowmappy_ee::auth::sign_out()?;
            pretty(snowmappy_ee::auth::status()?)
        }
        Some("project") => {
            snowmappy_ee::choose_project(arg(1, "the Cloud project id")?)?;
            pretty(snowmappy_ee::auth::status()?)
        }
        Some("status") => pretty(status(&jobs()?, id()?)?),
        Some("cancel") => pretty(cancel(&jobs()?, id()?)?),
        Some("resume") => pretty(resume(&jobs()?, id()?, &me)?),
        Some("list") => pretty(Value::Array(list(&jobs()?)?)),
        Some("check") => pretty(check(&jobs()?, &me, args.get(1).filter(|a| !a.starts_with("--")).map(String::as_str))?),
        Some("info") => pretty(results::Store::open(Path::new(arg(1, "the result folder")?))?.info()?),
        Some(what @ ("pixel" | "pixel-csv")) => {
            let degrees = |i, what| arg(i, what)?.parse::<f64>().map_err(|_| format!("{what} must be a number").into());
            let (lon, lat): (Res<f64>, Res<f64>) = (degrees(2, "the longitude"), degrees(3, "the latitude"));
            let store = results::Store::open(Path::new(arg(1, "the result folder")?))?;
            let snow = args.get(5).filter(|a| !a.starts_with("--")).map(|ask| results::Snow::from_json(&serde_json::from_str(ask)?)).transpose()?;
            pretty(if what == "pixel" { store.pixel(lon?, lat?)? } else { store.pixel_csv(lon?, lat?, snow, comma, Path::new(arg(4, "the CSV file to write")?))? })
        }
        Some("region") => {
            let snow = results::Snow::from_json(&serde_json::from_str(arg(2, "how snow is read, as JSON: {\"threshold\": 0.4} or with \"intercept\" and \"slope\"")?)?)?;
            let store = results::Store::open(Path::new(arg(1, "the result folder")?))?;
            let region = store.region(snow)?;
            let columns: Vec<String> = get("--columns").map(|c| c.split(',').map(str::to_owned).collect()).unwrap_or_default();
            pretty(match args.get(3).filter(|a| !a.starts_with("--")) {
                Some(out) => store.region_csv(&region, &columns, comma, Path::new(out))?,
                None => region.series(),
            })
        }
        Some("fsc") => {
            // with --job, the result is the run's own: no STORE
            let at = usize::from(get("--job").is_none());
            let ask = serde_json::from_str(arg(at + 1, "how snow is read, as JSON: {\"threshold\": 0.4} or with \"intercept\" and \"slope\"")?)?;
            let out = Path::new(arg(at + 2, "the Zarr store to write")?);
            pretty(match get("--job") {
                Some(id) => fsc::save(&jobs()?, id, &ask, out)?,
                None => results::Store::open(Path::new(arg(1, "the result folder")?))?.fsc_zarr(results::Snow::from_json(&ask)?, out)?,
            })
        }
        Some("snow-days") => {
            let store = results::Store::open(Path::new(arg(1, "the result folder")?))?;
            let picture = store.snow_days(&store.region(results::Snow::from_json(&serde_json::from_str(arg(2, "how snow is read, as JSON")?)?)?)?, 2048);
            fs::write(arg(3, "the PNG file to write")?, picture.png()?)?;
            pretty(json!({"width": picture.width, "height": picture.height, "bounds": picture.bounds}))
        }
        Some(what @ ("geotiff" | "netcdf")) => {
            let step = |i, what| arg(i, what)?.parse::<usize>().map_err(|_| format!("{what} must be a whole number, 0 for the first day").into());
            let (first, last): (Res<usize>, Res<usize>) = (step(2, "the first time step"), step(3, "the last time step"));
            let snow = args.get(5).map(|ask| results::Snow::from_json(&serde_json::from_str(ask)?)).transpose()?;
            let (store, out) = (results::Store::open(Path::new(arg(1, "the result folder")?))?, Path::new(arg(4, "the file to write")?));
            pretty(if what == "geotiff" { store.geotiff(first?..last? + 1, out, snow)? } else { store.netcdf(first?..last? + 1, out, snow)? })
        }
        Some("picture") => {
            let step = arg(2, "the time step")?.parse().map_err(|_| "the time step must be a whole number, 0 for the first day")?;
            let snow = args.get(4).map(|ask| results::Snow::from_json(&serde_json::from_str(ask)?)).transpose()?;
            let picture = results::Store::open(Path::new(arg(1, "the result folder")?))?.picture(step, 2048, snow)?;
            fs::write(arg(3, "the PNG file to write")?, picture.png()?)?;
            pretty(json!({"width": picture.width, "height": picture.height, "bounds": picture.bounds}))
        }
        _ => Err("usage: snowmappy-job start|status|cancel|resume|list|check|info|pixel|picture|region|snow-days|geotiff|netcdf|pixel-csv|fsc (see crates/snowmappy-jobs/src/lib.rs)".into()),
    }
}

/// Opens a web page in the person's browser; when that fails the address is already on screen.
fn open_in_browser(url: &str) {
    #[cfg(windows)]
    let _ = Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("xdg-open").arg(url).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_spares_a_running_job() {
        let jobs = std::env::temp_dir().join(format!("snowmappy-remove-{}", std::process::id()));
        let id = "20260101-000000-000";
        let dir = jobs.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("job.json"), "{}").unwrap();
        fs::write(dir.join("status.json"), [0u8; 64]).unwrap(); // as a power cut can leave it
        assert!(status(&jobs, id).is_err(), "a record without its request is no job");
        fs::write(dir.join("job.json"), r#"{"out_dir": "nowhere", "name": "out"}"#).unwrap();
        // a worker holds the lock for as long as it lives
        let worker = OpenOptions::new().write(true).create(true).truncate(false).open(dir.join("lock")).unwrap();
        worker.try_lock().unwrap();
        assert!(remove(&jobs, id).is_err());
        assert!(dir.join("job.json").is_file());
        assert_eq!(status(&jobs, id).unwrap()["state"], "computing");
        drop(worker);
        assert_eq!(status(&jobs, id).unwrap()["state"], "interrupted");
        remove(&jobs, id).unwrap(); // its worker gone, it may go
        assert!(!dir.exists());
        assert!(remove(&jobs, "../x").is_err());
        fs::remove_dir_all(&jobs).unwrap();
    }

    /// An update cuts a complete result back first: a stop waits until its days are there again.
    #[test]
    fn a_stop_leaves_no_complete_result_shorter() {
        let complete = json!({"first_day": "2020-01-04", "last_day": "2020-02-06"}); // 34 days
        assert!(!whole(&complete, 0) && !whole(&complete, 33));
        assert!(whole(&complete, 34) && whole(&complete, 40));
        assert!(whole(&json!({"written": 12}), 0), "a result that was never complete stops at once");
    }

    #[test]
    fn a_sign_in_that_ended_is_told_apart() {
        assert_eq!(kind(&format!("{} (Google said invalid_grant)", snowmappy_ee::auth::SIGN_IN_ENDED)), "signin");
        assert_eq!(kind("cannot reach Earth Engine (Dns): check the internet connection, then resume the run"), "offline");
        assert_eq!(kind("Earth Engine refused a request (400: no)"), "other");
    }

    #[test]
    fn start_copies_the_region() {
        let tmp = std::env::temp_dir().join(format!("snowmappy-region-{}", std::process::id()));
        let (jobs, shp) = (tmp.join("jobs"), tmp.join("basin.shp"));
        fs::create_dir_all(&tmp).unwrap();
        // a square in WGS 84 as ArcGIS writes it; the other parts are only copied
        let mut content = 5i32.to_le_bytes().to_vec(); // a polygon
        content.resize(36, 0); // the bounding box, unread
        [1i32, 5, 0].iter().for_each(|v| content.extend(v.to_le_bytes()));
        [-7.9, 31.0, -7.2, 31.0, -7.2, 30.8, -7.9, 30.8, -7.9, 31.0f64].iter().for_each(|v| content.extend(v.to_le_bytes()));
        let mut file = vec![0u8; 100];
        file[..4].copy_from_slice(&9994i32.to_be_bytes());
        [1i32, content.len() as i32 / 2].iter().for_each(|v| file.extend(v.to_be_bytes()));
        fs::write(&shp, [file, content].concat()).unwrap();
        fs::write(shp.with_extension("prj"), r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]"#).unwrap();
        for ext in ["shx", "dbf", "cpg"] {
            fs::write(shp.with_extension(ext), ext).unwrap();
        }
        let request = json!({"shapefile": shp, "start": "2020-01-01", "end": "2020-02-01", "out_dir": tmp.join("out")});
        // the folder is written before the worker starts, and one that does not exist fails
        let e = start(&jobs, &request, &[OsString::from("no-such-snowmappy-worker")]).unwrap_err();
        assert!(e.to_string().contains("cannot start the worker"), "{e}");
        let job = fs::read_dir(&jobs).unwrap().next().unwrap().unwrap().path();
        for ext in ["shp", "shx", "dbf", "prj", "cpg"] {
            assert_eq!(fs::read(job.join("region").join(format!("basin.{ext}"))).unwrap(), fs::read(shp.with_extension(ext)).unwrap(), "{ext}");
        }
        fs::remove_dir_all(&tmp).unwrap();
    }
}

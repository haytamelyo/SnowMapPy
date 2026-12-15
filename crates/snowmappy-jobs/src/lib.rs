//! Jobs on disk: one folder per job under a jobs folder that the desktop
//! app, the MCP server and the command line share. A job runs in its own worker process, so it
//! outlives whoever started it; everything known about a job is read from its folder:
//!
//!   job.json     the validated request, written once (no token, no project id)
//!   lock         held by the worker while it lives
//!   status.json  state and progress, replaced by the worker about once a second
//!   cancel       empty marker: the worker stops at the next block and keeps what is written
//!   log.txt      what happened, one line per event
//!
//! States: queued, computing, done, failed, cancelled, and interrupted (the worker is gone and
//! the job is not finished). Cancelled, failed and interrupted jobs can be resumed.

pub mod results;

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use snowmappy_core::kernels::{Method, Spatial};
use snowmappy_core::pipeline::{Options, Progress, Source, run as compute};
use snowmappy_core::store::{Cached, Layout, VAR};
pub use snowmappy_core::Res;
use snowmappy_core::time;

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

/// What a folder of saved inputs holds: its days, its grid and its sensors.
pub fn inspect(input: &Path) -> Res<Value> {
    if let Some(missing) = ["MOD.zarr", "MOD_class.zarr", "DEM.zarr"].iter().find(|n| !input.join(n).is_dir()) {
        return Err(format!("{missing} not found in {}", input.display()).into());
    }
    let source = Cached::in_dir(input)?;
    let times = source.terra_times();
    let (first, last) = (*times.first().ok_or("no Terra image")?, times[times.len() - 1]);
    Ok(json!({
        "first_day": time::iso_date(first), "last_day": time::iso_date(last), "days": (last - first) / time::DAY + 1,
        "rows": source.lat().len(), "cols": source.lon().len(), "aqua": source.has_aqua(),
    }))
}

/// Check a request and fill in its defaults: what `job.json` holds (with `input`, what
/// `inspect` found). Runs nothing.
/// Inputs: `shapefile` (a region in WGS 84), `start` and `end` (YYYY-MM-DD), downloaded from
/// Earth Engine under the signed-in account; or `from_cached` (a folder of raw stores).
/// Other keys: `out_dir`, `name` (default "out"), `method`
/// (nearest, linear, cubic), `spatial` (elevation_mean, neighbor_based, none), `dtype`
/// (float16, float32, float64, uint8), `threads` (compute threads; 0, the default: all cores),
/// `crs` (EPSG:4326 only for now), `overwrite`.
pub fn validate(request: &Value) -> Res<Value> {
    let known = ["shapefile", "start", "end", "from_cached", "out_dir", "name", "method", "spatial", "dtype", "threads", "crs", "overwrite"];
    if let Some(key) = request.as_object().ok_or("the request must be a JSON object")?.keys().find(|k| !known.contains(&k.as_str())) {
        return Err(format!("unknown key {key:?}; known keys: {}", known.join(", ")).into());
    }
    let (input, shapefile) = (text(request, "from_cached", "")?, text(request, "shapefile", "")?);
    let found = match (input.is_empty(), shapefile.is_empty()) {
        (true, false) => {
            let region = snowmappy_ee::shp::Region::read(Path::new(shapefile))?;
            let (start, end) = (text(request, "start", "")?, text(request, "end", "")?);
            let day = |d: &str, what: &str| -> Res<i64> {
                let p: Vec<i64> = d.split('-').filter_map(|s| s.parse().ok()).collect();
                match p[..] {
                    [y, m, dd] if d.len() == 10 && (1..=12).contains(&m) && (1..=31).contains(&dd) => Ok(time::days_from_civil(y, m, dd)),
                    _ => Err(format!("{what} must be a date like 2020-01-31, got {d:?}").into()),
                }
            };
            let (a, b) = (day(start, "start")?, day(end, "end")?);
            if b < a {
                return Err(format!("the end ({end}) is before the start ({start})").into());
            }
            if b - a < 6 {
                return Err(format!("from {start} to {end} is too short: the 6-day window needs at least 6 days between the first and the last").into());
            }
            // the end date is left out, as in the reference (Earth Engine's filterDate)
            let (y, m, d) = time::civil_from_days(b - 1);
            json!({"source": "earth_engine", "region": region.name, "features": region.features.len(), "first_day": start, "last_day": format!("{y:04}-{m:02}-{d:02}"), "days": b - a})
        }
        (false, true) => {
            let found = inspect(Path::new(input))?;
            if found["days"].as_i64().unwrap_or(0) < 6 {
                return Err(format!("{input} holds {} days: at least 6 are needed (3 before and 2 after each output day)", found["days"]).into());
            }
            found
        }
        _ => return Err("give the region and the dates (shapefile, start, end), or a folder of saved inputs (from_cached), not both".into()),
    };
    let (out_dir, name) = (text(request, "out_dir", "")?, text(request, "name", "out")?);
    if out_dir.is_empty() {
        return Err("out_dir is required: the folder that will hold <name>.zarr".into());
    }
    if !matches!(Path::new(name).components().collect::<Vec<_>>()[..], [std::path::Component::Normal(_)]) {
        return Err(format!("name must be a plain file name, got {name:?}").into());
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
        return Err(format!("crs {crs}: jobs run in EPSG:4326 only for now (the Python package handles other coordinate systems)").into());
    }
    let overwrite = request["overwrite"].as_bool().unwrap_or(false);
    let output = Path::new(out_dir).join(format!("{name}.zarr"));
    if output.exists() && !overwrite {
        return Err(format!("{} exists: choose another name or set overwrite", output.display()).into());
    }
    let mut checked = json!({
        "input": found, "out_dir": out_dir, "name": name, "method": method, "spatial": spatial,
        "dtype": dtype, "threads": threads, "crs": crs, "overwrite": overwrite,
    });
    for key in ["from_cached", "shapefile", "start", "end"] {
        if !text(request, key, "")?.is_empty() {
            checked[key] = request[key].clone();
        }
    }
    Ok(checked)
}

/// Replace a small file in one step. Another process may be reading it: Windows then refuses
/// the rename for a moment, so it is tried again.
fn replace(path: &Path, content: &str) -> Res<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content)?;
    for _ in 0..100 {
        match fs::rename(&tmp, path) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => std::thread::sleep(Duration::from_millis(20)),
            done => return Ok(done?),
        }
    }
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
        cmd.creation_flags(0x0800_0000 | 0x0000_0200); // no console window, its own process group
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
    let request = validate(request)?;
    // the output folder, made if missing and written to once: a folder that cannot take the
    // result is said now, not after the download
    let out = Path::new(request["out_dir"].as_str().unwrap_or_default());
    let probe = out.join(".snowmappy-write-test");
    fs::create_dir_all(out)
        .and_then(|_| fs::write(&probe, b""))
        .and_then(|_| fs::remove_file(&probe))
        .map_err(|e| format!("cannot write in {} ({e}): choose another folder for the result", out.display()))?;
    let now = time::now();
    let stamp: String = time::iso_datetime(now).chars().filter(char::is_ascii_digit).collect();
    let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.subsec_millis();
    let id = format!("{}-{}-{millis:03}", &stamp[..8], &stamp[8..14]);
    let dir = folder(jobs, &id)?;
    fs::create_dir_all(jobs)?;
    fs::create_dir(&dir).map_err(|e| format!("cannot make the job folder {}: {e}", dir.display()))?;
    fs::write(dir.join("job.json"), serde_json::to_string_pretty(&request)?)?;
    replace(&dir.join("status.json"), &json!({"state": "queued", "heartbeat": now}).to_string())?;
    log(&dir, "queued");
    spawn(worker, jobs, &id, false)?;
    Ok(id)
}

/// The content of `status.json`, with the job id and its request. A job whose worker is gone
/// before the end reads as "interrupted".
pub fn status(jobs: &Path, id: &str) -> Res<Value> {
    let dir = folder(jobs, id)?;
    let read = |name: &str| -> Res<Value> {
        Ok(serde_json::from_str(&fs::read_to_string(dir.join(name)).map_err(|_| format!("no job {id}"))?)?)
    };
    let mut status = read("status.json")?;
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
            status = read("status.json")?;
            if unfinished(&status) {
                status["state"] = json!("interrupted");
            }
        }
    }
    status["id"] = json!(id);
    status["request"] = read("job.json")?;
    Ok(status)
}

/// Ask a job to stop. Its worker finishes the block in work; what is written stays readable.
pub fn cancel(jobs: &Path, id: &str) -> Res<Value> {
    let current = status(jobs, id)?;
    if !FINISHED.contains(&current["state"].as_str().unwrap_or("")) {
        File::create(folder(jobs, id)?.join("cancel"))?;
    }
    status(jobs, id)
}

/// Go on with a cancelled, failed or interrupted job from what its output already holds.
pub fn resume(jobs: &Path, id: &str, worker: &[OsString]) -> Res<Value> {
    let state = status(jobs, id)?["state"].as_str().unwrap_or("").to_owned();
    if !["cancelled", "failed", "interrupted"].contains(&state.as_str()) {
        return Err(format!("job {id} is {state}: only a cancelled, failed or interrupted job can be resumed").into());
    }
    let dir = folder(jobs, id)?;
    let _ = fs::remove_file(dir.join("cancel"));
    replace(&dir.join("status.json"), &json!({"state": "queued", "heartbeat": time::now()}).to_string())?;
    log(&dir, "queued again (resume)");
    spawn(worker, jobs, id, true)?;
    status(jobs, id)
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
    while queue.try_lock().is_err() {
        if dir.join("cancel").exists() {
            let _ = fs::remove_file(dir.join("cancel"));
            replace(&dir.join("status.json"), &json!({"state": "cancelled", "heartbeat": time::now()}).to_string())?;
            log(&dir, "cancelled while queued");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    let job: Value = serde_json::from_str(&fs::read_to_string(dir.join("job.json"))?)?;
    let field = |key: &str| job[key].as_str().unwrap_or_default();
    let (start, cancelled, peak) = (Instant::now(), AtomicBool::new(false), Mutex::new(0u64));
    let (written_at, last) = (Mutex::new(None::<Instant>), Mutex::new(None::<Progress>));
    let write = |state: &str, p: Option<Progress>, error: Option<&str>| {
        let ram = memory_stats::memory_stats().map_or(0, |m| m.physical_mem as u64);
        let mut peak = peak.lock().unwrap();
        *peak = ram.max(*peak);
        let mut status = json!({
            "state": state, "heartbeat": time::now(), "elapsed_s": (start.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            "ram_mb": ram >> 20, "peak_ram_mb": *peak >> 20, "pid": std::process::id(),
            "output": Path::new(field("out_dir")).join(format!("{}.zarr", field("name"))),
        });
        if let Some(p) = p {
            for (key, days) in [("days_in", p.days_in), ("days_out", p.days_out), ("ingested", p.ingested), ("computed", p.computed), ("written", p.written)] {
                status[key] = json!(days);
            }
        }
        if let Some(error) = error {
            status["error"] = json!(error);
        }
        let _ = replace(&dir.join("status.json"), &status.to_string());
    };
    // about once a second: the status, and a look at the cancel marker
    let progress = |p: Progress| {
        *last.lock().unwrap() = Some(p);
        let mut at = written_at.lock().unwrap();
        if at.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            *at = Some(Instant::now());
            write("computing", Some(p), None);
            if dir.join("cancel").exists() {
                cancelled.store(true, Relaxed);
            }
        }
        !cancelled.load(Relaxed)
    };
    log(&dir, if resume { "started (resume)" } else { "started" });
    write("computing", None, None);

    let shapefile = Path::new(field("shapefile"));
    let roi_name = if field("shapefile").is_empty() { Path::new(field("from_cached")).file_name() } else { shapefile.file_stem() };
    let roi_name = roi_name.map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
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
        layout: Layout { chunk: [32, 64, 64], zstd_level: 15, time_last: false },
        crs: field("crs"),
        projection: None,
        roi_name: &roi_name,
        var_name: VAR,
        counters_csv: true,
        resume,
        checkpoint: Duration::from_secs(1),
        progress: Some(&progress),
    };
    let (out, name) = (Path::new(field("out_dir")), field("name"));
    // the inputs: from Earth Engine (the grid, coordinates and DEM first, then the days while
    // the core computes) or from saved stores
    let source: Res<Box<dyn Source>> = if shapefile.as_os_str().is_empty() {
        Cached::in_dir(Path::new(field("from_cached"))).map(|s| Box::new(s) as Box<dyn Source>)
    } else {
        log(&dir, "connecting to Earth Engine");
        let ask = snowmappy_ee::source::Ask { shapefile, start: field("start"), end: field("end") };
        snowmappy_ee::connect().and_then(|client| snowmappy_ee::source::Earth::open(&ask, client)).map(|s| Box::new(s) as Box<dyn Source>)
    };
    let done = source.and_then(|source| match field("dtype") {
        "float32" => compute::<f32>(&*source, out, name, &opt),
        "float64" => compute::<f64>(&*source, out, name, &opt),
        "uint8" => compute::<u8>(&*source, out, name, &opt),
        _ => compute::<half::f16>(&*source, out, name, &opt),
    });
    let last = *last.lock().unwrap();
    match done {
        Ok(_) => {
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
            write("failed", last, Some(&e));
            log(&dir, &format!("failed: {e}"));
        }
    }
    Ok(())
}

/// The system's words for the failures a person can fix, said with what to do.
fn plain(e: &str) -> String {
    let full = ["os error 112", "os error 39", "No space left", "not enough space"].iter().any(|s| e.contains(s));
    let busy = ["os error 32", "os error 33", "being used by another process"].iter().any(|s| e.contains(s));
    if full {
        format!("the disk is full: free some space, then resume the run ({e})")
    } else if busy {
        format!("another program is using the result's files: close it, then resume the run ({e})")
    } else {
        e.to_owned()
    }
}

/// The command line (`snowmappy-job`), also what a host program hands its arguments to so that
/// it can serve as the worker. Answers are JSON.
///   start --shapefile FILE.shp --start YYYY-MM-DD --end YYYY-MM-DD --out DIR [--name N]
///         (or --from-cached DIR in place of the region and dates) [--method M] [--spatial S] [--dtype D] [--threads N] [--overwrite]
///   status ID | cancel ID | resume ID | list        (all take [--jobs DIR])
///   account | sign-in | sign-out | project ID       (the Earth Engine account on this computer)
///   job-run JOBS ID [--resume]                      (the worker; started by start and resume)
///   info STORE | pixel STORE LON LAT | picture STORE STEP OUT.png      (reading a result back)
///   geotiff|netcdf STORE FIRST_STEP LAST_STEP OUT | pixel-csv STORE LON LAT OUT.csv      (saving it for other programs)
///   region STORE SNOW [OUT.csv]      (the region day by day: mean, area with a value, area under snow)
///   snow-days STORE SNOW OUT.png      (the share of its days each pixel spent under snow)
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
    match args.first().map(String::as_str) {
        Some("job-run") => {
            let (jobs, id) = (args.get(1).ok_or("job-run JOBS ID")?, args.get(2).ok_or("job-run JOBS ID")?);
            run(Path::new(jobs), id, args.iter().any(|a| a == "--resume"))?;
            Ok(String::new())
        }
        Some("start") => {
            let mut request = json!({"overwrite": args.iter().any(|a| a == "--overwrite")});
            for (flag, key) in [("--shapefile", "shapefile"), ("--start", "start"), ("--end", "end"), ("--from-cached", "from_cached"), ("--out", "out_dir"), ("--name", "name"), ("--method", "method"), ("--spatial", "spatial"), ("--dtype", "dtype"), ("--crs", "crs")] {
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
            snowmappy_ee::auth::set_project(arg(1, "the Cloud project id")?)?;
            pretty(snowmappy_ee::auth::status()?)
        }
        Some("status") => pretty(status(&jobs()?, id()?)?),
        Some("cancel") => pretty(cancel(&jobs()?, id()?)?),
        Some("resume") => pretty(resume(&jobs()?, id()?, &me)?),
        Some("list") => pretty(Value::Array(list(&jobs()?)?)),
        Some("info") => pretty(results::Store::open(Path::new(arg(1, "the result folder")?))?.info()?),
        Some(what @ ("pixel" | "pixel-csv")) => {
            let degrees = |i, what| arg(i, what)?.parse::<f64>().map_err(|_| format!("{what} must be a number").into());
            let (lon, lat): (Res<f64>, Res<f64>) = (degrees(2, "the longitude"), degrees(3, "the latitude"));
            let store = results::Store::open(Path::new(arg(1, "the result folder")?))?;
            pretty(if what == "pixel" { store.pixel(lon?, lat?)? } else { store.pixel_csv(lon?, lat?, Path::new(arg(4, "the CSV file to write")?))? })
        }
        Some("region") => {
            let snow = results::Snow::from_json(&serde_json::from_str(arg(2, "how snow is read, as JSON: {\"threshold\": 0.4} or with \"intercept\" and \"slope\"")?)?)?;
            let store = results::Store::open(Path::new(arg(1, "the result folder")?))?;
            let region = store.region(snow)?;
            pretty(match args.get(3) {
                Some(out) => store.region_csv(&region, Path::new(out))?,
                None => region.series(),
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
        _ => Err("usage: snowmappy-job start|status|cancel|resume|list|info|pixel|picture|region|snow-days|geotiff|netcdf|pixel-csv (see crates/snowmappy-jobs/src/lib.rs)".into()),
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
        fs::write(dir.join("status.json"), r#"{"state": "computing"}"#).unwrap();
        // a worker holds the lock for as long as it lives
        let worker = OpenOptions::new().write(true).create(true).truncate(false).open(dir.join("lock")).unwrap();
        worker.try_lock().unwrap();
        assert!(remove(&jobs, id).is_err());
        assert!(dir.join("job.json").is_file());
        drop(worker);
        remove(&jobs, id).unwrap(); // its worker gone, it reads as interrupted and may go
        assert!(!dir.exists());
        assert!(remove(&jobs, "../x").is_err());
        fs::remove_dir_all(&jobs).unwrap();
    }
}

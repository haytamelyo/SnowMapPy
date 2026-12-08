"""Stage timing and peak RAM of the REFERENCE pipeline, without changing it.

Run inside the reference venv, in front of any script that calls the reference:

  python bench/time_stages.py <label> bench/make_fixtures.py gee --name ... (same arguments)
  python bench/time_stages.py <label> bench/replay_reference.py bench/fixtures/<name> <out_dir>

Wraps the reference's stage functions with timers (values are untouched) and samples the
process RSS. Writes bench/results/stages-<label>.json and prints one row per pipeline run.

The reference downloads lazily, so "download" is not one stage. The split is:
  open        load_modis_cloud_data: Earth Engine session, lazy xee datasets, clip, chunk
  save_raw    save_original_data: first full download, written to the raw Zarr stores
  materialise the two `.values` calls that read the whole Terra cube to get its shape
  frames      per-day frame loads inside the time loop (download or local read, per window day)
  compute     the time loop without the frame loads (mask, merge, correction, interpolation)
  write       save_as_zarr of the output cube

When the script gets `--project` (an Earth Engine run), the body of every distinct
computePixels/computeValue request the reference makes is also written to
bench/results/requests-<label>.jsonl, with the project id replaced, to compare the new
downloader's requests with them. Credentials never pass through those two functions.
"""
import hashlib
import json
import runpy
import sys
import threading
import time
from pathlib import Path

import psutil

label, script, sys.argv = sys.argv[1], sys.argv[2], sys.argv[2:]
sys.path.insert(0, str(Path(script).resolve().parent))
import SnowMapPy.cloud.processor as P

runs, cur, peak = [], {}, [0.0]
proc = psutil.Process()
out = Path(__file__).resolve().parent / "results"
out.mkdir(exist_ok=True)
project = sys.argv[sys.argv.index("--project") + 1] if "--project" in sys.argv[:-1] else None
ee_calls = {"total": 0, "distinct": 0, "not_recorded": 0, "recorder_s": 0.0}


def sample():
    while True:
        rss = proc.memory_info().rss / 2**20
        peak[0] = max(peak[0], rss)
        cur["peak_rss_mb"] = max(cur.get("peak_rss_mb", 0.0), rss)
        time.sleep(0.05)


def timed(name, key, on_exit=None):
    fn = getattr(P, name)

    def wrapper(*a, **k):
        t0 = time.perf_counter()
        cur.setdefault("t_first_" + key, t0)
        try:
            return fn(*a, **k)
        finally:
            cur[key] = cur.get(key, 0.0) + time.perf_counter() - t0
            cur["last_" + key] = time.perf_counter() - t0
            cur["t_end_" + key] = time.perf_counter()
            if on_exit:
                on_exit()
    setattr(P, name, wrapper)


def close_run():
    r = dict(cur)
    cur.clear()
    loop = r.get("loop", 0.0)
    frames = r.get("frames", 0.0)
    # the whole-cube read inside process_files_array happens before the first frame load
    mat2 = r.get("t_first_frames", r.get("t_first_loop", 0.0)) - r.get("t_first_loop", 0.0)
    mat1 = r.get("t_first_loop", 0.0) - r.get("t_first_series", 0.0)
    runs.append({
        "open_s": r.get("open", 0.0),
        "save_raw_s": (r["t_first_series"] - r["t_end_open"]) if "t_end_open" in r else 0.0,
        "materialise_s": mat1 + mat2,
        "frames_s": frames,
        "compute_s": loop - frames - mat2,
        "write_s": r.get("last_write", 0.0),  # the output store; raw-data saves are in save_raw_s
        "total_s": r["t_end_series"] - r.get("t_first_open", r["t_first_series"]),
        "peak_rss_mb": r.get("peak_rss_mb", 0.0),
    })


def record_requests(path):
    """Wrap ee.data.computePixels/computeValue to log each distinct request body. Never raises."""
    import ee
    lock, seen = threading.Lock(), set()
    path.unlink(missing_ok=True)

    def plain(v):
        if isinstance(v, dict):
            return {k: plain(x) for k, x in v.items()}
        if isinstance(v, (list, tuple)):
            return [plain(x) for x in v]
        if isinstance(v, ee.Encodable):
            return ee.serializer.encode(v, for_cloud_api=True)
        return v if isinstance(v, (str, int, float, bool, type(None))) else repr(v)

    def wrap(name):
        fn = getattr(ee.data, name)

        def wrapper(*a, **k):
            t = time.perf_counter()
            try:
                line = json.dumps({"call": name, "args": plain(a), "kwargs": plain(k)}, sort_keys=True)
                line = line.replace(project, "PROJECT_ID")
                digest = hashlib.sha1(line.encode()).digest()
                with lock:
                    ee_calls["total"] += 1
                    if digest not in seen:
                        seen.add(digest)
                        ee_calls["distinct"] += 1
                        with open(path, "a") as f:
                            f.write(line + "\n")
            except Exception:
                ee_calls["not_recorded"] += 1
            with lock:
                ee_calls["recorder_s"] += time.perf_counter() - t
            return fn(*a, **k)
        setattr(ee.data, name, wrapper)

    wrap("computePixels")
    wrap("computeValue")


if project:
    try:
        record_requests(out / f"requests-{label}.jsonl")
    except Exception as e:
        print(f"request recording is off ({type(e).__name__})")
timed("load_modis_cloud_data", "open")
timed("_load_or_create_nan_array", "frames")
timed("process_files_array", "loop")
timed("save_as_zarr", "write")
timed("modis_time_series_cloud", "series", on_exit=close_run)
threading.Thread(target=sample, daemon=True).start()

t0 = time.perf_counter()
try:
    runpy.run_path(script, run_name="__main__")
finally:
    argv = [a for i, a in enumerate(sys.argv) if sys.argv[i - 1] != "--project"]  # never record the project id
    res = {"label": label, "argv": argv, "wall_s": time.perf_counter() - t0, "peak_rss_mb": peak[0], "runs": runs}
    if project:
        res["earth_engine_requests"] = ee_calls
        print(f"Earth Engine requests: {ee_calls['total']} ({ee_calls['distinct']} distinct) -> {out / f'requests-{label}.jsonl'}")
    (out / f"stages-{label}.json").write_text(json.dumps(res, indent=2))
    cols = ["open_s", "save_raw_s", "materialise_s", "frames_s", "compute_s", "write_s", "total_s", "peak_rss_mb"]
    print("\n| run | " + " | ".join(cols) + " |\n|---|" + "---|" * len(cols))
    for i, r in enumerate(runs):
        print(f"| {i} | " + " | ".join(f"{r[c]:.1f}" for c in cols) + " |")
    print(f"wall {res['wall_s']:.1f} s, peak RSS {peak[0]:.0f} MB -> {out / f'stages-{label}.json'}")

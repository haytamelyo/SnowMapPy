"""Check the job runner (crates/snowmappy-jobs, program `snowmappy-job`) on cached fixtures.

  python bench/jobs_check.py [--long synth256_1920] [--long-threads 0] [--short synth256]

A job is a folder on disk run by its own worker process. Checked here, through the command line
only (on the same library the MCP server calls):
  1. a job runs to "done" after the command that started it has returned, and its output
     passes both output checks;
  2. a cancelled job stops with a readable part, reads "cancelled", and after `resume` ends
     with an output that passes both output checks;
  3. a job whose worker is killed reads "interrupted", and resumes the same way, also when its
     record does not tell yet of the days it had saved;
  4. two jobs started together never compute at the same time, and both end "done";
  5. bad requests are refused with a message, and nothing is started, also when the result would
     replace one of the inputs, or the region file has a local coordinate system; several programs starting runs at the same moment all succeed;
  6. a result belongs to one run at a time: a second run for it is refused while the first waits or
     computes, and so is a stopped one that would go on; an older run resumed onto the result of
     another, or a run at whose place another result is saved before its turn, before its first days
     or after them, fails and changes nothing, also when both are results of version 0.0.1, which
     share one id; a run that replaces a result, stopped before its turn, leaves it as it was, and
     replaces it once resumed (its record damaged or not), but not the result of a later run, nor
     a part that its own run has gone on with since; a run kept up to date that was stopped before
     its first day holds no place; no fractional snow cover is saved from another run's result;
  7. a result moved or deleted while its run works ends that run as failed, and half a result moved
     away, or with a part missing, is not begun again: back in its place, the run goes on, also when
     its own record was damaged; a record without a request is no job; a result that is open in
     another program (Windows) is left whole by the run that would replace it, and so is one
     whose run fails before its first days are saved, here on damaged inputs, which it names; a
     result that a killed run had moved aside is put back, or goes when the new one is there;
  8. `list` gives every job, newest first.
Exit 0 only if everything passes.
"""
import argparse
import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import geopandas
from shapely.geometry import box

import check_metadata
import compare_outputs
from locks import hold, release

BENCH = Path(__file__).resolve().parent
ap = argparse.ArgumentParser()
ap.add_argument("--long", default="synth256_1920", help="fixture long enough to be stopped mid-run")
ap.add_argument("--long-threads", default="0", help="compute threads of the long jobs (0: all cores); 1 slows a shorter fixture down enough")
ap.add_argument("--short", default="synth256")
ap.add_argument("--bin", default=str(BENCH.parent / "target/release/snowmappy-job"))
a = ap.parse_args()
a.bin = str(Path(a.bin).resolve())  # Windows starts a program from a full path only
tmp = Path(tempfile.mkdtemp(prefix="snowjobs-"))
jobs = tmp / "jobs"


def call(*args: str) -> tuple[int, str]:
    done = subprocess.run([a.bin, *args, "--jobs", str(jobs)], capture_output=True, text=True)
    return done.returncode, (done.stdout if done.returncode == 0 else done.stderr).strip()


def start(fixture: str, out: str, *more: str) -> str:
    code, answer = call("start", "--from-cached", str(BENCH / "fixtures" / fixture), "--out", str(tmp / out), *more)
    assert code == 0, answer
    return json.loads(answer)["id"]


def status(job: str) -> dict:
    code, answer = call("status", job)
    assert code == 0, answer
    return json.loads(answer)


def wait(job: str, until, seconds: float = 300, seen: list | None = None) -> dict:
    """Poll a job until `until(status)`; every state met on the way goes into `seen`."""
    end = time.monotonic() + seconds
    while True:
        s = status(job)
        if seen is not None and (not seen or seen[-1] != s["state"]):
            seen.append(s["state"])
        if until(s):
            return s
        assert time.monotonic() < end, f"job {job} still {s['state']} after {seconds} s"
        time.sleep(0.05)


def ended(s: dict) -> bool:
    return s["state"] in ("done", "failed", "cancelled", "interrupted")


def judged(fixture: str, out: str, combo: str = "nearest_old") -> list:
    problems = compare_outputs.compare(BENCH / "golden" / fixture / combo, tmp / out)
    return problems + check_metadata.check(*check_metadata.read(tmp / out / "out.zarr"))


def move(old: Path, new: Path) -> None:
    """Rename a folder, again while the worker has a file of it open (Windows refuses then)."""
    for _ in range(1000):
        try:
            old.rename(new)
            return
        except PermissionError:
            time.sleep(0.01)
    raise AssertionError(f"{old} cannot be moved")


def saved(out: str) -> int:
    """The days an unfinished result says it holds: the record of its run may tell of more, or of none yet."""
    try:
        return json.loads((tmp / out / "out.zarr" / "zarr.json").read_text())["attributes"].get("snowmappy_days_written", 0)
    except (OSError, ValueError, KeyError):
        return 0


def tree(out: str) -> dict:
    """Hashes of the files of a result."""
    return {str(p.relative_to(tmp / out)): hashlib.sha256(p.read_bytes()).hexdigest() for p in (tmp / out).rglob("*") if p.is_file()}


results = []


def step(name: str, problems: list, note: str = "") -> None:
    results.append(not problems)
    print(f"{name}: {'FAIL ' + '; '.join(map(str, problems[:3])) if problems else 'PASS' + (' (' + note + ')' if note else '')}", flush=True)


try:
    # 1. a plain run
    job, seen = start(a.short, "plain"), []
    s = wait(job, ended, seen=seen)
    problems = [] if s["state"] == "done" else [f"ended {s['state']}: {s.get('error')}"]
    problems += [] if s.get("written") == s.get("days_out") and s.get("days_out") else [f"progress at the end: {s}"]
    step("run to the end", problems or judged(a.short, "plain"), f"{s.get('days_out')} days in {s.get('elapsed_s')} s, peak {s.get('peak_ram_mb')} MB, states seen: {' > '.join(seen)}")

    # 2. cancel, then resume
    slow = ("--threads", a.long_threads)
    job = start(a.long, "cancel", *slow)
    wait(job, lambda s: s.get("written", 0) > 0 or ended(s))
    call("cancel", job)
    s = wait(job, ended)
    part, taken, least = s.get("written", 0), s["elapsed_s"], []
    problems = [] if s["state"] == "cancelled" and 0 < part < s["days_out"] else [f"after cancel: {s['state']}, {part} of {s.get('days_out')} days"]
    # a run asked for meanwhile to replace that part, and stopped before its turn: it waits for 6.
    lock = hold(jobs / "queue.lock")
    asked = start(a.short, "cancel", "--overwrite")
    call("cancel", asked)
    wait(asked, ended)
    release(lock)
    code, answer = call("resume", job)
    problems += [] if code == 0 else [f"resume refused: {answer}"]
    s = wait(job, lambda s: least.append(s.get("elapsed_s", 0)) or s["state"] == "done" or (ended(s) and s["state"] != "cancelled"))
    problems += [] if s["state"] == "done" else [f"after resume: {s['state']}: {s.get('error')}"]
    problems += [] if min(least) >= taken else [f"the time taken starts again: {min(least)} s after {taken} s"]
    step("cancel, then resume", problems or judged(a.long, "cancel"), f"stopped at {part} of {s.get('days_out')} days")

    # 3. kill the worker, then resume; then once more, with a record written before the first days were
    # saved (it is written once a second), as a worker killed right after them leaves it
    job, killed, problems = start(a.long, "kill", *slow), [], []
    for behind in (False, True):
        s = wait(job, lambda s: s["state"] == "computing" and saved("kill") > 0 and s.get("pid", 0) not in killed + [0] or ended(s))
        os.kill(s["pid"], signal.SIGTERM)
        killed.append(s["pid"])
        s = wait(job, lambda s: s["state"] != "computing", seconds=30)
        problems += [] if s["state"] == "interrupted" else [f"after the kill: {s['state']}"]
        if behind:
            record = jobs / job / "status.json"
            record.write_text(json.dumps(json.loads(record.read_text()) | {"written": 0}))
        code, answer = call("resume", job)
        problems += [] if code == 0 else [f"resume refused: {answer}"]
    s = wait(job, lambda s: s["state"] in ("done", "failed", "cancelled"))
    problems += [] if s["state"] == "done" else [f"after resume: {s['state']}: {s.get('error')}"]
    problems += [] if (jobs / job / "log.txt").read_text().count("started (resume)") == 2 else ["it began again from its first day"]
    step("kill the worker, then resume", problems or judged(a.long, "kill"))

    # 4. two jobs at once: one computes, the other waits
    first, second = start(a.long, "queue1", *slow), start(a.long, "queue2", *slow)
    together, waited = 0, 0
    while True:
        states = [status(first)["state"], status(second)["state"]]
        # the two looks are not at one instant: the first job may end and the second begin in
        # between. They overlap only if the first is still computing after the second was seen to.
        together += states == ["computing", "computing"] and status(first)["state"] == "computing"
        waited += sorted(states) == ["computing", "queued"]
        if all(state in ("done", "failed", "cancelled", "interrupted") for state in states):
            break
        time.sleep(0.05)
    problems = [] if states == ["done", "done"] else [f"ended {states}"]
    problems += [f"both computing at the same time ({together} looks)"] if together else []
    problems += [] if waited else ["never saw one job waiting for the other"]
    step("two jobs: one at a time", problems or judged(a.long, "queue1") + judged(a.long, "queue2"))

    # 5. bad requests
    fixture, problems = str(BENCH / "fixtures" / a.short), []
    shutil.copytree(fixture, tmp / "inputs")
    before = len(json.loads(call("list")[1]))
    (tmp / "other" / "out.zarr").mkdir(parents=True)
    (tmp / "other" / "out.zarr" / "notes.txt").write_text("not a result")
    for why, args in [
        ("unknown method", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--method", "spline"]),
        ("projected CRS", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--crs", "EPSG:32629"]),
        ("threads not a number", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--threads", "many"]),
        ("name with a path in it", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--name", "../elsewhere"]),
        ("name Windows cannot use", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--name", "winter: 2020?"]),
        ("name with a slash at its end", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--name", "winter/"]),
        ("dates with saved inputs", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--start", "2020-01-01", "--end", "2020-02-01"]),
        ("uint8 with linear", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--method", "linear", "--dtype", "uint8"]),
        ("no input", ["--out", str(tmp / "bad")]),
        ("input without stores", ["--from-cached", str(tmp), "--out", str(tmp / "bad")]),
        ("output exists", ["--from-cached", fixture, "--out", str(tmp / "plain")]),
        ("something else there", ["--from-cached", fixture, "--out", str(tmp / "other"), "--overwrite"]),
        ("output over an input", ["--from-cached", str(tmp / "inputs"), "--out", str(tmp / "inputs"), "--name", "MOD", "--overwrite"]),
        ("into another result", ["--from-cached", fixture, "--out", str(tmp / "plain" / "out.zarr")]),
        ("into a new folder of another result", ["--from-cached", fixture, "--out", str(tmp / "plain" / "out.zarr" / "NDSI_Snow_Cover" / "new")]),
    ]:
        code, answer = call("start", *args)
        problems += [] if code != 0 and answer else [f"{why}: accepted"]
    # a system without a place on Earth, as MapInfo or a drawing gives it: said in words, also where PROJ is not there
    geopandas.GeoDataFrame(geometry=[box(0, 0, 900, 900)], crs="EPSG:32629").to_file(tmp / "local.shp")
    (tmp / "local.prj").write_text('LOCAL_CS["Nonearth",UNIT["Meter",1.0]]')
    code, answer = call("start", "--shapefile", str(tmp / "local.shp"), "--start", "2020-02-01", "--end", "2020-01-01", "--out", str(tmp / "bad"))
    problems += [] if code == 1 and ("without a place on Earth" in answer or "PROJ" in answer) else [f"a region with a local coordinate system: {code} {answer}"]
    problems += [] if len(json.loads(call("list")[1])) == before else ["a refused request left a job behind"]
    code, answer = call("resume", job)
    problems += [] if code != 0 and "done" in answer else ["a finished job was resumed"]
    code, answer = call("status", "..")
    problems += [] if code != 0 else ["a path was taken as a job id"]
    problems += [] if (tmp / "inputs" / "MOD.zarr").is_dir() else ["an input was removed"]
    # five programs at once, into one folder: a run each
    many = [subprocess.Popen([a.bin, "start", "--from-cached", fixture, "--out", str(tmp / "many"), "--name", f"run{i}", "--jobs", str(jobs)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for i in range(5)]
    said = [(p.communicate(), p.returncode) for p in many]
    started = {json.loads(answer)["id"] for (answer, _), code in said if code == 0}
    problems += [] if len(started) == 5 else [f"five runs started at once: {[e for (_, e), code in said if code]}"]
    problems += [] if all(wait(job, ended)["state"] == "done" for job in started) else ["a run of the five did not finish"]
    step("bad requests are refused", problems)

    # 6. a result belongs to one run at a time
    lock = hold(jobs / "queue.lock")  # what is started now waits
    first, problems = start(a.short, "shared"), []
    for more in ([], ["--overwrite"]):
        code, answer = call("start", "--from-cached", fixture, "--out", str(tmp / "shared"), *more)
        problems += [] if code != 0 and "still making this result" in answer and first in answer else [f"a second run for the same result {more}: {answer}"]
    # a run kept up to date, stopped before its first day, leaves its place to others
    unbegun = start(a.short, "late", "--follow")
    call("cancel", unbegun)
    wait(unbegun, ended)
    late = start(a.short, "late")
    code, answer = call("resume", unbegun)
    problems += [] if code != 0 and "still making this result" in answer and late in answer else [f"a run kept up to date, resumed while another makes its result: {answer}"]
    # a result saved there while this one waits, as by another program
    shutil.copytree(tmp / "plain" / "out.zarr", tmp / "late" / "out.zarr")
    kept = {out: tree(out) for out in ("late", "plain")}
    replace = start(a.short, "plain", "--overwrite")
    call("cancel", replace)
    line = [start(a.short, f"line{i}") for i in range(8)]  # of four, the order was right by chance now and then
    release(lock)
    states = {name: wait(job, ended) for name, job in (("shared", first), ("late", late), ("replace", replace))}
    ends = [wait(job, ended) and (jobs / job / "status.json").stat().st_mtime_ns for job in line]
    problems += [] if ends == sorted(ends) else ["runs that waited did not go in the order they were asked for"]
    problems += [] if [s["state"] for s in states.values()] == ["done", "failed", "cancelled"] and "Another result was saved" in states["late"]["error"] else [f"ended {[(s['state'], s.get('error')) for s in states.values()]}"]
    problems += [f"{out}: the result there was changed" for out in kept if tree(out) != kept[out]]
    (jobs / replace / "status.json").write_bytes(bytes(300))  # as a power cut can leave it: its length, without its content
    problems += [] if not status(replace).get("written") else ["a run counts the days of the result it was to replace as its own"]
    call("resume", replace)
    s = wait(replace, lambda s: s["state"] in ("done", "failed"))
    problems += [] if s["state"] == "done" and tree("plain") != kept["plain"] else [f"the replacing run, resumed: {s['state']} {s.get('error')}"]
    # a run stopped before its turn, resumed after another run has replaced the result it was to replace
    lock = hold(jobs / "queue.lock")
    stale = start(a.short, "plain", "--overwrite")
    call("cancel", stale)
    wait(stale, ended)
    release(lock)
    s = wait(start(a.short, "plain", "--overwrite"), ended)
    problems += [] if s["state"] == "done" else [f"the run after it: {s['state']} {s.get('error')}"]
    kept = tree("plain")
    call("resume", stale)
    s = wait(stale, lambda s: s["state"] in ("done", "failed"))
    problems += [] if s["state"] == "failed" and "Another result was saved" in s["error"] and tree("plain") == kept else [f"a run resumed onto a later result: {s['state']} {s.get('error')}, that result {'kept' if tree('plain') == kept else 'changed'}"]
    # one asked to replace a part, resumed after the run of that part has completed it (2.)
    kept = tree("cancel")
    call("resume", asked)
    s = wait(asked, lambda s: s["state"] in ("done", "failed"))
    problems += [] if s["state"] == "failed" and "Another result was saved" in s["error"] and tree("cancel") == kept else [f"a run resumed onto a part completed since: {s['state']} {s.get('error')}, that result {'kept' if tree('cancel') == kept else 'changed'}"]
    # an older run, stopped, resumed after another run has replaced its result
    older = start(a.long, "taken", *slow)
    wait(older, lambda s: s.get("written", 0) > 0 or ended(s))
    call("cancel", older)
    problems += [] if (s := wait(older, ended))["state"] == "cancelled" else [f"the older run: {s['state']}"]
    lock = hold(jobs / "queue.lock")
    newer = start(a.short, "taken", "--overwrite")
    code, answer = call("resume", older)
    problems += [] if code != 0 and "still making this result" in answer and newer in answer else [f"the older run, resumed while another waits to replace its result: {answer}"]
    release(lock)
    problems += [] if (s := wait(newer, ended))["state"] == "done" else [f"the newer run: {s['state']} {s.get('error')}"]
    kept = tree("taken")
    call("resume", older)
    s = wait(older, lambda s: s["state"] in ("done", "failed"))
    problems += [] if s["state"] == "failed" and "Another result was saved" in s["error"] and tree("taken") == kept else [f"the older run, resumed: {s['state']} {s.get('error')}, the newer result {'kept' if tree('taken') == kept else 'changed'}"]
    code, answer = call("fsc", '{"threshold": 0.4}', str(tmp / "fsc.zarr"), "--job", older)
    problems += [] if code != 0 and "no longer the result of this run" in answer and not (tmp / "fsc.zarr").exists() else [f"fractional snow cover saved for a run whose result was replaced: {answer}"]
    # another program saves its result there: before the turn of a run that replaces one of version
    # 0.0.1, before the first days of a run, and after them
    others = {"nearest": BENCH / "golden" / a.short / "nearest_old", "linear": BENCH / "golden" / a.short / "linear_old", "own": tmp / "taken"}
    for name, first, then in (("waits", "nearest", "linear"), ("begins", "nearest", "own"), ("works", None, "own")):
        place, new = tmp / name / "out.zarr", tmp / name / "theirs"
        shutil.copytree(others[then] / "out.zarr", new)
        theirs = tree(f"{name}/theirs")
        if first:
            shutil.copytree(others[first] / "out.zarr", place)
        lock = hold(jobs / "queue.lock") if name == "waits" else None
        run, end = start(a.long, name, "--overwrite", *slow), time.monotonic() + 60
        while not (lock or any(place.parent.glob("*.snowmappy-new-*")) and first or saved(name) and not first) and time.monotonic() < end:
            time.sleep(0.001)
        move(place, tmp / name / "before")
        move(new, place)
        if lock:
            release(lock)
        s = wait(run, ended)
        # in the instant between the two moves nothing is there: the run may have looked then
        said = "Another result was saved" in (s.get("error") or "") or name != "waits" and "is no longer there" in (s.get("error") or "")
        problems += [] if s["state"] == "failed" and said and tree(f"{name}/out.zarr") == theirs else [f"another result saved while a run {name}: {s['state']} {s.get('error')}, that result {'kept' if tree(f'{name}/out.zarr') == theirs else 'changed'}"]
        others[name] = run
    step("a result belongs to one run", problems or judged(a.short, "shared") + judged(a.short, "plain") + judged(a.short, "taken"))

    # 7. results that are gone, and damaged records
    problems, partly = [], lambda s: s.get("written", 0) > 0 or ended(s)
    finished = lambda s: s["state"] in ("done", "failed")
    gone = start(a.long, "gone", *slow)
    wait(gone, partly)
    move(tmp / "gone" / "out.zarr", tmp / "gone" / "elsewhere")
    s = wait(gone, ended)
    problems += [] if s["state"] == "failed" and "is no longer there" in s["error"] else [f"its result moved during the run: {s['state']} {s.get('error')}"]
    half, store = start(a.long, "half", *slow), tmp / "half" / "out.zarr"
    wait(half, partly)
    call("cancel", half)
    wait(half, ended)
    for part, words in [(store, "no longer at"), (store / "n_filled_spatial", "missing or damaged")]:
        move(part, tmp / "half" / "away")
        call("resume", half)
        s = wait(half, finished)
        problems += [] if s["state"] == "failed" and words in s["error"] and not part.exists() else [f"resumed without {part.name}: {s['state']} {s.get('error')}"]
        shutil.rmtree(part, ignore_errors=True)
        move(tmp / "half" / "away", part)
    (jobs / half / "status.json").write_bytes(bytes(300))
    s = status(half)
    problems += [] if s["state"] == "interrupted" and 0 < s["written"] < s["days_out"] else [f"a damaged record: {s}"]
    call("resume", half)
    s = wait(half, finished)
    problems += judged(a.long, "half") if s["state"] == "done" else [f"resumed at last: {s['state']} {s.get('error')}"]
    empty = jobs / "20200101-000000-000"
    empty.mkdir()
    (empty / "job.json").write_text("{}")
    (empty / "status.json").write_text('{"state": "done"}')
    code, answer = call("status", empty.name)
    problems += [] if code != 0 and "no job" in answer else [f"a record without a request: {answer}"]
    held = None
    if os.name == "nt":  # elsewhere a file that is open can be renamed and deleted
        kept = tree("plain")
        with open(max(p for p in (tmp / "plain" / "out.zarr").rglob("*") if p.is_file()), "rb"):
            held = start(a.short, "plain", "--overwrite")
            s = wait(held, ended)
        problems += [] if s["state"] == "failed" and "cannot be replaced" in s["error"] and tree("plain") == kept else [f"a result open elsewhere: {s['state']} {s.get('error')}, {'kept' if tree('plain') == kept else 'changed'}"]
    # a run that took the place of a result and was stopped: the table of that result went with it
    table = tmp / "shared" / "out_pixel_counters.csv"
    problems += [] if table.is_file() else ["no table of counters beside a result"]
    taker = start(a.long, "shared", "--overwrite", *slow)
    wait(taker, partly)
    call("cancel", taker)
    s = wait(taker, ended)
    problems += [] if s["state"] == "cancelled" and not table.exists() else [f"the table of a result that was replaced: {s['state']}, {'still there' if table.exists() else 'gone'}"]
    call("resume", taker)
    s = wait(taker, finished)
    problems += judged(a.long, "shared") if s["state"] == "done" else [f"the run that took its place, resumed: {s['state']} {s.get('error')}"]
    # a run that replaces a result and fails before its first days are saved: that result stays
    kept, bad = tree("plain"), tmp / "bad inputs"
    shutil.copytree(BENCH / "fixtures" / a.short, bad)
    for chunk in (bad / "MOD.zarr" / "NDSI_Snow_Cover" / "c").rglob("*"):
        if chunk.is_file():
            chunk.write_bytes(b"not a chunk")
    code, answer = call("start", "--from-cached", str(bad), "--out", str(tmp / "plain"), "--overwrite")
    assert code == 0, answer
    s = wait(broken := json.loads(answer)["id"], ended)
    problems += [] if s["state"] == "failed" and str(bad) in s["error"] and "may be damaged" in s["error"] else [f"damaged inputs: {s['state']} {s.get('error')}"]
    problems += [] if tree("plain") == kept else ["a run that failed at its start changed the result it was to replace"]
    # killed while it took the place of that result: it had moved it aside
    move(tmp / "plain" / "out.zarr", tmp / "plain" / "out.zarr.snowmappy-old-1")
    call("resume", broken)
    s = wait(broken, finished)
    problems += [] if s["state"] == "failed" and tree("plain") == kept else [f"a result moved aside by a killed run: {s['state']} {s.get('error')}, {sorted(p.name for p in (tmp / 'plain').iterdir())}"]
    # a new run asked for there: the result moved aside is back first, and one that had given way goes
    for leave in (move, shutil.copytree):
        leave(tmp / "plain" / "out.zarr", tmp / "plain" / "out.zarr.snowmappy-old-1")
        code, answer = call("start", "--from-cached", str(BENCH / "fixtures" / a.short), "--out", str(tmp / "plain"))
        problems += [] if code != 0 and " exists" in answer and tree("plain") == kept else [f"what a killed run left there ({leave.__name__}): {answer}, {sorted(p.name for p in (tmp / 'plain').iterdir())}"]
    step("results that are gone, damaged records", problems, "its run went on from the days that were there")

    # 8. the list
    listed = json.loads(call("list")[1])
    ids = [j["id"] for j in listed]
    others = dict.fromkeys([late, stale, asked, older, gone, broken, others["waits"], others["begins"], others["works"]] + [held] * bool(held), "failed") | {unbegun: "cancelled"}
    problems = [] if len(ids) == 24 + len(others) and ids == sorted(ids, reverse=True) else [f"list: {ids}"]
    problems += [] if all(j["state"] == others.get(j["id"], "done") and j["request"]["out_dir"] for j in listed) else ["a listed job has another state than it ended with, or no request"]
    step("list", problems, f"{len(ids)} jobs")
finally:
    shutil.rmtree(tmp, ignore_errors=True)

sys.exit(0 if all(results) and len(results) == 8 else 1)

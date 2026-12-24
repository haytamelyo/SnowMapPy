"""Check runs kept up to date (`follow`) through the job runner's command line.

  python bench/follow_check.py [--fixture synth256_480]

A copy of a cached fixture in a temporary folder is cut to its first days (the `shape` of its
arrays with a time dimension; the chunks stay), a follow run is started on it, then the copy is
grown and `check` run, as when Earth Engine has new days. Checked:
  1. the first run, then updates across a 32-day block, from a length that is a multiple of 32,
     of one day, and of none (no update, no line); each result holds, byte for byte (data files
     and counters CSV), what a fresh follow run of the same days holds;
  2. an update cancelled before it begins leaves the result as it was, twice; one stopped after it
     has begun goes on until the days the result held are there again; the next check finishes it;
  3. a paused run is not updated by `check`; `resume` switches it on and updates it;
  4. a missing result fails its update without a new download, and is not tried again while
     missing; put back, it is not tried again
     until the source has new days; resumed, it counts from the last complete result and clears
     the error of an earlier check; an update goes on from what one killed while it gave the
     counters their new length has left; one that cannot write a data file leaves the whole result
     as it was, and is made once resumed (on Windows, once a program that was reading the file has
     closed it, at the next check);
  5. grown to the whole fixture, the run passes both output checks and keeps its id and creation date;
     a run with `until` stops on that day and reads finished; a result that does not match its
     run is left untouched;
  6. at every step, updates.jsonl and the `follow` summary of the status; and another run may
     not write into a result kept up to date;
  7. a store of fractional snow cover saved from the first run (`fsc --job`) grows with it,
     across a block too, equal byte for byte to a fresh `fsc` of the grown result and bit for
     bit to numpy; a recorded store that was deleted is dropped from fsc.json, one that can no
     longer be written is said in `fsc_error` while the run stays done, and the error goes once
     that store is gone; `fsc --job` is refused while the run waits to add days;
  8. refused with saved inputs: until without follow, until before the first output day, end
     with follow, a day its month does not have;
  9. a run that is not kept up to date is not resumed onto a result kept up to date, which stays
     untouched;
 10. a run whose until + 2 has no Terra image reads finished once checked, and is not started again;
 11. an input day changed after it was used (an image Earth Engine adds late) is taken in by the
     next update (its last stored days are computed again): the result equals a fresh run;
 12. a run started with relative paths grows when `check` runs from another folder; a store of
     fractional snow cover on a drive that is not there stays in fsc.json, said not reachable;
 13. an update started while a store of fractional snow cover is saved waits for it, then runs;
 14. a stopped run that is not kept up to date goes on with the days it began, although its source
     has more by now and SnowMapPy a newer version;
 15. a run kept up to date that replaces a result, stopped before it began, leaves that result as
     it was, and replaces it once resumed.
Exit 0 only if everything passes.
"""
import argparse
import ctypes
import datetime
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import numpy as np
import zarr

import check_metadata
import compare_outputs
from locks import hold, release

BENCH = Path(__file__).resolve().parent
ap = argparse.ArgumentParser()
ap.add_argument("--fixture", default="synth256_480", help="a cached fixture with a nearest_old golden")
ap.add_argument("--bin", default=str(BENCH.parent / "target/release/snowmappy-job"))
a = ap.parse_args()
a.bin = str(Path(a.bin).resolve())  # Windows starts a program from a full path only
tmp = Path(tempfile.mkdtemp(prefix="snowfollow-"))
jobs, fresh_jobs, inp, out = tmp / "jobs", tmp / "fresh-jobs", tmp / "input", tmp / "out"


def call(folder: Path, *args: str, cwd: Path | None = None) -> tuple[int, str]:
    done = subprocess.run([a.bin, *args, "--jobs", str(folder)], capture_output=True, text=True, cwd=cwd)
    return done.returncode, (done.stdout if done.returncode == 0 else done.stderr).strip()


def ok(folder: Path, *args: str, cwd: Path | None = None):
    code, answer = call(folder, *args, cwd=cwd)
    assert code == 0, f"{args[0]}: {answer}"
    return json.loads(answer)


def wait(folder: Path, job: str, seconds: float = 300) -> dict:
    end = time.monotonic() + seconds
    while (s := ok(folder, "status", job))["state"] not in ("done", "failed", "cancelled", "interrupted"):
        assert time.monotonic() < end, f"job {job} still {s['state']} after {seconds} s"
        time.sleep(0.05)
    return s


def tree(folder: Path, skip: str = "") -> dict:
    """Hashes of the files under a folder, but those named `skip`."""
    return {p.relative_to(folder).as_posix(): hashlib.sha256(p.read_bytes()).hexdigest() for p in folder.rglob("*") if p.is_file() and p.name != skip}


def data(folder: Path, name: str) -> dict:
    """A result's data files (all but its zarr.json files) and its counters CSV."""
    files = tree(folder / f"{name}.zarr", "zarr.json")
    files["csv"] = hashlib.sha256((folder / f"{name}_pixel_counters.csv").read_bytes()).hexdigest()
    return files


def as_fsc(values, snow: dict):
    """Fractional snow cover in percent, as float32 (as in export_check.py): from the threshold up and above 0, a line of NDSI kept in 0 to 1; else 0."""
    ndsi = values.astype("float64") / 100
    f = np.where((ndsi > 0) & (ndsi >= snow["threshold"]), np.clip(snow["intercept"] + snow["slope"] * ndsi, 0, 1), 0.0)
    return np.where(np.isnan(ndsi), np.nan, f * 100).astype("float32")


def same_bits(got, want) -> bool:
    return got.dtype == np.float32 and np.array_equal(got, want, equal_nan=True) and np.array_equal(np.signbit(got), np.signbit(want))


results = []


def step(name: str, problems: list, note: str = "") -> None:
    results.append(not problems)
    print(f"{name}: {'FAIL ' + '; '.join(map(str, problems[:3])) if problems else 'PASS' + (' (' + note + ')' if note else '')}", flush=True)


try:
    shutil.copytree(BENCH / "fixtures" / a.fixture, inp)
    units = zarr.open_group(str(inp / "MOD.zarr"), mode="r")["time"].attrs["units"]
    assert units.startswith("days since "), units
    base = datetime.date.fromisoformat(units.split("since ")[1][:10])
    steps = {store: zarr.open_group(str(store), mode="r")["time"][:] for store in inp.glob("*.zarr") if (store / "time").is_dir()}
    terra = steps[inp / "MOD.zarr"]
    # the zarr.json of every array with a time dimension, as in the fixture
    cut = {}
    for meta in inp.glob("*.zarr/*/zarr.json"):
        dims = json.loads(meta.read_text()).get("dimension_names") or []
        if "time" in dims:
            cut[meta] = (meta.read_text(), dims.index("time"))

    def grow(n: int | None = None) -> None:
        """Let the input hold the fixture's days before day n (all of them without n)."""
        for meta, (text, axis) in cut.items():
            if n is not None:
                m = json.loads(text)
                m["shape"][axis] = int((steps[meta.parent.parent] < n).sum())
                text = json.dumps(m, indent=2)
            meta.write_text(text, newline="\n")

    def last(n: int | None = None) -> int:
        """The last output day of the input holding the days before day n: 2 before its last Terra day."""
        return int(terra[terra < n].max() if n is not None else terra.max()) - 2

    def day(i: int) -> str:
        return (base + datetime.timedelta(days=int(i))).isoformat()

    first = int(terra[0]) + 3  # the first output day

    def same_as_fresh(n: int | None, result: Path = out / "M") -> list:
        """Problems if the result in `result` (M's) is not, byte for byte, a fresh follow run of the input as it is."""
        tag = f"{result.name}{n}"
        job = ok(fresh_jobs, "start", "--from-cached", str(inp), "--out", str(tmp / "fresh"), "--name", tag, "--follow")["id"]
        s = wait(fresh_jobs, job)
        if s["state"] != "done":
            return [f"fresh run {s['state']}: {s.get('error')}"]
        mine, theirs = data(result, "out"), data(tmp / "fresh", tag)
        return [] if mine == theirs else [f"files differ from a fresh run: {sorted(k for k in mine.keys() | theirs.keys() if mine.get(k) != theirs.get(k))}"]

    lines = []  # the update lines M should have, without their time
    held = None  # the last output day of M's last complete result

    def updated(s: dict, n: int | None) -> list:
        """Problems in M's status after a complete run on the days before day n."""
        global held
        if held is not None and last(n) > held:
            lines.append({"first": day(held + 1), "last": day(last(n)), "days": last(n) - held})
        held = last(n)
        p = [] if s["state"] == "done" else [f"{s['state']}: {s.get('error')}"]
        want = (day(first), day(held))
        p += [] if (s.get("first_day"), s.get("last_day")) == want else [f"days {s.get('first_day')} to {s.get('last_day')}, not {want}"]
        path, f = jobs / M / "updates.jsonl", s["follow"]
        got = [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []
        p += [] if [{k: g[k] for k in ("first", "last", "days")} for g in got] == lines else [f"updates.jsonl: {got}"]
        newest = {k: f["last"][k] for k in ("first", "last", "days")} if "last" in f else None
        p += [] if f["active"] and f["on"] and f["updates"] == f["unseen"] == len(lines) and newest == (lines or [None])[-1] else [f"follow: {f}"]
        return p

    def checked(n: int | None) -> list:
        c = json.loads((jobs / M / "checked").read_text())
        return [] if c.get("latest") == day(last(n) + 2) and "error" not in c else [f"checked: {c}"]

    def grown(n: int) -> list:
        """Grow the input to the days before day n and check: M is updated."""
        grow(n)
        answer = ok(jobs, "check")
        p = [] if answer == {"started": [M], "error": None} else [f"check: {answer}"]
        return p + updated(wait(jobs, M), n) + checked(n) + same_as_fresh(n)

    def size(i: int) -> int:
        return i - first + 1

    # 1. the first run
    grow(50)
    # few threads: an update looks at the cancel marker before it ends its first block
    M = ok(jobs, "start", "--from-cached", str(inp), "--out", str(out / "M"), "--follow", "--threads", "2")["id"]
    p = updated(wait(jobs, M), 50) + same_as_fresh(50)
    attrs0 = json.loads((out / "M" / "out.zarr" / "zarr.json").read_text())["attributes"]
    code, answer = call(jobs, "start", "--from-cached", str(inp), "--out", str(out / "M"), "--overwrite")
    p += [] if code != 0 and "kept up to date by the run" in answer else [f"another run may write into the result: {answer}"]
    step("first run", p, f"{size(held)} days")
    # stores of fractional snow cover recorded with the run: A grows with it, B is made another
    # result's (so it cannot be written), C is deleted
    snow, result = {"threshold": 0.2, "intercept": 0.25, "slope": 0.89}, out / "M" / "out.zarr"
    A, B, C = (tmp / "fsc" / f"{x}.zarr" for x in "ABC")
    recorded = [ok(jobs, "fsc", json.dumps(snow), str(store), "--job", M)["grows_with_run"] for store in (A, B, C)]
    fsc_id = json.loads((A / "zarr.json").read_text())["attributes"]["id"]
    root = json.loads((B / "zarr.json").read_text())
    root["attributes"]["snowmappy_source_id"] = "another result"
    (B / "zarr.json").write_text(json.dumps(root, indent=2), newline="\n")
    shutil.rmtree(C)

    # 2. updates: across a block, from a multiple of 32 days, of one day, of none
    for n, name in [(101, "update across a block"), (155, "update from a multiple of 32 days"), (156, "update of one day")]:
        old = size(held)
        step(name, grown(n), f"{old} to {size(last(n))} days")
    answer = ok(jobs, "check")
    s = ok(jobs, "status", M)
    step("nothing new", ([] if answer == {"started": [], "error": None} else [f"check: {answer}"]) + updated(s, 156) + checked(156))

    # 7. the stores of fractional snow cover after those updates
    fresh = tmp / "fsc" / "fresh.zarr"
    ok(jobs, "fsc", str(result), json.dumps(snow), str(fresh))
    got = zarr.open_group(str(A), mode="r")["fractional_snow_cover"][:]
    p = [] if recorded == [True] * 3 and tree(A, "zarr.json") == tree(fresh, "zarr.json") else [f"recorded {recorded}; A differs from a fresh fsc of the result"]
    p += [] if same_bits(got, as_fsc(zarr.open_group(str(result), mode="r")["NDSI_Snow_Cover"][:], snow)) and len(got) == size(held) else ["A differs from numpy"]
    p += [] if json.loads((A / "zarr.json").read_text())["attributes"]["id"] == fsc_id else ["A was made again, not continued"]
    entries = [Path(e["out"]).name for e in json.loads((jobs / M / "fsc.json").read_text())]
    error = s["follow"].get("fsc_error") or ""
    p += [] if entries == ["A.zarr", "B.zarr"] and s["state"] == "done" and "B.zarr" in error and "A.zarr" not in error else [f"fsc.json {entries}, fsc_error {error!r}"]
    shutil.rmtree(B)  # dropped at the next update, which clears the error
    step("FSC store grown with the run", p, f"{len(got)} days after 3 updates")

    # 3. an update cancelled before it begins, twice: the result stays as it was; then checked again
    grow(201)
    untouched, p = tree(out / "M"), []
    for attempt in (1, 2):
        lock = hold(jobs / "queue.lock")  # the worker waits in the queue...
        answer = ok(jobs, "check")
        if attempt == 1:
            code, said = call(jobs, "fsc", json.dumps(snow), str(tmp / "fsc" / "refused.zarr"), "--job", M)
            p += [] if code != 0 and "adding days" in said and not (tmp / "fsc" / "refused.zarr").exists() else [f"fsc --job while queued: {said}"]
        release(lock)
        (jobs / M / "cancel").touch()  # ...and finds this when it begins
        s = wait(jobs, M)
        p += [] if answer["started"] == [M] and s["state"] == "cancelled" and s.get("last_day") == day(held) else [f"after cancel {attempt}: {answer} {s['state']} {s.get('last_day')}"]
        p += [] if tree(out / "M") == untouched else [f"cancel {attempt} changed the result"]
    answer = ok(jobs, "check")
    p += [] if answer["started"] == [M] else [f"check: {answer}"]
    p += updated(wait(jobs, M), 201) + checked(201) + same_as_fresh(201)
    step("update cancelled before it begins", p, f"untouched, then {size(held)} days")

    # 13. a store of fractional snow cover is being saved from the result: the update waits for it
    grow(210)
    lock = hold(jobs / M / "saving")
    answer = ok(jobs, "check")
    time.sleep(3)  # longer than a worker waits for its own lock
    s = ok(jobs, "status", M)
    p = [] if answer["started"] == [M] and s["state"] == "queued" else [f"while the store is saved: {answer} {s['state']} {s.get('error')}"]
    release(lock)
    p += updated(wait(jobs, M), 210) + checked(210) + same_as_fresh(210)
    step("an update waits for a store being saved", p)

    # 4. paused, then resumed
    s = ok(jobs, "cancel", M)
    p = [] if s["state"] == "done" and not s["follow"]["on"] and not s["follow"]["active"] else [f"pause: {s['state']} {s['follow']}"]
    grow(230)
    answer = ok(jobs, "check")
    p += [] if answer["started"] == [] and ok(jobs, "status", M)["state"] == "done" else [f"a paused run was updated: {answer}"]
    ok(jobs, "resume", M)
    p += updated(wait(jobs, M), 230) + checked(230) + same_as_fresh(230)
    step("paused, then resumed", p)

    # 4b. a data file that may not be written, or that another program reads, as while Explorer copies it
    file = result / "NDSI_Snow_Cover" / "c" / "0" / "0" / "0"

    def refused(n: int, words: str) -> list:
        """Grow the input to the days before day n and check: the update fails and changes nothing."""
        grow(n)
        untouched = tree(out / "M")
        answer, s = ok(jobs, "check"), wait(jobs, M)
        fine = answer["started"] == [M] and s["state"] == "failed" and words in (s.get("error") or "") and s["last_day"] == day(held)
        return ([] if fine else [f"a file that cannot be written: {answer} {s['state']} {s.get('error')}"]) + ([] if tree(out / "M") == untouched else ["the result was changed"])

    file.chmod(0o444)
    p = refused(240, "may write there")
    file.chmod(0o644)
    ok(jobs, "resume", M)
    p += updated(wait(jobs, M), 240) + checked(240) + same_as_fresh(240)
    if os.name == "nt":
        reader = ctypes.WinDLL("kernel32").CreateFileW(str(file), 0x80000000, 1, None, 3, 0, None)  # others may read it only
        p += refused(250, "another program is using")
        ctypes.WinDLL("kernel32").CloseHandle(reader)
        p += grown(250)
    step("an update that cannot write a file", p, f"untouched, then {size(held)} days")

    # 5. the result moved away: the update fails, and is not tried again until a new day
    (out / "M" / "out.zarr").rename(out / "M" / "away.zarr")
    grow(260)
    answer = ok(jobs, "check")
    s = wait(jobs, M)
    p = [] if answer["started"] == [M] and s["state"] == "failed" and "no longer at" in (s.get("error") or "") else [f"missing result: {answer} {s['state']} {s.get('error')}"]
    p += [] if not (out / "M" / "out.zarr").exists() else ["a new result was made"]
    p += [] if s.get("last_day") == day(held) and s["follow"]["updates"] == len(lines) else [f"after the failure: {s.get('last_day')} {s['follow']}"]
    answer = ok(jobs, "check")
    p += [] if answer["started"] == [] else [f"tried again, still missing, with no new day: {answer}"]
    (out / "M" / "away.zarr").rename(out / "M" / "out.zarr")
    answer = ok(jobs, "check")
    p += [] if answer["started"] == [] else [f"tried again with no new day: {answer}"]
    step("missing result", p)
    # resumed by hand: the run reached its source, so the error of a check before it goes
    c = jobs / M / "checked"
    c.write_text(json.dumps({**json.loads(c.read_text()), "error": {"kind": "other", "message": "stale", "at": 0}}))
    ok(jobs, "resume", M)
    step("failed update resumed", updated(wait(jobs, M), 260) + checked(260) + same_as_fresh(260), f"{lines[-1]['days']} days")
    # an update killed while it gave the counters their new length: one of them has it, without the values
    counter = result / "n_filled_spatial" / "zarr.json"
    array = json.loads(counter.read_text())
    array["shape"] = array["chunk_grid"]["configuration"]["chunk_shape"] = [size(last(300))]
    counter.write_text(json.dumps(array, indent=2), newline="\n")
    step("update after a resumed one, and after one killed on the way", grown(300), f"{lines[-1]['days']} days")

    # 3b. an update stopped once it has begun: it has cut the result back to whole blocks by then,
    # and stops only when the days the result held are there again
    grow(390)
    before, root = size(held), out / "M" / "out.zarr" / "zarr.json"
    with open(root, "rb"):  # on Windows the update waits here to replace this file (2 s at most)
        answer = ok(jobs, "check")
        end = time.monotonic() + 60
        while not root.with_name("zarr.tmp").exists() and ok(jobs, "status", M)["state"] in ("queued", "computing") and time.monotonic() < end:
            time.sleep(0.002)
        (jobs / M / "cancel").touch()
    s = wait(jobs, M)
    now = json.loads(root.read_text())["attributes"].get("snowmappy_days_written", s["written"])
    p = [] if answer["started"] == [M] and s["state"] in ("cancelled", "done") and now >= before else [f"stopped on the way: {answer} {s['state']}, {now} days left of {before}"]
    if s["state"] == "cancelled":
        answer = ok(jobs, "check")
        p += [] if answer["started"] == [M] else [f"check: {answer}"]
        s = wait(jobs, M)
    p += updated(s, 390) + checked(390) + same_as_fresh(390)
    step("update stopped once it has begun", p, f"{now} days at the stop, {before} before it, {size(held)} in the end")

    # 6. a run with until, a result that does not match, then the whole fixture
    until = 420
    U = ok(jobs, "start", "--from-cached", str(inp), "--out", str(out / "U"), "--follow", "--until", day(until))["id"]
    X = ok(jobs, "start", "--from-cached", str(inp), "--out", str(out / "X"), "--follow")["id"]
    p = [f"{job}: {s['state']}" for job in (U, X) if (s := wait(jobs, job))["state"] != "done"]
    root = out / "X" / "out.zarr" / "zarr.json"
    meta = json.loads(root.read_text())
    meta["attributes"]["snowmappy_roi_sha256"] = "0" * 64
    root.write_text(json.dumps(meta, indent=2), newline="\n")
    untouched = tree(out / "X")
    grow()
    answer = ok(jobs, "check")
    p += [] if sorted(answer["started"]) == sorted([M, U, X]) else [f"check: {answer}"]
    s, su, sx = (wait(jobs, job) for job in (M, U, X))
    p += updated(s, None) + checked(None) + same_as_fresh(None)
    p += compare_outputs.compare(BENCH / "golden" / a.fixture / "nearest_old", out / "M")
    p += check_metadata.check(*check_metadata.read(out / "M" / "out.zarr"))
    attrs = json.loads((out / "M" / "out.zarr" / "zarr.json").read_text())["attributes"]
    keeps = [attrs.get(k) == attrs0[k] for k in ("id", "date_created")] + [attrs["history"].startswith(attrs0["history"] + "\n"), "date_modified" in attrs]
    p += [] if all(keeps) else [f"id, date_created, history, date_modified: {keeps}"]
    got = zarr.open_group(str(A), mode="r")["fractional_snow_cover"][:]
    entries = [Path(e["out"]).name for e in json.loads((jobs / M / "fsc.json").read_text())]
    p += [] if same_bits(got, as_fsc(zarr.open_group(str(result), mode="r")["NDSI_Snow_Cover"][:], snow)) and entries == ["A.zarr"] and "fsc_error" not in s["follow"] else [f"FSC: {entries} {s['follow'].get('fsc_error')}"]
    step("whole fixture", p, f"{size(held)} days, {len(lines)} updates, history of {len(attrs['history'].splitlines())} lines")
    p = [] if su["state"] == "done" and su.get("last_day") == day(until) and su["follow"]["finished"] and not su["follow"]["active"] else [f"until: {su['state']} {su.get('last_day')} {su['follow']}"]
    step("until", p, f"stopped on {su.get('last_day')}")
    p = [] if sx["state"] == "failed" and "does not match" in (sx.get("error") or "") and tree(out / "X") == untouched else [f"{sx['state']}: {sx.get('error')}"]
    answer = ok(jobs, "check")
    p += [] if answer["started"] == [] else [f"check after the end: {answer}"]
    step("a result that does not match", p)

    # 8. refused with saved inputs, and nothing made
    refused_jobs = tmp / "refused-jobs"
    refusals = {
        "until without follow": (["--until", day(first + 10)], "goes with follow"),
        "until before the first day": (["--follow", "--until", day(first - 1)], "before the first day"),
        "end with follow": (["--follow", "--end", day(first + 10)], "has no end"),
        "a day its month does not have": (["--follow", "--until", f"{base.year + 1}-02-30"], "must be a date"),
    }
    p = []
    for what, (args, words) in refusals.items():
        code, answer = call(refused_jobs, "start", "--from-cached", str(inp), "--out", str(out / "no"), *args)
        p += [] if code != 0 and words in answer else [f"{what}: {answer}"]
    p += [] if not any(refused_jobs.iterdir()) and not (out / "no").exists() else ["something was made"]
    step("refusals", p, f"{len(refusals)} refused")

    # 9. a run that is not kept up to date, failed, then resumed onto the result of one that is
    old_jobs = tmp / "old-jobs"
    J = ok(old_jobs, "start", "--from-cached", str(inp), "--out", str(out / "R"))["id"]
    p = [] if wait(old_jobs, J)["state"] == "done" else ["the old run did not finish"]
    failed = json.loads((old_jobs / J / "status.json").read_text()) | {"state": "failed"}
    (old_jobs / J / "status.json").write_text(json.dumps(failed), newline="\n")
    F = ok(old_jobs, "start", "--from-cached", str(inp), "--out", str(out / "R"), "--follow", "--overwrite")["id"]
    p += [] if wait(old_jobs, F)["state"] == "done" else ["the run kept up to date did not finish"]
    untouched = tree(out / "R")
    code, answer = call(old_jobs, "resume", J)
    p += [] if code != 0 and "kept up to date by the run" in answer and tree(out / "R") == untouched else [f"resumed: {answer}"]
    step("an old run resumed onto a result kept up to date", p)

    # 10. until + 2 has no Terra image: the run ends the day before until, and reads finished
    # once a check saw its source past until
    gap = next(int(d) for d in sorted(set(range(int(terra[0]), int(terra[-1]))) - set(terra.tolist())) if d - 2 >= first)
    gap_jobs = tmp / "gap-jobs"
    G = ok(gap_jobs, "start", "--from-cached", str(inp), "--out", str(out / "G"), "--follow", "--until", day(gap - 2))["id"]
    s = wait(gap_jobs, G)
    p = [] if s["state"] == "done" and s.get("last_day") == day(int(terra[terra < gap].max()) - 2) and not s["follow"]["finished"] else [f"first run: {s['state']} {s.get('last_day')} {s['follow']}"]
    answer = ok(gap_jobs, "check")
    s = wait(gap_jobs, G)
    p += [] if answer["started"] == [G] and s["state"] == "done" and s["follow"]["finished"] and not s["follow"]["active"] else [f"check: {answer} {s['state']} {s['follow']}"]
    answer = ok(gap_jobs, "check")
    p += [] if answer["started"] == [] else [f"started again: {answer}"]
    step("until on the day before a day with no Terra image", p, f"until {day(gap - 2)}, last day {s.get('last_day')}")

    # 11. an input day changed after it was used, inside the last 8 days stored
    grow(101)
    late_jobs = tmp / "late-jobs"
    Q = ok(late_jobs, "start", "--from-cached", str(inp), "--out", str(out / "Q"), "--follow")["id"]
    p = [] if wait(late_jobs, Q)["state"] == "done" else ["the first run did not finish"]
    changed = int(terra[terra <= last(101)].max())  # an input day whose output day is stored
    meta = inp / "MOD.zarr" / "NDSI_Snow_Cover" / "zarr.json"
    grow()  # the whole array while one of its chunks is written again
    values = zarr.open_array(str(meta.parent), mode="r+")
    at = tuple(int(np.searchsorted(terra, changed)) if axis == cut[meta][1] else slice(None) for axis in range(3))
    v = values[at]
    values[at] = np.where(v <= 100, 100 - v, v)
    grow(155)
    answer = ok(late_jobs, "check")
    s = wait(late_jobs, Q)
    p += [] if answer["started"] == [Q] and s["state"] == "done" else [f"check: {answer} {s['state']} {s.get('error')}"]
    step("an input day changed late", p + same_as_fresh(155, out / "Q"), f"{day(changed)}, {last(101) - changed} days before the last stored day")

    # 12. relative paths, checked from another folder; an FSC store on a drive that is not there
    rel_jobs, elsewhere = tmp / "rel-jobs", tmp / "elsewhere"
    elsewhere.mkdir()
    Rel = ok(rel_jobs, "start", "--from-cached", inp.name, "--out", "rel", "--follow", cwd=tmp)["id"]
    s = wait(rel_jobs, Rel)
    p = [] if s["state"] == "done" and s.get("last_day") == day(last(155)) else [f"first run: {s['state']} {s.get('error')}"]
    away = next(f"{c}:\\" for c in "ZYXWVUTSRQPONMLKJIHG" if not os.path.exists(f"{c}:\\")) + "snow\\away.zarr"
    (rel_jobs / Rel / "fsc.json").write_text(json.dumps([{"out": away, "snow": snow}]), newline="\n")
    grow()
    answer = ok(rel_jobs, "check", cwd=elsewhere)
    s = wait(rel_jobs, Rel)
    p += [] if answer["started"] == [Rel] and s["state"] == "done" and s.get("last_day") == day(last(None)) else [f"check: {answer} {s['state']} {s.get('error')} {s['follow'].get('checked')}"]
    step("relative paths, checked from another folder", p, f"{size(last(155))} to {size(last(None))} days")
    entries = [e["out"] for e in json.loads((rel_jobs / Rel / "fsc.json").read_text())]
    error = s["follow"].get("fsc_error")
    step("FSC store on a drive that is not there", [] if entries == [away] and error == f"{away}: not reachable" else [f"fsc.json {entries}, fsc_error {error!r}"], away)

    # 14. a stopped run (not kept up to date) whose source got more days, resumed by a newer version
    grow(400)
    own_jobs = tmp / "own-jobs"
    J = ok(own_jobs, "start", "--from-cached", str(inp), "--out", str(out / "whole"))["id"]
    p = [] if wait(own_jobs, J)["state"] == "done" else ["the uninterrupted run did not finish"]
    J = ok(own_jobs, "start", "--from-cached", str(inp), "--out", str(out / "own"), "--threads", "1")["id"]
    while (s := ok(own_jobs, "status", J))["state"] in ("queued", "computing") and not s.get("written"):
        time.sleep(0.01)
    ok(own_jobs, "cancel", J)
    s = wait(own_jobs, J)
    part, root = s.get("written", 0), out / "own" / "out.zarr" / "zarr.json"
    p += [] if s["state"] == "cancelled" and 0 < part < s["days_out"] else [f"not stopped on the way: {s['state']}, {part} of {s.get('days_out')}"]
    meta = json.loads(root.read_text())
    meta["attributes"]["product_version"] = meta["attributes"]["snowmappy_version"] = "0.9.9"
    root.write_text(json.dumps(meta, indent=2), newline="\n")
    grow(401)
    ok(own_jobs, "resume", J)
    s = wait(own_jobs, J)
    p += [] if s["state"] == "done" and json.loads(root.read_text())["attributes"]["id"] == meta["attributes"]["id"] else [f"resumed: {s['state']} {s.get('error')}; the same store: {json.loads(root.read_text())['attributes']['id'] == meta['attributes']['id']}"]
    p += [] if data(out / "own", "out") == data(out / "whole", "out") else ["not the result of an uninterrupted run"]
    step("a stopped run goes on with its own days", p, f"stopped at {part} of {s.get('days_out')} days")

    # 15. a run kept up to date that replaces a result, stopped before it began, then resumed
    untouched = tree(out / "whole")
    lock = hold(own_jobs / "queue.lock")
    J = ok(own_jobs, "start", "--from-cached", str(inp), "--out", str(out / "whole"), "--follow", "--overwrite")["id"]
    (own_jobs / J / "cancel").touch()
    release(lock)
    s = wait(own_jobs, J)
    p = [] if s["state"] == "cancelled" and tree(out / "whole") == untouched else [f"stopped before it began: {s['state']}, the result there {'kept' if tree(out / 'whole') == untouched else 'changed'}"]
    ok(own_jobs, "resume", J)
    s = wait(own_jobs, J)
    p += [] if s["state"] == "done" and s.get("last_day") == day(last(401)) and json.loads((out / "whole" / "out.zarr" / "zarr.json").read_text())["attributes"]["id"] not in untouched else [f"resumed: {s['state']} {s.get('error')}"]
    step("a run kept up to date that replaces a result", p + same_as_fresh(401, out / "whole"))
finally:
    shutil.rmtree(tmp, ignore_errors=True)

sys.exit(0 if all(results) and len(results) == 25 else 1)

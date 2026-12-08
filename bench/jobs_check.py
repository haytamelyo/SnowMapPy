"""Check the job runner (crates/snowmappy-jobs, program `snowmappy-job`) on cached fixtures.

  .venv/Scripts/python bench/jobs_check.py [--long synth256_1920] [--long-threads 0] [--short synth256]

A job is a folder on disk run by its own worker process. Checked here, through the command line
only (what the desktop app and the MCP server will call):
  1. a job runs to "done" after the command that started it has returned, and its output
     passes both judges;
  2. a cancelled job stops with a readable part, reads "cancelled", and after `resume` ends
     with an output that passes both judges;
  3. a job whose worker is killed reads "interrupted", and resumes the same way;
  4. two jobs started together never compute at the same time, and both end "done";
  5. bad requests are refused with a message, and nothing is started;
  6. `list` gives every job, newest first.
Exit 0 only if everything passes.
"""
import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import check_metadata
import compare_outputs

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
    part = s.get("written", 0)
    problems = [] if s["state"] == "cancelled" and 0 < part < s["days_out"] else [f"after cancel: {s['state']}, {part} of {s.get('days_out')} days"]
    code, answer = call("resume", job)
    problems += [] if code == 0 else [f"resume refused: {answer}"]
    s = wait(job, lambda s: s["state"] == "done" or (ended(s) and s["state"] != "cancelled"))
    problems += [] if s["state"] == "done" else [f"after resume: {s['state']}: {s.get('error')}"]
    step("cancel, then resume", problems or judged(a.long, "cancel"), f"stopped at {part} of {s.get('days_out')} days")

    # 3. kill the worker, then resume
    job = start(a.long, "kill", *slow)
    s = wait(job, lambda s: s.get("written", 0) > 0 or ended(s))
    os.kill(s["pid"], signal.SIGTERM)
    s = wait(job, lambda s: s["state"] != "computing", seconds=30)
    problems = [] if s["state"] == "interrupted" else [f"after the kill: {s['state']}"]
    code, answer = call("resume", job)
    problems += [] if code == 0 else [f"resume refused: {answer}"]
    s = wait(job, lambda s: s["state"] in ("done", "failed", "cancelled"))
    problems += [] if s["state"] == "done" else [f"after resume: {s['state']}: {s.get('error')}"]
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
    before = len(json.loads(call("list")[1]))
    for why, args in [
        ("unknown method", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--method", "spline"]),
        ("projected CRS", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--crs", "EPSG:32629"]),
        ("threads not a number", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--threads", "many"]),
        ("name with a path in it", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--name", "../elsewhere"]),
        ("uint8 with linear", ["--from-cached", fixture, "--out", str(tmp / "bad"), "--method", "linear", "--dtype", "uint8"]),
        ("no input", ["--out", str(tmp / "bad")]),
        ("input without stores", ["--from-cached", str(tmp), "--out", str(tmp / "bad")]),
        ("output exists", ["--from-cached", fixture, "--out", str(tmp / "plain")]),
    ]:
        code, answer = call("start", *args)
        problems += [] if code != 0 and answer else [f"{why}: accepted"]
    problems += [] if len(json.loads(call("list")[1])) == before else ["a refused request left a job behind"]
    code, answer = call("resume", job)
    problems += [] if code != 0 and "done" in answer else ["a finished job was resumed"]
    code, answer = call("status", "..")
    problems += [] if code != 0 else ["a path was taken as a job id"]
    step("bad requests are refused", problems)

    # 6. the list
    listed = json.loads(call("list")[1])
    ids = [j["id"] for j in listed]
    problems = [] if len(ids) == 5 and ids == sorted(ids, reverse=True) else [f"list: {ids}"]
    problems += [] if all(j["state"] == "done" and j["request"]["out_dir"] for j in listed) else ["a listed job is not done, or has no request"]
    step("list", problems, f"{len(ids)} jobs")
finally:
    shutil.rmtree(tmp, ignore_errors=True)

sys.exit(0 if all(results) and len(results) == 6 else 1)

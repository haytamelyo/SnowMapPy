"""Stop the new core part-way, resume it, and check the result against one uninterrupted run.

  python bench/resume_check.py [fixture ...] [--kills 6] [--stop-after 32] [--extra "--chunk 2,2,2"]

For each fixture (default: synth256 and synth_odd), with the default options (nearest_old golden):
  A  one run from start to end
  B  a run that the core stops itself once --stop-after days are stored; the unfinished store
     must open in xarray, hold those days and NaN after them; then it is resumed
  C  a run killed from outside at random moments, --kills times, resumed each time
A, B and C must pass both output checks, and B and C must hold byte for byte the data files of A.
`--extra` is added to every command line of the core (layout, threads). Exit 0 only if all pass.
"""
import argparse
import hashlib
import json
import random
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import numpy as np
import xarray as xr

import check_metadata
from compare_outputs import compare

BENCH = Path(__file__).resolve().parent
ap = argparse.ArgumentParser()
ap.add_argument("fixtures", nargs="*", default=["synth256", "synth_odd"])
ap.add_argument("--kills", type=int, default=6)
ap.add_argument("--stop-after", type=int, default=32)
ap.add_argument("--extra", default="")
ap.add_argument("--bin", default=str(BENCH.parent / "target/release/snowmappy-core"))
a = ap.parse_args()
rng = random.Random(0)


def core(fixture, out, *more, kill_after=None):
    """Run the core; return its exit code, or None if it was killed after `kill_after` seconds."""
    cmd = [a.bin, "run", "--from-fixture", str(BENCH / "fixtures" / fixture), "--out", str(out), *a.extra.split(), *more]
    p = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        return p.wait(timeout=kill_after)
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()
        return None


def data_files(out):
    root = out / "out.zarr" / "NDSI_Snow_Cover"
    return {p.relative_to(root).as_posix(): hashlib.sha256(p.read_bytes()).hexdigest() for p in sorted(root.rglob("*")) if p.is_file()}


def judged(fixture, out):
    """Problems found by the two output checks, and a root still marked as unfinished."""
    found = compare(BENCH / "golden" / fixture / "nearest_old", out) + check_metadata.check(*check_metadata.read(out / "out.zarr"))
    attrs = json.loads((out / "out.zarr" / "zarr.json").read_text())["attributes"]
    return found + [k for k in ("snowmappy_status", "snowmappy_days_written") if k in attrs]


failed = 0
for fixture in a.fixtures:
    tmp = Path(tempfile.mkdtemp(prefix="snowresume-"))
    try:
        A, B, C = tmp / "a", tmp / "b", tmp / "c"
        t = time.perf_counter()
        problems = [f"A: exit {code}" for code in [core(fixture, A)] if code != 0]
        whole = time.perf_counter() - t
        problems += [f"A: {p}" for p in judged(fixture, A)[:1]]
        want = data_files(A)

        # B: stopped by the core, looked at while unfinished, resumed
        if core(fixture, B, "--stop-after", str(a.stop_after)) == 0:
            problems.append("B: --stop-after did not stop the run")
        attrs = json.loads((B / "out.zarr" / "zarr.json").read_text())["attributes"]
        n = attrs.get("snowmappy_days_written")
        if attrs.get("snowmappy_status") != "incomplete" or n != a.stop_after:
            problems.append(f"B: unfinished store says {attrs.get('snowmappy_status')!r}, {n} days")
        else:
            with xr.open_zarr(B / "out.zarr") as part, xr.open_zarr(A / "out.zarr") as full:
                got, ref = part.NDSI_Snow_Cover.values, full.NDSI_Snow_Cover.values
                if got[:n].tobytes() != ref[:n].tobytes() or not np.isnan(got[n:]).all():
                    problems.append("B: unfinished store does not hold exactly its first days")
                if any((part[c].values[:n] != full[c].values[:n]).any() for c in ("n_missing_initial", "n_filled_spatial", "n_filled_temporal")):
                    problems.append("B: counters of the unfinished store differ")
        if core(fixture, B, "--resume") != 0:
            problems.append("B: resume failed")
        problems += [f"B: {p}" for p in judged(fixture, B)[:1]] + ["B: data files differ from A"] * (data_files(B) != want)

        # C: killed at random moments
        landed = 0
        for _ in range(a.kills):
            landed += core(fixture, C, "--resume", kill_after=rng.uniform(0.02, 0.9) * whole) is None
        if core(fixture, C, "--resume") != 0:
            problems.append("C: resume failed")
        problems += [f"C: {p}" for p in judged(fixture, C)[:1]] + ["C: data files differ from A"] * (data_files(C) != want)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    failed += bool(problems)
    print(f"{fixture}: {'FAIL ' + '; '.join(problems) if problems else 'PASS'} "
          f"(one run {whole:.2f} s, {landed}/{a.kills} kills landed mid-run, {len(want)} data files)")
sys.exit(1 if failed else 0)

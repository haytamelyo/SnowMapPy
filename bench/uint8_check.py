"""Check the opt-in uint8 output of the core (`--dtype uint8`, nearest only) against the golden outputs.

  python bench/uint8_check.py [fixture ...] [--lossy synth_edge]

For each fixture (whole-number inputs) x 3 spatial corrections, with `nearest`:
  - opened with plain xarray, the uint8 store must give the golden's values: NaN in the same
    places (255 on disk, masked through `_FillValue`), every other value equal;
  - the counters CSV must be the golden's, byte for byte, and the metadata check must pass;
  - the stored type must be uint8, with `valid_range` in integers, and the size is printed next
    to the float16 output's.
The first fixture is also saved again as the package saves its inputs, divided by a scale factor,
so that a 15 comes back as 15.000001: uint8 must hold the values of the float16 result there too.
It must refuse to run with `linear` or `cubic`, and on the `--lossy` fixture, whose values are
not whole numbers (nothing may be rounded silently). Exit 0 only if everything passes.
"""
import argparse
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import numpy as np
import xarray as xr
import zarr

import check_metadata

BENCH = Path(__file__).resolve().parent
VAR = "NDSI_Snow_Cover"
ap = argparse.ArgumentParser()
ap.add_argument("fixtures", nargs="*", default=["synth_small", "synth_terra", "synth_odd", "synth256"])
ap.add_argument("--lossy", default="synth_edge")
ap.add_argument("--bin", default=str(BENCH.parent / "target/release/snowmappy-core"))
a = ap.parse_args()


def core(fixture: str, out: Path, *more: str) -> subprocess.CompletedProcess:
    cmd = [a.bin, "run", "--from-fixture", str(BENCH / "fixtures" / fixture), "--out", str(out), *more]
    return subprocess.run(cmd, capture_output=True, text=True)


def size(folder: Path) -> int:
    return sum(f.stat().st_size for f in folder.rglob("*") if f.is_file())


failed = 0
for name in a.fixtures:
    tmp, problems, sizes = Path(tempfile.mkdtemp(prefix="snowu8-")), [], [0, 0]
    try:
        for spatial in ("old", "new", "none"):
            tag, golden = f"nearest_{spatial}", BENCH / "golden" / name / f"nearest_{spatial}"
            done = core(name, tmp / tag, "--method", "nearest", "--spatial", spatial, "--dtype", "uint8")
            if done.returncode:
                problems.append(f"{tag}: {done.stderr.strip()[-200:]}")
                continue
            core(name, tmp / f"f16_{tag}", "--method", "nearest", "--spatial", spatial)
            sizes = [sizes[0] + size(tmp / tag / "out.zarr"), sizes[1] + size(tmp / f"f16_{tag}" / "out.zarr")]
            stored = zarr.open_group(str(tmp / tag / "out.zarr"), mode="r")[VAR]
            if stored.dtype != np.uint8:
                problems.append(f"{tag}: stored as {stored.dtype}")
            if [type(v) for v in stored.attrs["valid_range"]] != [int, int]:
                problems.append(f"{tag}: valid_range {stored.attrs['valid_range']} is not in integers")
            got = xr.open_zarr(tmp / tag / "out.zarr")[VAR]
            want = xr.open_zarr(golden / "out.zarr")[VAR].transpose(*got.dims)
            got, want = got.values, want.values.astype(np.float64)
            if got.shape != want.shape or (np.isnan(got) != np.isnan(want)).any():
                problems.append(f"{tag}: missing pixels are not in the same places")
            elif not (np.isnan(want) | (got == want)).all():
                problems.append(f"{tag}: {int((~np.isnan(want) & (got != want)).sum())} values differ")
            for csv in golden.glob("*_pixel_counters.csv"):
                if not (tmp / tag / csv.name).exists() or (tmp / tag / csv.name).read_bytes().split() != csv.read_bytes().split():
                    problems.append(f"{tag}: counters differ")
            problems += [f"{tag}: metadata: {p}" for p in check_metadata.check(*check_metadata.read(tmp / tag / "out.zarr"))[:1]]
        for method in ("linear", "cubic"):
            if core(name, tmp / method, "--method", method, "--dtype", "uint8").returncode == 0:
                problems.append(f"uint8 ran with {method}")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    failed += bool(problems)
    ratio = f"uint8 {sizes[0] / 1e6:.2f} MB, float16 {sizes[1] / 1e6:.2f} MB ({100 * (1 - sizes[0] / max(sizes[1], 1)):.0f} % smaller)"
    print(f"{name}: {'FAIL ' + '; '.join(problems[:4]) if problems else 'PASS (values, missing pixels and counters equal the golden; ' + ratio + ')'}")

tmp, off, said = Path(tempfile.mkdtemp(prefix="snowu8-")), 0, "values differ"
for store in (BENCH / "fixtures" / a.fixtures[0]).glob("*.zarr"):
    whole = xr.open_zarr(store).load().astype(np.float32)
    for v in whole.data_vars:
        whole[v].encoding = {"scale_factor": 0.004633127165279166, "_FillValue": np.float32("nan")}
    whole.to_zarr(tmp / "in" / store.name)
    off += sum(int((np.isfinite(back) & (back != np.round(back))).sum()) for back in (xr.open_zarr(tmp / "in" / store.name)[v].values for v in [VAR] if v in whole))
for dtype in ("uint8", "float16"):
    done = core(str(tmp / "in"), tmp / dtype, "--method", "nearest", "--dtype", dtype)
    said = done.stderr.strip()[-200:] or said
same = all((tmp / d / "out.zarr" / VAR / "c").exists() for d in ("uint8", "float16")) and np.array_equal(
    *(xr.open_zarr(tmp / d / "out.zarr")[VAR].values.astype(np.float64) for d in ("uint8", "float16")), equal_nan=True)
shutil.rmtree(tmp, ignore_errors=True)
failed += not (same and off)
print(f"{a.fixtures[0]} saved with a scale factor ({off} values not whole any more): {'PASS (the values of float16)' if same and off else 'FAIL: ' + said}")

tmp = Path(tempfile.mkdtemp(prefix="snowu8-"))
done = core(a.lossy, tmp, "--method", "nearest", "--dtype", "uint8")
shutil.rmtree(tmp, ignore_errors=True)
refused = done.returncode != 0 and "whole numbers" in done.stderr
print(f"{a.lossy} (values that are not whole numbers): {'PASS (refused)' if refused else 'FAIL: it ran, or stopped for another reason: ' + done.stderr.strip()[-200:]}")
sys.exit(1 if failed or not refused else 0)

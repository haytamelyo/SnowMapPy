"""Run the new core on every fixture x option combo x thread count and run both output checks.

  python bench/parity_all.py [fixture ...] [--threads 1,2,4,0] [--bin path/to/snowmappy-core]

Fixtures default to every folder in bench/golden/. Thread count 0 means all cores.
Prints a parity table (one row per fixture, option combination and thread count); exit 0 only if
every row passes.
The checks are bench/compare_outputs.py (values) and bench/check_metadata.py (metadata).
"""
import argparse
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import check_metadata
from compare_outputs import compare

BENCH = Path(__file__).resolve().parent
ap = argparse.ArgumentParser()
ap.add_argument("fixtures", nargs="*")
ap.add_argument("--threads", default="1,2,4,0")
ap.add_argument("--bin", default=str(BENCH.parent / "target/release/snowmappy-core"))
a = ap.parse_args()

rows, failed = [], 0
for fx in a.fixtures or sorted(p.name for p in (BENCH / "golden").iterdir()):
    for golden in sorted((BENCH / "golden" / fx).iterdir()):
        if golden.name.startswith("fullrun"):
            continue
        method, spatial = golden.name.split("_")
        for t in a.threads.split(","):
            out = Path(tempfile.mkdtemp(prefix="snowparity-"))
            try:
                run = subprocess.run([a.bin, "run", "--from-fixture", str(BENCH / "fixtures" / fx), "--out", str(out),
                                      "--method", method, "--spatial", spatial, "--threads", t],
                                     capture_output=True, text=True)
                values = compare(golden, out) if run.returncode == 0 else [run.stderr.strip()[-300:]]
                meta = check_metadata.check(*check_metadata.read(out / "out.zarr")) if run.returncode == 0 else ["no output"]
            finally:
                shutil.rmtree(out, ignore_errors=True)
            failed += bool(values or meta)
            rows.append((fx, method, spatial, t if t != "0" else "all", "FAIL" if values else "PASS",
                         "FAIL" if meta else "PASS", (values + meta + [""])[0]))

print("| fixture | method | spatial | threads | values | metadata | first difference |")
print("|---|---|---|---|---|---|---|")
for r in rows:
    print("| " + " | ".join(r) + " |")
print("\n| fixture | rows (9 combos x thread counts) | values PASS | metadata PASS |\n|---|---|---|---|")
for fx in dict.fromkeys(r[0] for r in rows):
    mine = [r for r in rows if r[0] == fx]
    print(f"| {fx} | {len(mine)} | {sum(r[4] == 'PASS' for r in mine)} | {sum(r[5] == 'PASS' for r in mine)} |")
print(f"\n{len(rows) - failed}/{len(rows)} rows PASS")
sys.exit(1 if failed else 0)

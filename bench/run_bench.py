"""Benchmark reference vs new on the same fixture, and check parity on every run.

Each command is a shell string; {fixture} and {out} are filled in, with a fresh {out}
folder per run. Example (Linux/macOS; on Windows use .venv-ref\\Scripts\\python and
target\\release\\snowmappy-core):

  python bench/run_bench.py --fixture bench/fixtures/synth256 --golden bench/golden/synth256/nearest_old \\
      --ref ".venv-ref/bin/python bench/replay_reference.py {fixture} {out}" \\
      --new "target/release/snowmappy-core run --from-fixture {fixture} --out {out}" --repeat 3

Reports wall time, peak RSS (whole process tree), output size and file count, and the parity
verdict (values from compare_outputs.py; for the new
implementation also metadata from check_metadata.py). Results go to bench/results/<timestamp>.json.
"""
import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from compare_outputs import compare

BENCH = Path(__file__).resolve().parent


def run_once(cmd: str) -> tuple[float, float | None]:
    """Return (wall seconds, peak RSS in MB or None)."""
    t0 = time.perf_counter()
    p = subprocess.Popen(cmd, shell=True)
    peak = None
    try:
        import psutil  # cross-platform, sums the whole process tree
        proc, peak = psutil.Process(p.pid), 0
        while p.poll() is None:
            try:
                rss = sum(x.memory_info().rss for x in [proc, *proc.children(recursive=True)])
                peak = max(peak, rss)
            except psutil.Error:
                pass
            time.sleep(0.02)
        peak /= 2**20
    except ImportError:
        if hasattr(os, "wait4"):  # POSIX fallback: largest single descendant, not the sum
            _, status, ru = os.wait4(p.pid, 0)
            p.returncode = os.waitstatus_to_exitcode(status)
            peak = ru.ru_maxrss / (2**20 if sys.platform == "darwin" else 2**10)
        else:
            p.wait()
    wall = time.perf_counter() - t0
    if p.returncode:
        raise SystemExit(f"command failed ({p.returncode}): {cmd}")
    return wall, peak


def disk_usage(path: Path) -> tuple[int, int]:
    files = [f for f in path.rglob("*") if f.is_file()]
    return sum(f.stat().st_size for f in files), len(files)


def bench(label: str, cmd: str, fixture: Path, golden: Path | None, repeat: int, rename: dict) -> dict:
    walls, peaks, verdicts = [], [], []
    size = nfiles = None
    for _ in range(repeat):
        out = Path(tempfile.mkdtemp(prefix=f"snowbench-{label}-"))
        try:
            w, pk = run_once(cmd.format(fixture=fixture, out=out))
            walls.append(w)
            peaks.append(pk)
            size, nfiles = disk_usage(out)
            if golden:
                problems = compare(golden, out, rename)
                if label == "new":  # the new implementation must also pass the metadata check
                    from check_metadata import check, read
                    for z in out.glob("*.zarr"):
                        problems += [f"metadata: {m}" for m in check(*read(z))]
                verdicts.append(problems)
        finally:
            shutil.rmtree(out, ignore_errors=True)
    return {
        "label": label, "cmd": cmd,
        "wall_s": {"min": min(walls), "median": statistics.median(walls), "all": walls},
        "peak_rss_mb": max(p for p in peaks) if all(p is not None for p in peaks) else None,
        "output_bytes": size, "output_files": nfiles,
        "parity": None if not golden else ("PASS" if not any(verdicts) else "FAIL"),
        "parity_problems": next((v for v in verdicts if v), [])[:20],
    }


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--fixture", type=Path, required=True)
    ap.add_argument("--golden", type=Path, help="golden output folder to check parity against")
    ap.add_argument("--ref", help="reference command")
    ap.add_argument("--new", help="new implementation command")
    ap.add_argument("--repeat", type=int, default=3)
    ap.add_argument("--rename", action="append", default=[], metavar="OLD=NEW",
                    help="golden -> new array/dim names, passed to compare_outputs (e.g. lat=y)")
    a = ap.parse_args()
    rename = dict(r.split("=", 1) for r in a.rename)

    rows = [bench(lbl, cmd, a.fixture, a.golden, a.repeat, rename)
            for lbl, cmd in (("ref", a.ref), ("new", a.new)) if cmd]
    if not rows:
        sys.exit("give --ref and/or --new")

    print(f"\nfixture: {a.fixture}   repeats: {a.repeat}")
    print("| impl | median wall (s) | min wall (s) | peak RSS (MB) | output (MB) | files | parity |")
    print("|---|---|---|---|---|---|---|")
    for r in rows:
        rss = f"{r['peak_rss_mb']:.0f}" if r["peak_rss_mb"] is not None else "n/a"
        print(f"| {r['label']} | {r['wall_s']['median']:.2f} | {r['wall_s']['min']:.2f} | {rss} | "
              f"{r['output_bytes'] / 2**20:.2f} | {r['output_files']} | {r['parity'] or '-'} |")
    if len(rows) == 2:
        ref, new = rows
        print(f"\nspeedup (median wall): {ref['wall_s']['median'] / new['wall_s']['median']:.1f}x")
        if ref["peak_rss_mb"] and new["peak_rss_mb"]:
            print(f"RAM reduction: {ref['peak_rss_mb'] / new['peak_rss_mb']:.1f}x")
        print(f"output size ratio: {ref['output_bytes'] / new['output_bytes']:.2f}x smaller")
    for r in rows:
        for p in r["parity_problems"]:
            print(f"[{r['label']}] DIFF {p}")

    res = BENCH / "results"
    res.mkdir(exist_ok=True)
    f = res / f"{time.strftime('%Y%m%d-%H%M%S')}.json"
    f.write_text(json.dumps({"fixture": str(a.fixture), "golden": str(a.golden), "rows": rows}, indent=2))
    print(f"\nsaved {f}")
    if any(r["parity"] == "FAIL" for r in rows):
        sys.exit(1)


if __name__ == "__main__":
    main()

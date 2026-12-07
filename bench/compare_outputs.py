"""Bit-exact comparison of two SnowMapPy output folders (or .zarr stores).

PASS only if every array (data and coordinates) has the same name, shape, dtype and the
same bits, with NaN allowed to differ only in payload; all attributes match except
`date_created`; and the pixel-counter CSVs, if present, are byte-identical.
Chunking and compression are deliberately NOT compared: they may change, values may not.

  python bench/compare_outputs.py <golden> <candidate>     exit 0 = PASS, 1 = FAIL
"""
import json
import sys
from pathlib import Path

import numpy as np

IGNORED_ATTRS = {"date_created"}


def same_bits(a: np.ndarray, b: np.ndarray) -> np.ndarray:
    """Element-wise: identical bits, or both NaN."""
    if a.dtype.kind == "f":
        ua, ub = a.view(f"u{a.itemsize}"), b.view(f"u{b.itemsize}")
        return (ua == ub) | (np.isnan(a) & np.isnan(b))
    return a == b


def attrs_diff(x: dict, y: dict, where: str) -> list:
    out = []
    for k in sorted(set(x) | set(y)):
        if k in IGNORED_ATTRS:
            continue
        # json form so NaN attributes (e.g. _FillValue) compare equal to themselves
        if k not in x or k not in y or json.dumps(x[k], sort_keys=True) != json.dumps(y[k], sort_keys=True):
            out.append(f"{where}: attribute {k!r}: {x.get(k, '<missing>')!r} != {y.get(k, '<missing>')!r}")
    return out


def compare_arrays(name: str, a: np.ndarray, b: np.ndarray) -> list:
    if a.shape != b.shape:
        return [f"{name}: shape {a.shape} != {b.shape}"]
    if a.dtype != b.dtype:
        return [f"{name}: dtype {a.dtype} != {b.dtype}"]
    ok = same_bits(a, b)
    if ok.all():
        return []
    idx = np.argwhere(~ok)
    first = tuple(int(i) for i in idx[0])
    msg = f"{name}: {len(idx)} of {a.size} elements differ; first at {first}: {a[first]!r} != {b[first]!r}"
    if a.dtype.kind == "f":
        both = ~np.isnan(a) & ~np.isnan(b)
        nan_mismatch = int((np.isnan(a) != np.isnan(b)).sum())
        diff = np.abs(a[both].astype(np.float64) - b[both].astype(np.float64))
        msg += f"; NaN-position mismatches: {nan_mismatch}; max |diff|: {diff.max() if diff.size else 0}"
    return [msg]


def compare_zarr(golden: Path, cand: Path) -> list:
    import zarr
    g, c = zarr.open_group(str(golden), mode="r"), zarr.open_group(str(cand), mode="r")
    problems = attrs_diff(dict(g.attrs), dict(c.attrs), "group")
    gn, cn = dict(g.arrays()), dict(c.arrays())
    for n in sorted(set(gn) ^ set(cn)):
        problems.append(f"array {n!r} only in {'golden' if n in gn else 'candidate'}")
    for n in sorted(set(gn) & set(cn)):
        problems += attrs_diff(dict(gn[n].attrs), dict(cn[n].attrs), n)
        problems += compare_arrays(n, gn[n][...], cn[n][...])
    return problems


def compare(golden: Path, cand: Path) -> list:
    if golden.suffix == ".zarr":
        return compare_zarr(golden, cand)
    problems = []
    for gz in sorted(golden.glob("*.zarr")):
        cz = cand / gz.name
        problems += compare_zarr(gz, cz) if cz.exists() else [f"missing {gz.name}"]
    for gcsv in sorted(golden.glob("*.csv")):
        ccsv = cand / gcsv.name
        if not ccsv.exists():
            problems.append(f"missing {gcsv.name}")
        elif gcsv.read_bytes() != ccsv.read_bytes():
            problems.append(f"{gcsv.name}: content differs")
    if not any(golden.glob("*.zarr")):
        problems.append(f"no .zarr store in {golden}")
    return problems


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    issues = compare(Path(sys.argv[1]), Path(sys.argv[2]))
    for i in issues:
        print("DIFF", i)
    print("PASS" if not issues else f"FAIL ({len(issues)} problem(s))")
    sys.exit(1 if issues else 0)

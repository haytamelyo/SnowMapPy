"""Compare a SnowMapPy output against the golden (reference) output. Values must be bit-exact.

Default (values) mode: every array of the golden store (data variables and coordinates) must
exist in the candidate with the same dims (any order), shape, dtype and bits (NaN may differ only in payload;
-0.0 vs 0.0 IS a difference). `time` is compared as decoded calendar dates, so its storage
units may change. Extra arrays in the candidate (new variables) are allowed and listed.
Attributes are NOT compared: the new metadata is checked on its own by
`bench/check_metadata.py`. Pixel-counter CSVs are compared row by row.

--strict also compares all attributes except `date_created` (use it to check that replaying
cached inputs with the reference reproduces the reference's own full run).

  python bench/compare_outputs.py <golden> <candidate> [--strict] [--rename lat=y --rename lon=x]
  exit 0 = PASS, 1 = FAIL
"""
import argparse
import csv
import json
import re
import sys
from pathlib import Path

import numpy as np

IGNORED_ATTRS = {"date_created"}
_UNITS = {"days": "D", "day": "D", "hours": "h", "hour": "h", "minutes": "m", "seconds": "s"}


def same_bits(a: np.ndarray, b: np.ndarray) -> np.ndarray:
    """Element-wise: identical bits, or both NaN."""
    if a.dtype.kind == "f":
        ua, ub = a.view(f"u{a.itemsize}"), b.view(f"u{b.itemsize}")
        return (ua == ub) | (np.isnan(a) & np.isnan(b))
    return a == b


def decode_time(values: np.ndarray, attrs: dict) -> np.ndarray:
    """CF '<unit> since <date>' -> datetime64[s]; already-datetime values pass through."""
    if values.dtype.kind == "M":
        return values.astype("datetime64[s]")
    m = re.match(r"\s*(\w+)\s+since\s+(.+)", attrs.get("units", ""))
    if not m or m.group(1) not in _UNITS:
        raise ValueError(f"cannot decode time units {attrs.get('units')!r}")
    base = np.datetime64(m.group(2).strip().replace(" ", "T")[:19], "s")
    return base + values.astype(np.int64).astype(f"timedelta64[{_UNITS[m.group(1)]}]").astype("timedelta64[s]")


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


def compare_stores(g: dict, c: dict, rename: dict, strict: bool) -> tuple[list, list]:
    """g, c: {"attrs": {...}, "arrays": {name: (ndarray, attrs, dims)}}. Returns (problems, notes)."""
    problems = attrs_diff(g["attrs"], c["attrs"], "group") if strict else []
    expected = {rename.get(n, n): n for n in g["arrays"]}
    for cn in sorted(set(c["arrays"]) - set(expected)):
        if not strict:
            continue
        problems.append(f"array {cn!r} only in candidate")
    notes = [f"extra array in candidate: {cn}" for cn in sorted(set(c["arrays"]) - set(expected))]
    for cn, gn in sorted(expected.items()):
        if cn not in c["arrays"]:
            problems.append(f"array {gn!r} missing in candidate" + (f" (as {cn!r})" if cn != gn else ""))
            continue
        (ga, gattrs, gdims), (ca, cattrs, cdims) = g["arrays"][gn], c["arrays"][cn]
        if gdims is not None and cdims is not None:
            want = [rename.get(d, d) for d in gdims]
            if sorted(want) != sorted(cdims):
                problems.append(f"{gn}: dims {gdims} != {cdims}")
                continue
            if want != list(cdims):  # same dims, other order (e.g. time first): compare in golden order
                ca = np.transpose(ca, [list(cdims).index(d) for d in want])
        if gn == "time":
            try:
                ga, ca = decode_time(ga, gattrs), decode_time(ca, cattrs)
            except ValueError as e:
                problems.append(f"time: {e}")
                continue
        if strict:
            problems += attrs_diff(gattrs, cattrs, gn)
        problems += compare_arrays(gn, ga, ca)
    return problems, notes


def read_zarr(path: Path) -> dict:
    import zarr
    grp = zarr.open_group(str(path), mode="r")
    arrays = {}
    for name, arr in grp.arrays():
        attrs = dict(arr.attrs)
        dims = getattr(arr.metadata, "dimension_names", None) or attrs.get("_ARRAY_DIMENSIONS")
        arrays[name] = (arr[...], attrs, list(dims) if dims else None)
    return {"attrs": dict(grp.attrs), "arrays": arrays}


def compare_csv(g: Path, c: Path) -> list:
    """Row by row, so line endings (Windows vs Linux) and quoting don't matter."""
    def rows(p):
        with open(p, newline="") as f:
            return list(csv.reader(f))
    gr, cr = rows(g), rows(c)
    if gr == cr:
        return []
    for i, (a, b) in enumerate(zip(gr, cr)):
        if a != b:
            return [f"{g.name}: row {i} differs: {a} != {b}"]
    return [f"{g.name}: {len(gr)} rows != {len(cr)} rows"]


def compare(golden: Path, cand: Path, rename: dict | None = None, strict: bool = False) -> list:
    rename = rename or {}
    if golden.suffix == ".zarr":
        pairs, csvs = [(golden, cand)], []
    else:
        pairs = [(gz, cand / gz.name) for gz in sorted(golden.glob("*.zarr"))]
        csvs = [(gc, cand / gc.name) for gc in sorted(golden.glob("*.csv"))]
        if not pairs:
            return [f"no .zarr store in {golden}"]
    problems = []
    for gz, cz in pairs:
        if not cz.exists():
            problems.append(f"missing {cz.name}")
            continue
        p, notes = compare_stores(read_zarr(gz), read_zarr(cz), rename, strict)
        problems += p
        for n in notes:
            print("NOTE", n)
    for gc, cc in csvs:
        problems += compare_csv(gc, cc) if cc.exists() else [f"missing {gc.name}"]
    return problems


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("golden", type=Path)
    ap.add_argument("candidate", type=Path)
    ap.add_argument("--strict", action="store_true", help="also compare attributes and forbid extra arrays")
    ap.add_argument("--rename", action="append", default=[], metavar="OLD=NEW",
                    help="golden name -> candidate name for arrays and dims (e.g. lat=y)")
    a = ap.parse_args()
    rename = dict(r.split("=", 1) for r in a.rename)
    issues = compare(a.golden, a.candidate, rename, a.strict)
    for i in issues:
        print("DIFF", i)
    print("PASS" if not issues else f"FAIL ({len(issues)} problem(s))")
    sys.exit(1 if issues else 0)


if __name__ == "__main__":
    main()

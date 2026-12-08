"""Zarr layout study: re-encode real gap-filled output with candidate layouts.

  python bench/layout_study.py <existing_output.zarr> [--start 2018-09-01 --end 2020-08-31] [--out bench/results/layout.json] [--only REGEX]

Reads NDSI_Snow_Cover from an existing SnowMapPy output (any dim order) for the date range and,
for each candidate (inner chunk, zstd level, optional transpose codec that stores each chunk's
bytes time-last, shard = one file for the whole slice), reports: size, file count, time to
write, and time to read one full day (map) and one pixel's whole series, with stock
zarr-python. The first row is the reference layout (lat, lon, time), unsharded chunks, zstd 3.
Prints a Markdown table at the end.
"""
import argparse
import json
import re
import shutil
import statistics
import tempfile
import time
from pathlib import Path

import numpy as np
import xarray as xr
import zarr
from zarr.codecs import BloscCodec, TransposeCodec, ZstdCodec

ap = argparse.ArgumentParser()
ap.add_argument("src")
ap.add_argument("--start", default="2018-09-01")
ap.add_argument("--end", default="2020-08-31")
ap.add_argument("--out", default=str(Path(__file__).resolve().parent / "results" / "layout.json"))
ap.add_argument("--only", default="", help="regular expression: measure only the layouts whose label matches")
a = ap.parse_args()

src = xr.open_zarr(a.src, mask_and_scale=False)
var = src["NDSI_Snow_Cover"]
i0, i1 = np.searchsorted(src["time"].values, [np.datetime64(a.start), np.datetime64(a.end) + np.timedelta64(1, "D")])
raw = zarr.open_group(a.src, mode="r")["NDSI_Snow_Cover"]
sel = tuple(slice(int(i0), int(i1)) if d == "time" else slice(None) for d in var.dims)
data = np.ascontiguousarray(raw[sel].transpose([var.dims.index(d) for d in ("time", "lat", "lon")]))
nt, ny, nx = data.shape
rng = np.random.default_rng(0)
days = rng.integers(0, nt, 12)
inside = np.argwhere(~np.isnan(data[0]))
pixels = inside[rng.integers(0, len(inside), 12)]
snow = float((data > 0).sum() / (~np.isnan(data)).sum())
print(f"{a.src}: {data.shape} {data.dtype}, {data.nbytes / 2**20:.0f} MB raw, {np.isnan(data[0]).mean():.0%} outside ROI, "
      f"{snow:.1%} of ROI values above 0")


def measure(label, arr_data, chunks, shards, compressor, t_axis, filters=None):
    tmp = Path(tempfile.mkdtemp(prefix="layout-"))
    try:
        t0 = time.perf_counter()
        z = zarr.create_array(tmp / "a.zarr", shape=arr_data.shape, dtype=arr_data.dtype, chunks=chunks, shards=shards,
                              filters=filters, compressors=compressor, fill_value=np.nan)
        z[...] = arr_data
        write = time.perf_counter() - t0
        files = [f for f in tmp.rglob("*") if f.is_file()]
        size = sum(f.stat().st_size for f in files)

        def timed(read):
            ts = []
            for _ in range(len(days)):
                z2 = zarr.open_array(tmp / "a.zarr", mode="r")
                t = time.perf_counter()
                read(z2, len(ts))
                ts.append(time.perf_counter() - t)
            return statistics.median(ts) * 1000

        if t_axis == 0:
            day = timed(lambda z2, i: z2[int(days[i])])
            series = timed(lambda z2, i: z2[:, int(pixels[i][0]), int(pixels[i][1])])
        else:
            day = timed(lambda z2, i: z2[:, :, int(days[i])])
            series = timed(lambda z2, i: z2[int(pixels[i][0]), int(pixels[i][1]), :])
        row = {"layout": label, "MB": round(size / 2**20, 2), "files": len(files), "write_s": round(write, 1),
               "read_day_ms": round(day, 1), "read_pixel_series_ms": round(series, 1)}
        print(row, flush=True)
        return row
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def zstd(level):
    return f"zstd {level}", ZstdCodec(level=level)


def blosc(level, shuffle):
    return f"blosc-zstd {level} {shuffle}", BloscCodec(cname="zstd", clevel=level, shuffle=shuffle, typesize=2)


whole = lambda c: tuple(-(-n // k) * k for n, k in zip((nt, ny, nx), c))  # one shard covering the slice
time_last = [TransposeCodec(order=(1, 2, 0))]
candidates = [((32, 256, 256), zstd(level), order) for order in (None, time_last) for level in (3, 6, 9, 12, 15, 19)]
candidates += [(chunk, zstd(9), time_last) for chunk in [(16, 256, 256), (64, 256, 256), (128, 256, 256), (32, 128, 128),
                                                          (32, 512, 512), (32, 90, 90)]]
candidates += [((1, ny, nx), zstd(3), None), ((16, ny, nx), zstd(3), None)]
candidates += [((32, 256, 256), blosc(5, shuffle), None) for shuffle in ("shuffle", "bitshuffle")]
candidates += [((32, 256, 256), zstd(22), time_last), ((32, 128, 128), zstd(19), time_last), ((32, 128, 128), zstd(19), None)]
candidates += [((32, 256, 256), blosc(9, shuffle), time_last) for shuffle in ("shuffle", "bitshuffle")]
candidates += [(chunk, zstd(level), order) for chunk in [(32, 64, 64), (32, 128, 128)] for order in (None, time_last)
               for level in (9, 15, 19)]
rows, seen = [], set()
label = "reference: (lat,lon,time) chunks (90,90,32) zstd 3, unsharded"
if re.search(a.only, label):
    rows.append(measure(label, np.ascontiguousarray(data.transpose(1, 2, 0)), (90, 90, 32), None, ZstdCodec(level=3), 2))
for chunk, (name, compressor), order in candidates:
    chunk = tuple(min(c, n) for c, n in zip(chunk, (nt, ny, nx)))
    label = f"chunk {chunk} {'time-last' if order else 'time-first'} bytes {name}, 1 shard"
    if re.search(a.only, label) and label not in seen:
        seen.add(label)
        rows.append(measure(label, data, chunk, whole(chunk), compressor, 0, order))
Path(a.out).parent.mkdir(exist_ok=True)
Path(a.out).write_text(json.dumps({"src": Path(a.src).name, "shape": [nt, ny, nx], "start": a.start, "end": a.end,
                                   "fraction_above_zero": snow, "rows": rows}, indent=2))
print("\n| Layout | MB | Files | Write (s) | Day map (ms) | Pixel series (ms) |\n|---|---|---|---|---|---|")
for r in rows:
    print(f"| {r['layout']} | {r['MB']} | {r['files']} | {r['write_s']} | {r['read_day_ms']} | {r['read_pixel_series_ms']} |")
print("saved", a.out)

"""Zarr layout study: re-encode real gap-filled output with candidate layouts.

  python bench/layout_study.py <existing_output.zarr> [--start 2018-09-01 --end 2020-08-31] [--out bench/results/layout.json]

Reads NDSI_Snow_Cover from an existing SnowMapPy output (any dim order) for the date range and,
for each candidate (inner chunk, zstd level, optional transpose codec that stores each chunk's bytes time-last,
shard = one file for the whole slice), reports:
size, file count, time to read one full day (map) and one pixel's whole series, with stock
zarr-python. The first row is the reference layout (lat, lon, time), unsharded chunks, zstd 3.
"""
import argparse
import json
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
print(f"{a.src}: {data.shape} {data.dtype}, {data.nbytes / 2**20:.0f} MB raw, {np.isnan(data[0]).mean():.0%} outside ROI")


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


rows = [measure("reference: (lat,lon,time) chunks (90,90,32) zstd3, unsharded",
                np.ascontiguousarray(data.transpose(1, 2, 0)), (90, 90, 32), None, ZstdCodec(level=3), 2)]
whole = lambda c: tuple(-(-n // k) * k for n, k in zip((nt, ny, nx), c))  # one shard covering the slice
for chunk, level in [((16, 256, 256), 3), ((32, 256, 256), 3), ((64, 256, 256), 3), ((32, 128, 128), 3),
                     ((32, 512, 512), 3), ((8, 512, 512), 3), ((1, ny, nx), 3), ((16, ny, nx), 3),
                     ((128, 64, 64), 3), ((32, 256, 256), 1), ((32, 256, 256), 9), ((32, 256, 256), 19)]:
    chunk = tuple(min(c, n) for c, n in zip(chunk, (nt, ny, nx)))
    rows.append(measure(f"(time,lat,lon) chunk {chunk} zstd{level}, 1 shard", data, chunk, whole(chunk), ZstdCodec(level=level), 0))
for chunk, level in [((32, 256, 256), 3), ((32, 256, 256), 9), ((32, 256, 256), 19), ((64, 256, 256), 3),
                     ((32, 128, 128), 3), ((32, 512, 512), 3), ((32, 90, 90), 3), ((128, 256, 256), 9)]:
    rows.append(measure(f"(time,lat,lon) chunk {chunk} transpose(lat,lon,time) zstd{level}, 1 shard", data, chunk, whole(chunk),
                        ZstdCodec(level=level), 0, [TransposeCodec(order=(1, 2, 0))]))
for shuffle in ("shuffle", "bitshuffle"):
    chunk = (32, 256, 256)
    rows.append(measure(f"(time,lat,lon) chunk {chunk} blosc-zstd5-{shuffle}, 1 shard", data, chunk, whole(chunk),
                        BloscCodec(cname="zstd", clevel=5, shuffle=shuffle, typesize=2), 0))
Path(a.out).parent.mkdir(exist_ok=True)
Path(a.out).write_text(json.dumps({"src": a.src, "shape": [nt, ny, nx], "start": a.start, "end": a.end, "rows": rows}, indent=2))
print("saved", a.out)

"""Evidence for the output's Zarr layout: CPU cost of the zstd level, without any Zarr library in the way.

  python bench/codec_cost.py <existing_output.zarr> [--start 2018-09-01 --end 2020-08-31]
      [--layouts 64:first:12,256:last:9]     (spatial chunk : byte order : zstd level)

Cuts real gap-filled output into inner chunks and compresses each with zstd on one thread, for
the layouts short-listed by bench/layout_study.py. Reports compressed size, compression and
decompression time, and throughput on the raw bytes. All-NaN chunks are skipped (the writer
does not store them). Sizes exclude the shard index.
"""
import argparse
import time

import numpy as np
import xarray as xr
import zarr
from numcodecs import Zstd

ap = argparse.ArgumentParser()
ap.add_argument("src")
ap.add_argument("--start", default="2018-09-01")
ap.add_argument("--end", default="2020-08-31")
ap.add_argument("--layouts", default="256:last:3,256:last:9,128:last:9,128:last:19,256:first:19,128:first:15,128:first:19,"
                                     "64:first:15,64:first:19")
a = ap.parse_args()

src = xr.open_zarr(a.src, mask_and_scale=False)
var = src["NDSI_Snow_Cover"]
i0, i1 = np.searchsorted(src["time"].values, [np.datetime64(a.start), np.datetime64(a.end) + np.timedelta64(1, "D")])
sel = tuple(slice(int(i0), int(i1)) if d == "time" else slice(None) for d in var.dims)
data = zarr.open_group(a.src, mode="r")["NDSI_Snow_Cover"][sel].transpose([var.dims.index(d) for d in ("time", "lat", "lon")])
nt, ny, nx = data.shape
print(f"{a.src}: {data.shape} {data.dtype}, {data.nbytes / 2**20:.0f} MB raw\n")
print("| Chunk | Bytes | zstd | MB | Chunks stored | Compress (s) | MB/s | Decompress (s) |\n|---|---|---|---|---|---|---|---|")
for size, order, level in (item.split(":") for item in a.layouts.split(",")):
    (ct, cy, cx), time_last, level = (32, int(size), int(size)), order == "last", int(level)
    codec, size, stored, raw, t_c, t_d = Zstd(level=level), 0, 0, 0, 0.0, 0.0
    for t in range(0, nt, ct):
        for y in range(0, ny, cy):
            for x in range(0, nx, cx):
                chunk = np.full((ct, cy, cx), np.nan, data.dtype)  # edge chunks are padded with the fill value
                part = data[t:t + ct, y:y + cy, x:x + cx]
                chunk[:part.shape[0], :part.shape[1], :part.shape[2]] = part
                if np.isnan(chunk).all():
                    continue
                buf = np.ascontiguousarray(chunk.transpose(1, 2, 0) if time_last else chunk).tobytes()
                t0 = time.perf_counter()
                enc = codec.encode(buf)
                t1 = time.perf_counter()
                codec.decode(enc)
                t_c, t_d = t_c + t1 - t0, t_d + time.perf_counter() - t1
                size, stored, raw = size + len(enc), stored + 1, raw + len(buf)
    print(f"| {ct} x {cy} x {cx} | {'time-last' if time_last else 'time-first'} | {level} | {size / 2**20:.2f} | {stored} | "
          f"{t_c:.2f} | {raw / 2**20 / t_c:.0f} | {t_d:.2f} |", flush=True)

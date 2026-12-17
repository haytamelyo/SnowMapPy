"""Make test vectors for the region-of-interest mask of the core (`snowmappy_core::roi`).

Run with the reference venv (rioxarray, rasterio and GDAL as pinned there):

  python -I bench/roi_vectors.py bench/results/roi_vectors.bin [--cases 600] [--seed 0]

Each case is a grid, a polygon or multipolygon, and the mask the reference pipeline gets for
it: the loader's own call sequence (`rio.set_spatial_dims`, `rio.write_crs`, `rio.clip(...,
drop=False)`) on a field of ones; kept = not NaN. Then, with `SNOWMAPPY_ROI_VECTORS` set to the
file, `cargo test --release -p snowmappy-core --lib roi` compares every pixel.

File: cases one after the other, little-endian: u32 rows, u32 columns, f64 lat[rows],
f64 lon[columns], u32 polygons; per polygon u32 rings; per ring u32 points, f64 x, y per point;
then rows x columns bytes (1 = kept), row-major.
"""
import argparse
import struct
import warnings
from pathlib import Path

import numpy as np
import rioxarray  # noqa: F401  (registers the .rio accessor)
import xarray as xr

warnings.filterwarnings("ignore")
ap = argparse.ArgumentParser()
ap.add_argument("out")
ap.add_argument("--cases", type=int, default=600)
ap.add_argument("--seed", type=int, default=0)
a = ap.parse_args()
rng = np.random.default_rng(a.seed)
MODIS_DEG = 0.00463312716528  # the scale the loader asks Earth Engine for in EPSG:4326


def grid():
    """(lat, lon, crs): MODIS-like degrees, metres, or a unit grid where exact hits are easy to make."""
    h, w = (int(rng.integers(2, 12)), int(rng.integers(2, 12))) if rng.random() < 0.3 else (int(rng.integers(12, 300)), int(rng.integers(12, 400)))
    kind = rng.choice(["deg", "metre", "unit"])
    if kind == "deg":
        step, x0, y0, crs = MODIS_DEG, rng.uniform(-10, 10), rng.uniform(25, 40), "EPSG:4326"
    elif kind == "metre":
        step, x0, y0, crs = float(rng.choice([463.3127, 500.0])), rng.uniform(1e5, 9e5), rng.uniform(3e6, 4e6), "EPSG:32629"
    else:
        step, x0, y0, crs = 1.0, float(rng.integers(-5, 5)), float(rng.integers(-5, 5)), "EPSG:32629"
    lon = x0 + (np.arange(w) + 0.5) * step if rng.random() < 0.5 else np.linspace(x0, x0 + step * (w - 1), w)
    lat = y0 + (np.arange(h) + 0.5) * step
    return (lat if rng.random() < 0.5 else lat[::-1].copy()), lon, crs, step


def ring(cx, cy, r, n, snap=None, origin=(0.0, 0.0)):
    """A star-shaped ring around (cx, cy); with `snap`, vertices land on `origin` + multiples of it."""
    angles = np.sort(rng.uniform(0, 2 * np.pi, n))
    radii = r * rng.uniform(0.3, 1.0, n)
    pts = np.c_[cx + radii * np.cos(angles), cy + radii * np.sin(angles)]
    if snap is not None:
        pts = origin + np.round((pts - origin) / snap) * snap
    return [[float(x), float(y)] for x, y in pts] + [[float(pts[0][0]), float(pts[0][1])]]


def polygons(lat, lon, step):
    """One to three polygons, some with a hole, reaching past the grid now and then."""
    (x0, x1), (y0, y1) = sorted((lon[0], lon[-1])), sorted((lat[0], lat[-1]))
    # Snapped to half cells, counted from the first pixel centre (vertices on the centres and edges
    # of pixels, to the last bit or one off: the ties that decide a pixel) or from zero.
    snap = step / 2 if rng.random() < 0.5 else None
    origin = np.array([lon[0], lat[0]] if rng.random() < 0.6 else [0.0, 0.0])
    out = []
    for _ in range(int(rng.integers(1, 4))):
        cx, cy = rng.uniform(x0, x1), rng.uniform(y0, y1)
        r = rng.uniform(0.05, 0.8) * max(x1 - x0, y1 - y0, step)
        rings = [ring(cx, cy, r, int(rng.integers(3, 40)), snap, origin)]
        if rng.random() < 0.3:
            rings.append(ring(cx, cy, r * 0.25, int(rng.integers(3, 12)), snap, origin))
        out.append(rings)
    return out


def reference_mask(lat, lon, crs, polys):
    ds = xr.Dataset({"v": (("lat", "lon"), np.ones((len(lat), len(lon)), np.float32))}, coords={"lat": lat, "lon": lon})
    ds = ds.rio.set_spatial_dims(x_dim="lon", y_dim="lat", inplace=False).rio.write_crs(crs)
    geom = {"type": "Polygon", "coordinates": polys[0]} if len(polys) == 1 else {"type": "MultiPolygon", "coordinates": polys}
    return ~np.isnan(ds.rio.clip([geom], crs, drop=False)["v"].values)


kept = 0
Path(a.out).parent.mkdir(parents=True, exist_ok=True)
with open(a.out, "wb") as f:
    for _ in range(a.cases):
        lat, lon, crs, step = grid()
        polys = polygons(lat, lon, step)
        mask = reference_mask(lat, lon, crs, polys)
        kept += int(mask.sum())
        f.write(struct.pack("<II", len(lat), len(lon)) + lat.astype("<f8").tobytes() + lon.astype("<f8").tobytes())
        f.write(struct.pack("<I", len(polys)))
        for rings in polys:
            f.write(struct.pack("<I", len(rings)))
            for r in rings:
                f.write(struct.pack("<I", len(r)) + np.asarray(r, "<f8").tobytes())
        f.write(mask.astype(np.uint8).tobytes())
print(f"{a.cases} cases written to {a.out} ({kept} pixels kept in all)")

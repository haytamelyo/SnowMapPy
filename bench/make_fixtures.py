"""Create benchmark/parity fixtures and golden outputs with the REFERENCE package.

Run inside the reference venv (.venv-ref: haytamelyo/SnowMapPy @ 5e13e83).

  synthetic : random but realistic MODIS-like inputs, no Earth Engine needed.
              Covers missing days, invalid classes, NDSI > 100, DEM below 1000 m, NaN border.
  gee       : real data via Earth Engine (you must be authenticated). Keeps the raw inputs
              (save_original_data=True) so later runs replay them without the network.

Outputs:
  bench/fixtures/<name>/{MOD,MYD,MOD_class,MYD_class,DEM}.zarr + fixture.json
  bench/golden/<name>/<method>_<spatial>/out.zarr (+ out_pixel_counters.csv)
"""
import argparse
import json
import shutil
from pathlib import Path

import numpy as np
import pandas as pd
import xarray as xr

BENCH = Path(__file__).resolve().parent
METHODS = ["nearest", "linear", "cubic"]
SPATIAL = ["old", "new", "none"]


def synthetic(out: Path, ny: int, nx: int, days: int, seed: int, edge: bool = False, aqua: bool = True) -> None:
    # `edge` adds what real data can contain and the plain fixtures do not: float32 inputs,
    # non-integer values, negatives, values above 100 that are not class codes, a DEM row at
    # exactly 1000 m, very cloudy days, and different missing days for Terra and Aqua.
    # Every extra random draw is behind `edge`, so plain fixtures are unchanged for a given seed.
    rng = np.random.default_rng(seed)
    lat = np.linspace(33.0, 31.0, ny)
    lon = np.linspace(-8.0, -5.0, nx)
    time = pd.date_range("2020-01-01", periods=days, freq="D")
    keep = np.ones(days, bool)
    keep[rng.choice(np.arange(3, days - 2), size=max(1, days // 30), replace=False)] = False

    yy, xx = np.meshgrid(np.linspace(0, 1, ny), np.linspace(0, 1, nx), indexing="ij")
    dem = 300 + 3500 * np.exp(-((yy - .5) ** 2 + (xx - .5) ** 2) * 6) + rng.normal(0, 50, (ny, nx))
    dem[:3, :] = np.nan                      # outside-ROI border
    dem[:, -3:] = np.nan
    if edge:
        dem[ny // 2, :-3] = 1000.0

    def sensor(shift, keep):
        season = 50 + 45 * np.cos(2 * np.pi * (np.arange(days) + shift) / 365)
        v = np.clip(season[None, None, :] * (dem[..., None] / 2500) + rng.normal(0, 8, (ny, nx, days)), 0, 100)
        v = v if edge else np.round(v)
        v[rng.random(v.shape) < .02] = 200   # out-of-range values the algorithm must drop
        cls = np.full(v.shape, np.nan)
        if edge:
            v[rng.random(v.shape) < .01] = -3.25
            v[rng.random(v.shape) < .01] = 100.5
        cloudy = rng.random(v.shape) < (np.where(rng.random(days) < .1, .9, .35) if edge else .35)
        cls[cloudy] = rng.choice([200, 201, 211, 237, 239, 250, 254, 1], size=cloudy.sum())
        v[cloudy & (rng.random(v.shape) < .8)] = np.nan
        dtype = np.float32 if edge else np.float64
        return v[..., keep].astype(dtype), cls[..., keep].astype(dtype), time[keep]

    out.mkdir(parents=True, exist_ok=True)
    sensors = {"MOD": sensor(0, keep)}
    if aqua:
        if edge:  # Aqua misses other days than Terra, inside Terra's first-to-last range
            keep = np.ones(days, bool)
            keep[rng.choice(np.arange(3, days - 2), size=max(2, days // 15), replace=False)] = False
        sensors["MYD"] = sensor(3, keep)
    for name, (v, c, t) in sensors.items():
        xr.Dataset({"NDSI_Snow_Cover": (("lat", "lon", "time"), v)},
                   coords={"lat": lat, "lon": lon, "time": t}).to_zarr(out / f"{name}.zarr", mode="w")
        xr.Dataset({"NDSI_Snow_Cover_Class": (("lat", "lon", "time"), c)},
                   coords={"lat": lat, "lon": lon, "time": t}).to_zarr(out / f"{name}_class.zarr", mode="w")
    xr.Dataset({"elevation": (("lat", "lon"), dem)},
               coords={"lat": lat, "lon": lon}).to_zarr(out / "DEM.zarr", mode="w")


def gee(out: Path, project: str, shapefile: str, start: str, end: str, crs: str) -> Path:
    from SnowMapPy.cloud.processor import process_modis_ndsi_cloud
    out.mkdir(parents=True, exist_ok=True)
    process_modis_ndsi_cloud(
        project_name=project, shapefile_path=shapefile, start_date=start, end_date=end,
        output_path=str(out), file_name="out", crs=crs, save_original_data=True,
        save_pixel_counters=True, verbose=True,
    )
    return out / "out.zarr"


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("mode", choices=["synthetic", "gee"])
    ap.add_argument("--name", required=True)
    ap.add_argument("--size", default="256x256", help="synthetic: LATxLON")
    ap.add_argument("--days", type=int, default=120, help="synthetic: number of days")
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--edge", action="store_true", help="synthetic: float32, non-integer and other edge-case inputs")
    ap.add_argument("--no-aqua", action="store_true", help="synthetic: Terra only (no MYD stores)")
    ap.add_argument("--project"), ap.add_argument("--shapefile")
    ap.add_argument("--start"), ap.add_argument("--end")
    ap.add_argument("--crs", default="EPSG:4326")
    ap.add_argument("--combos", help="golden outputs to make, e.g. nearest_old,cubic_new (default: all 9)")
    a = ap.parse_args()

    fx = BENCH / "fixtures" / a.name
    meta = {"mode": a.mode, "crs": a.crs}
    if a.mode == "synthetic":
        ny, nx = map(int, a.size.lower().split("x"))
        synthetic(fx, ny, nx, a.days, a.seed, a.edge, not a.no_aqua)
        meta.update(size=[ny, nx], days=a.days, seed=a.seed, edge=a.edge, aqua=not a.no_aqua)
    else:
        fullrun = gee(fx, a.project, a.shapefile, a.start, a.end, a.crs)
        meta.update(shapefile=Path(a.shapefile).name, start=a.start, end=a.end)  # never the EE project id
        dst = BENCH / "golden" / a.name / "fullrun_nearest_old"
        dst.mkdir(parents=True, exist_ok=True)
        shutil.move(str(fullrun), dst / "out.zarr")
        for csv in fx.glob("out_pixel_counters.csv"):
            shutil.move(str(csv), dst / csv.name)
    (fx / "fixture.json").write_text(json.dumps(meta, indent=2))

    # Golden outputs for every option combination, by replaying the cached inputs.
    from replay_reference import replay
    for m in METHODS:
        for s in SPATIAL:
            if a.combos and f"{m}_{s}" not in a.combos.split(","):
                continue
            dst = BENCH / "golden" / a.name / f"{m}_{s}"
            replay(fx, dst, "out", m, s, a.crs)
            print("golden:", dst)


if __name__ == "__main__":
    main()

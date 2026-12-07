"""Run the REFERENCE algorithm on cached fixture inputs (no Earth Engine).

Run inside the reference venv (haytamelyo/SnowMapPy @ 5e13e83). This is the baseline for both parity and timing.

  python bench/replay_reference.py bench/fixtures/<name> <out_dir> [--method nearest] [--spatial old]
"""
import argparse
import json
from pathlib import Path

import xarray as xr


def replay(fixture: Path, out: Path, file_name: str = "out", method: str = "nearest",
           spatial: str = "old", crs: str = "EPSG:4326", dtype: str = "float16") -> Path:
    from SnowMapPy.cloud.processor import modis_time_series_cloud

    def load(n):
        p = fixture / f"{n}.zarr"
        return xr.open_zarr(p) if p.exists() else None

    out.mkdir(parents=True, exist_ok=True)
    modis_time_series_cloud(
        load("MOD"), load("MYD"), load("MOD_class"), load("MYD_class"), load("DEM"),
        str(out), file_name, var_name="NDSI_Snow_Cover", source="cloud",
        interpolation_method=method, spatial_correction_method=spatial,
        verbose=False, save_pixel_counters=True, output_dtype=dtype, target_crs=crs,
    )
    return out / f"{file_name}.zarr"


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("fixture", type=Path)
    ap.add_argument("out", type=Path)
    ap.add_argument("--method", default="nearest")
    ap.add_argument("--spatial", default="old")
    ap.add_argument("--dtype", default="float16")
    a = ap.parse_args()
    crs = json.loads((a.fixture / "fixture.json").read_text()).get("crs", "EPSG:4326")
    print(replay(a.fixture, a.out, "out", a.method, a.spatial, crs, a.dtype))

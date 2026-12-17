"""Check a projected CRS (default EPSG:32629, UTM zone 29N) through the public Python functions.

  .venv/Scripts/python bench/crs_check.py [fixture ...] [--crs EPSG:32629]

The gap-filling never looks at the CRS, so the values must not change; what changes is how the
grid is described. The fixture's grid is given coordinates in metres (500 m pixels), then the
same call of `modis_time_series_cloud` is made with the reference (in its own venv) and with the
new package, for three option combinations. It checks that
  - the store of the new package holds the reference's arrays bit for bit (the values judge,
    with lat/lon renamed to y/x) and passes the metadata judge;
  - the returned dataset has the reference's dims (lat, lon, time) and coordinates, and the
    values of the reference's saved store;
  - the store has dims (time, y, x), y and x described as projection coordinates, bounds in
    degrees that contain the grid's centre, and rioxarray reads the CRS back from it;
  - `process_modis_ndsi_cloud(crs=...)` writes the same store, with and without
    `save_original_data` (the Earth Engine loader is replaced by the fixture).
Exit 0 only if everything passes.
"""
import argparse
import json
import shutil
import subprocess
import sys
import tempfile
import types
from pathlib import Path

import numpy as np
import xarray as xr

BENCH = Path(__file__).resolve().parent
VAR = "NDSI_Snow_Cover"
COMBOS = [("nearest", "old"), ("linear", "new"), ("cubic", "none")]
RENAME = {"lat": "y", "lon": "x"}


def datasets(fixture: Path) -> list:
    """Terra, Aqua, Terra classes, Aqua classes, DEM, on a grid in metres (rows keep their direction)."""
    out = []
    for name in ("MOD", "MYD", "MOD_class", "MYD_class", "DEM"):
        if not (fixture / f"{name}.zarr").exists():
            out.append(None)
            continue
        d = xr.open_zarr(fixture / f"{name}.zarr").drop_encoding()
        y = 3_400_000.0 + 500.0 * np.arange(d.sizes["lat"])
        y = y[::-1] if d["lat"].values[0] > d["lat"].values[-1] else y
        out.append(d.assign_coords(lat=y, lon=300_000.0 + 500.0 * np.arange(d.sizes["lon"])))
    return out


def call(fixture: Path, out: Path, method: str, spatial: str, crs: str):
    from SnowMapPy.cloud.processor import modis_time_series_cloud

    return modis_time_series_cloud(
        *datasets(fixture), str(out), "out", var_name=VAR, source="cloud", interpolation_method=method,
        spatial_correction_method=spatial, verbose=False, save_pixel_counters=True, output_dtype="float16",
        target_crs=crs,
    )


def describe(ds, counters) -> tuple[dict, dict]:
    v = ds[VAR]
    info = {"dims": list(v.dims), "dtype": str(v.dtype), "time": [str(t)[:10] for t in ds["time"].values], "counters": counters}
    return info, {"values": v.values, "lat": ds["lat"].values, "lon": ds["lon"].values}


if "--reference" in sys.argv:  # in the reference venv: python crs_check.py --reference <fixture dir> <out dir> <crs>
    fixture, out, crs = Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4]
    for method, spatial in COMBOS:
        info, arrays = describe(*call(fixture, out / f"{method}_{spatial}", method, spatial, crs))
        (out / f"{method}_{spatial}.json").write_text(json.dumps(info))
        np.savez(out / f"{method}_{spatial}.npz", lat=arrays["lat"], lon=arrays["lon"])
    sys.exit(0)

import pyproj
import rioxarray  # noqa: F401  (the .rio accessor)
import zarr

import check_metadata
from compare_outputs import compare, same_bits

ap = argparse.ArgumentParser()
ap.add_argument("fixtures", nargs="*", default=["synth_small", "synth_terra"])
ap.add_argument("--crs", default="EPSG:32629")
ref_python = BENCH.parent / ".venv-ref" / ("Scripts" if sys.platform == "win32" else "bin") / "python"
ap.add_argument("--ref-python", default=str(ref_python))
a = ap.parse_args()


def judged(golden: Path, out: Path) -> list:
    return compare(golden, out, rename=RENAME) + check_metadata.check(*check_metadata.read(out / "out.zarr"))


def described(store: Path) -> list:
    """The grid as the store describes it."""
    group, problems = zarr.open_group(str(store), mode="r"), []
    g, y, x = dict(group.attrs), group["y"], group["x"]
    dims = list(group[VAR].metadata.dimension_names)
    if dims != ["time", "y", "x"]:
        problems.append(f"dims {dims}")
    for axis, coord in (("y", y), ("x", x)):
        if coord.attrs.get("standard_name") != f"projection_{axis}_coordinate" or coord.attrs.get("units") not in ("m", "metre") or coord.attrs.get("axis") != axis.upper():
            problems.append(f"{axis}: attributes {dict(coord.attrs)}")
    if [g.get("geospatial_y_resolution"), g.get("geospatial_x_resolution")] != [500.0, 500.0] or "geospatial_lat_resolution" in g:
        problems.append("resolution attributes")
    lon, lat = pyproj.Transformer.from_crs(a.crs, "EPSG:4326", always_xy=True).transform(float(np.mean(x[:])), float(np.mean(y[:])))
    inside = g.get("geospatial_lon_min", 999) < lon < g.get("geospatial_lon_max", -999) and g.get("geospatial_lat_min", 999) < lat < g.get("geospatial_lat_max", -999)
    if not inside or g.get("geospatial_lat_max", 0) - g.get("geospatial_lat_min", 0) > 5:
        problems.append(f"bounds in degrees do not fit the grid (centre {lat:.3f} N, {lon:.3f} E)")
    read = xr.open_zarr(store, decode_coords="all")
    if read.rio.crs != pyproj.CRS.from_user_input(a.crs) or (read.rio.x_dim, read.rio.y_dim) != ("x", "y"):
        problems.append(f"rioxarray reads CRS {read.rio.crs}")
    elif abs(read.rio.resolution()[0]) != 500.0:
        problems.append(f"rioxarray reads a pixel size of {read.rio.resolution()}")
    return problems


def fake_loader(fixture: Path):
    """Stand-in for SnowMapPy.cloud.loader: the fixture, on its grid in metres, instead of Earth Engine."""
    def load_modis_cloud_data(project_name, shapefile_path, start_date, end_date, crs="EPSG:4326"):
        return (*datasets(fixture), None)

    module = types.ModuleType("SnowMapPy.cloud.loader")
    module.load_modis_cloud_data = load_modis_cloud_data
    return module


failed = 0
for name in a.fixtures:
    fixture, tmp, problems = BENCH / "fixtures" / name, Path(tempfile.mkdtemp(prefix="snowcrs-")), []
    try:
        ref = tmp / "ref"
        ref.mkdir()
        subprocess.run([a.ref_python, "-I", __file__, "--reference", str(fixture), str(ref), a.crs], check=True, capture_output=True)
        for method, spatial in COMBOS:
            tag, out = f"{method}_{spatial}", tmp / f"new_{method}_{spatial}"
            info, arrays = describe(*call(fixture, out, method, spatial, a.crs))
            want, want_arrays = json.loads((ref / f"{tag}.json").read_text()), np.load(ref / f"{tag}.npz")
            problems += [f"{tag}: {p}" for p in judged(ref / tag, out)[:1]]
            problems += [f"{tag}: returned {k} differ" for k in ("dims", "dtype", "time", "counters") if info[k] != want[k]]
            saved = xr.open_zarr(ref / tag / "out.zarr")[VAR].transpose("lat", "lon", "time").values.astype(np.float64)
            for k, got in arrays.items():
                exp = saved if k == "values" else want_arrays[k]
                if got.shape != exp.shape or got.dtype != exp.dtype or not same_bits(got, exp).all():
                    problems.append(f"{tag}: returned {k} differs from the reference's")
            problems += [f"{tag}: {p}" for p in described(out / "out.zarr")]

        sys.modules["SnowMapPy.cloud.loader"] = fake_loader(fixture)
        from SnowMapPy import process_modis_ndsi_cloud
        for save in (False, True):
            out = tmp / f"top_{save}"
            process_modis_ndsi_cloud("no-project", "roi.shp", "2000-01-01", "2000-12-31", str(out), file_name="out", crs=a.crs,
                                     save_original_data=save, save_pixel_counters=True, verbose=False)
            problems += [f"process_modis_ndsi_cloud(save_original_data={save}): {p}" for p in (judged(ref / "nearest_old", out) + described(out / "out.zarr"))[:1]]
    except subprocess.CalledProcessError as e:
        problems.append(f"the reference failed: {e.stderr.decode(errors='replace')[-300:]}")
    except Exception as e:  # a crash is a failure of this fixture, not of the whole check
        problems.append(f"{type(e).__name__}: {str(e)[-300:]}")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    failed += bool(problems)
    print(f"{name}: {'FAIL ' + '; '.join(problems[:5]) if problems else f'PASS ({a.crs}: 3 combos through the API equal the reference, grid described in metres, read back by rioxarray; top-level function)'}")
sys.exit(1 if failed else 0)

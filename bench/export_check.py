"""Check what a result is saved as for other programs (crates/snowmappy-jobs/src/results.rs).

  .venv/Scripts/python bench/export_check.py [--fixtures synth256 synth_odd synth_small]

For each fixture a result is made through the job runner (float16, and uint8 for the first
one), saved through the command line, and the files are read back with rasterio (GDAL), the
way QGIS reads them, and compared with what xarray reads from the store:
  geotiff    every day as one file, a few days, and one day: the size, the type, the
             coordinate system, the value for "none", the position of every pixel centre, the
             date on every band, and every value, bit for bit (0.0 and -0.0 kept apart).
             The one-day file is also opened with Pillow, which is not GDAL.
  netcdf     a few days, read with xarray's scipy reader (not the writer's code): dimensions,
             coordinates, dates, CF attributes, and every value bit for bit; also as snow
             fraction from a straight line and from an exponential, against numpy.
  pixel-csv  the series of a few pixels, line for line.
  region     the region's series as CSV, against the same series as JSON.
Then: a store whose rows run from south to north (written here with xarray) gives the same
file as its north-first twin; days that are not there, a float64 store and a place outside
the grid are refused, and a refused GeoTIFF leaves no file behind.
Exit 0 only if everything passes.
"""
import argparse
import csv
import json
import shutil
import subprocess
import sys
import tempfile
import time
import warnings
from pathlib import Path

import numpy as np
import rasterio
import xarray as xr
from PIL import Image

warnings.simplefilter("ignore")  # zarr's note about the reference's codec
BENCH = Path(__file__).resolve().parent
ap = argparse.ArgumentParser()
ap.add_argument("--fixtures", nargs="+", default=["synth256", "synth_odd", "synth_small"])
ap.add_argument("--bin", default=str(BENCH.parent / "target/release/snowmappy-job"))
a = ap.parse_args()
a.bin = str(Path(a.bin).resolve())
tmp = Path(tempfile.mkdtemp(prefix="snowexport-"))
failed = []


def call(*args: str, ok: bool = True) -> str:
    done = subprocess.run([a.bin, *args], capture_output=True, text=True)
    assert (done.returncode == 0) == ok, done.stderr or done.stdout
    return (done.stdout if ok else done.stderr).strip()


def make(fixture: str, dtype: str) -> Path:
    name = f"{fixture}_{dtype}"
    job = json.loads(call("start", "--from-cached", str(BENCH / "fixtures" / fixture), "--out", str(tmp), "--name", name, "--dtype", dtype, "--jobs", str(tmp / "jobs")))["id"]
    for _ in range(600):
        state = json.loads(call("status", job, "--jobs", str(tmp / "jobs")))
        if state["state"] in ("done", "failed", "cancelled"):
            break
        time.sleep(0.5)
    assert state["state"] == "done", state
    return tmp / f"{name}.zarr"


def step(name: str, problems: list, note: str = "") -> None:
    print(f"{name}: {'FAIL ' + '; '.join(problems) if problems else 'PASS'}{f' ({note})' if note and not problems else ''}")
    failed.extend(problems)


def same_bits(got: np.ndarray, want: np.ndarray) -> bool:
    """Equal values, none in the same places, and 0.0 not taken for -0.0."""
    return got.dtype == np.float32 and np.array_equal(got, want, equal_nan=True) and np.array_equal(np.signbit(got), np.signbit(want))


def geotiff(store: Path, first: int, last: int, ds: xr.Dataset, north_first: np.ndarray, snow: dict | None = None) -> list:
    """Save days first..last and compare the file with `north_first`, the values as (day, row from the north, column).
    With `snow` (an FSC equation) the file is asked for as fractional snow cover."""
    out = tmp / f"{store.stem}_{first}_{last}{'_fsc' if snow else ''}.tif"
    said = json.loads(call("geotiff", str(store), str(first), str(last), str(out), *([json.dumps(snow)] if snow else [])))
    lat, lon = np.sort(ds["lat"].values)[::-1], ds["lon"].values
    days = [str(t)[:10] for t in ds["time"].values[first:last + 1]]
    problems = []
    with rasterio.open(out) as tif:
        cols, rows = np.meshgrid(np.arange(tif.width), np.arange(tif.height))
        x, y = rasterio.transform.xy(tif.transform, rows.ravel(), cols.ravel())  # pixel centres
        checks = {
            "size": (tif.count, tif.height, tif.width) == (len(days), len(lat), len(lon)),
            "type": set(tif.dtypes) == {"float32"},
            "coordinate system": tif.crs is not None and tif.crs.to_epsg() == 4326,
            "value for none": tif.nodata is not None and np.isnan(tif.nodata),
            "compression": tif.compression is not None and tif.compression.value.lower() == "deflate",
            "position of the pixels": np.allclose(np.reshape(x, cols.shape)[0], lon, rtol=0, atol=1e-9) and np.allclose(np.reshape(y, rows.shape)[:, 0], lat, rtol=0, atol=1e-9),
            "dates on the bands": list(tif.descriptions) == days,
            "values": same_bits(tif.read(), north_first[first:last + 1].astype("float32")),
        }
        problems += [f"{out.name}: {what}" for what, ok in checks.items() if not ok]
    problems += [] if (said["days"], said["first_day"], said["last_day"]) == (len(days), days[0], days[-1]) and abs(said["megabytes"] - out.stat().st_size / 1e6) < 0.01 else [f"{out.name}: what the command says"]
    if first == last:  # a second reader, not GDAL
        with Image.open(out) as picture:
            problems += [] if picture.mode == "F" and same_bits(np.asarray(picture), north_first[first].astype("float32")) else [f"{out.name}: Pillow reads other values"]
    return problems


def as_fsc(values: np.ndarray, snow: dict) -> np.ndarray:
    ndsi = values.astype("float64") / 100
    x = snow["slope"] * (np.exp(snow["rate"] * ndsi) if "rate" in snow else ndsi)
    f = np.where((ndsi > 0) & (ndsi >= snow["threshold"]), np.clip(snow["intercept"] + x, 0, 1), 0.0)
    return np.where(np.isnan(ndsi), np.nan, f * 100).astype("float32")


def netcdf(store: Path, first: int, last: int, ds: xr.Dataset, snow: dict | None = None, want: np.ndarray | None = None) -> list:
    """Save days first..last as NetCDF and read it back with scipy; `want` is (day, row, column) in the stored order."""
    out = tmp / f"{store.stem}_{first}_{last}{'_fsc' if snow else ''}.nc"
    said = json.loads(call("netcdf", str(store), str(first), str(last), str(out), *([json.dumps(snow)] if snow else [])))
    want = ds["NDSI_Snow_Cover"].values if want is None else want
    name = "fractional_snow_cover" if snow else "NDSI_Snow_Cover"
    with xr.open_dataset(out, engine="scipy") as nc:
        v = nc[name]
        checks = {
            "dimensions": v.dims == ("time", "lat", "lon"),
            "coordinates": np.array_equal(nc["lat"].values, ds["lat"].values) and np.array_equal(nc["lon"].values, ds["lon"].values),
            "dates": [str(t)[:10] for t in nc["time"].values] == [str(t)[:10] for t in ds["time"].values[first:last + 1]],
            "attributes": nc.attrs.get("Conventions") == "CF-1.8" and v.attrs.get("units") == ("percent" if snow else "1") and v.attrs.get("grid_mapping") == "crs"
                and nc["crs"].attrs.get("grid_mapping_name") == "latitude_longitude" and nc["lat"].attrs.get("units") == "degrees_north",
            "values": same_bits(v.values, want[first:last + 1].astype("float32")),
        }
    problems = [f"{out.name}: {what}" for what, ok in checks.items() if not ok]
    return problems + ([] if said["days"] == last - first + 1 and abs(said["megabytes"] - out.stat().st_size / 1e6) < 0.01 else [f"{out.name}: what the command says"])


def check(store: Path, label: str) -> None:
    ds = xr.open_zarr(store, consolidated=True)
    values = ds["NDSI_Snow_Cover"].values  # float, NaN where there is none; lat runs north to south
    n = ds.sizes["time"]
    problems = geotiff(store, 0, n - 1, ds, values) + geotiff(store, 2, min(6, n - 1), ds, values) + geotiff(store, n - 1, n - 1, ds, values)
    step(f"{label} geotiff", problems, f"{n} days in one file, a few days, one day; {ds.sizes['lat']} x {ds.sizes['lon']}")
    # the same days as fractional snow cover in percent: from the threshold up and above 0, a curve of NDSI kept in 0 to 1; else 0
    line = {"threshold": 0.4, "intercept": -0.01, "slope": 1.45}
    curve = {"threshold": 0.2, "intercept": 0.12, "slope": 0.25, "rate": 1.73}
    fsc = {json.dumps(snow): as_fsc(values, snow) for snow in (line, curve)}
    step(f"{label} geotiff as FSC", geotiff(store, 2, min(6, n - 1), ds, fsc[json.dumps(line)], line) + geotiff(store, 2, min(6, n - 1), ds, fsc[json.dumps(curve)], curve), "a few days, a line and an exponential, against numpy")
    problems = netcdf(store, 0, n - 1, ds) + netcdf(store, 2, min(6, n - 1), ds, line, fsc[json.dumps(line)]) + netcdf(store, 1, 1, ds, curve, fsc[json.dumps(curve)])
    step(f"{label} netcdf", problems, "every day, a few days as FSC from a line, one day from an exponential")

    problems, rng = [], np.random.default_rng(7)
    for row, col in zip(rng.integers(0, ds.sizes["lat"], 3), rng.integers(0, ds.sizes["lon"], 3)):
        lat, lon = float(ds["lat"].values[row]), float(ds["lon"].values[col])
        out = tmp / f"{store.stem}_{row}_{col}.csv"
        call("pixel-csv", str(store), repr(lon), repr(lat), str(out))
        with open(out, newline="") as file:
            head, *lines = list(csv.reader(file))
        got = np.array([float(v) if v else np.nan for *_, v in lines])
        ok = head == ["date", "latitude", "longitude", "ndsi_snow_cover"] and [l[0] for l in lines] == [str(t)[:10] for t in ds["time"].values] \
            and all((float(l[1]), float(l[2])) == (lat, lon) for l in lines) and np.array_equal(got, values[:, row, col].astype("float64"), equal_nan=True)
        problems += [] if ok else [f"pixel at row {row}, column {col}"]
    step(f"{label} pixel-csv", problems, "3 pixels, line for line")

    snow = {"threshold": 0.2, "intercept": 0.25, "slope": 0.89}
    series = json.loads(call("region", str(store), json.dumps(snow)))
    out = tmp / f"{store.stem}_region.csv"
    call("region", str(store), json.dumps(snow), str(out))
    with open(out, newline="") as file:
        head, *lines = list(csv.reader(file))
    num = lambda text: float(text) if text else None
    ok = head == ["date", "mean_ndsi_snow_cover", "area_with_value_km2", "area_under_snow_km2", "share_under_snow_percent"] \
        and [l[0] for l in lines] == [str(t)[:10] for t in ds["time"].values] \
        and [num(l[1]) for l in lines] == series["mean"] and [float(l[2]) for l in lines] == series["valued_km2"] and [float(l[3]) for l in lines] == series["snow_km2"]
    step(f"{label} region csv", [] if ok else ["the CSV differs from the series"], f"{len(lines)} days, as the JSON series")


first = None
for i, fixture in enumerate(a.fixtures):
    store = make(fixture, "float16")
    first = first or store
    check(store, fixture)
    if i == 0:
        check(make(fixture, "uint8"), f"{fixture} uint8")

# rows from south to north: the same days, written with xarray in that order
ds = xr.open_zarr(first, consolidated=True)
south_first = ds.isel(lat=slice(None, None, -1))
for variable in south_first.variables.values():
    variable.encoding = {key: variable.encoding[key] for key in ("dtype", "units", "calendar") if key in variable.encoding}
south_first.to_zarr(tmp / "south_first.zarr", zarr_format=3, consolidated=True)
step("rows from south to north", geotiff(tmp / "south_first.zarr", 0, 9, ds, ds["NDSI_Snow_Cover"].values), "the file is north-first, as from its twin")

# refusals
n = ds.sizes["time"]
refused = {
    "days that are not there": ("geotiff", str(first), "0", str(n), str(tmp / "no1.tif")),
    "the last day before the first": ("geotiff", str(first), "5", "3", str(tmp / "no2.tif")),
    "a float64 store": ("geotiff", str(make(a.fixtures[-1], "float64")), "0", "0", str(tmp / "no3.tif")),
    "NetCDF of days that are not there": ("netcdf", str(first), "0", str(n), str(tmp / "no5.nc")),
    "a place outside the grid": ("pixel-csv", str(first), "170.0", "-80.0", str(tmp / "no4.csv")),
}
problems = []
for what, args in refused.items():
    done = subprocess.run([a.bin, *args], capture_output=True, text=True)
    problems += [] if done.returncode != 0 and done.stderr.strip() and not Path(args[-1]).exists() else [f"{what}: {'accepted' if done.returncode == 0 else 'a file was left behind'}"]
step("refusals", problems, f"{len(refused)} refused, no file left")

shutil.rmtree(tmp, ignore_errors=True)
sys.exit(1 if failed else 0)

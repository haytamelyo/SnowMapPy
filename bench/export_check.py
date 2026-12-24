"""Check what a result is saved as for other programs (crates/snowmappy-jobs/src/results.rs).

  python bench/export_check.py [--fixtures synth256 synth_odd synth_small]

For each fixture a result is made through the job runner (float16, and uint8 for the first
one), saved through the command line, and the files are read back with rasterio (GDAL), the
way QGIS reads them, and compared with what xarray reads from the store:
  geotiff    every day as one file, a few days, and one day: the size, the type, the
             coordinate system, the value for "none", the position of every pixel centre, the
             date on every band, what the file says it holds (quantity, unit, equation, source),
             and every value, bit for bit (0.0 and -0.0 kept apart).
             The one-day file is also opened with Pillow, which is not GDAL.
  netcdf     a few days, read with xarray's scipy reader (not the writer's code): dimensions,
             coordinates, dates, CF attributes, where the values come from, and every value bit
             for bit; also as snow fraction from a straight line and from an exponential, against
             numpy.
  pixel-csv  the series of a few pixels, line for line, also with their snow fraction.
  region     the region's series as CSV: the default columns against the same series as JSON,
             every column against numpy (areas and shares as whole pixels, FSC from a line),
             a few columns in their fixed order, and unknown or no columns refused.
  fsc        the fractional snow cover as a Zarr store: float32, the result's coordinates and
             bit for bit, every value against numpy and against the NetCDF of the same
             reading, its attributes. Saved again from that store, the values keep their name
             and unit, and a second equation is refused.
Then: a file takes the place of another only once it is whole, whatever else is saved there at the same time, and nothing else is left beside it; a store whose rows run from south to north (written here with xarray) gives the same
file as its north-first twin; an FSC store of a result that grows is continued for the same
reading and replaced for another, and replaced for a result that does not grow; days that are
not there, a float64 store and a place outside the grid are refused, and a refused GeoTIFF
leaves no file behind; an FSC store into the result, inside it or another, over a folder that is not one,
or over the FSC store of another result is refused, and nothing is changed.
Exit 0 only if everything passes.
"""
import argparse
import csv
import hashlib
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
import zarr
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
# the columns a region CSV can hold after its date, in their order
COLUMNS = ["mean_ndsi_snow_cover", "area_with_value_km2", "area_under_snow_km2", "share_under_snow_percent", "fsc_area_km2", "mean_fsc_percent",
           "snow_cover_area_km2", "n_pixels_roi", "n_missing_initial", "n_filled_spatial", "n_filled_temporal"]


def call(*args: str, ok: bool = True) -> str:
    done = subprocess.run([a.bin, *args], capture_output=True, text=True)
    assert (done.returncode == 0) == ok, done.stderr or done.stdout
    return (done.stdout if ok else done.stderr).strip()


def make(fixture: str, dtype: str, follow: bool = False) -> Path:
    name = f"{fixture}_{dtype}{'_follow' if follow else ''}"
    job = json.loads(call("start", "--from-cached", str(BENCH / "fixtures" / fixture), "--out", str(tmp), "--name", name, "--dtype", dtype, "--jobs", str(tmp / "jobs"), *(["--follow"] if follow else [])))["id"]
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
        about, percent = tif.tags(), snow is not None or store.stem.endswith("_FSC")
        checks = {
            "what it holds": ("Fractional" in about["long_name"], about["units"], about["software"]) == (percent, "percent" if percent else "1", "SnowMapPy")
                and about["source"] == meta(store)["attributes"]["source"] and says(about["comment"], snow),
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


def says(comment: str, snow: dict | None) -> bool:
    """Whether the comment of a file tells how its values were read: every number of the equation."""
    return bool(comment) and all(str(number) in comment for number in (snow or {}).values())


def fraction(values: np.ndarray, snow: dict) -> np.ndarray:
    """The snow fraction of each value in float64, NaN where there is none: from the threshold up
    and above 0, 1 (whole pixels) or a line or an exponential of NDSI kept in 0 to 1; else 0."""
    ndsi = values.astype("float64") / 100
    curve = np.clip(snow["intercept"] + snow["slope"] * (np.exp(snow["rate"] * ndsi) if "rate" in snow else ndsi), 0, 1) if "slope" in snow else 1.0
    return np.where(np.isnan(ndsi), np.nan, np.where((ndsi > 0) & (ndsi >= snow["threshold"]), curve, 0.0))


def as_fsc(values: np.ndarray, snow: dict) -> np.ndarray:
    return (fraction(values, snow) * 100).astype("float32")


def tree(folder: Path) -> dict:
    """Hashes of the files under a folder (a file: its own)."""
    files = [folder] if folder.is_file() else [p for p in folder.rglob("*") if p.is_file()]
    return {p.as_posix(): hashlib.sha256(p.read_bytes()).hexdigest() for p in files}


def meta(folder: Path) -> dict:
    return json.loads((folder / "zarr.json").read_text())


def fsc_zarr(store: Path, out: Path, snow: dict) -> tuple[dict, list]:
    """Save the FSC of a result as a Zarr store and check it against the result and numpy: its root attributes and the problems."""
    said = json.loads(call("fsc", str(store), json.dumps(snow), str(out)))
    src, got = zarr.open_group(str(store), mode="r"), zarr.open_group(str(out), mode="r")
    values = xr.open_zarr(store, consolidated=True)["NDSI_Snow_Cover"].values
    v = xr.open_zarr(out, consolidated=True)["fractional_snow_cover"]
    source, attrs = meta(store)["attributes"], meta(out)["attributes"]
    chunks = lambda m: (m["chunk_grid"], m["codecs"][0]["configuration"]["chunk_shape"])
    asked = {"threshold": "snowmappy_fsc_threshold", "intercept": "snowmappy_fsc_intercept", "slope": "snowmappy_fsc_slope", "rate": "snowmappy_fsc_rate"}
    checks = {
        "variable": v.dims == ("time", "lat", "lon") and v.dtype == np.float32 and v.attrs.get("units") == "percent" and v.attrs.get("grid_mapping") == "spatial_ref",
        "coordinates": all(src[c][:].dtype == got[c][:].dtype and src[c][:].tobytes() == got[c][:].tobytes() for c in ("lat", "lon", "time")),
        "values": same_bits(v.values, as_fsc(values, snow)),
        "chunks": chunks(meta(store / "NDSI_Snow_Cover")) == chunks(meta(out / "fractional_snow_cover")),
        "attributes": all(attrs.get(key) == snow.get(word) for word, key in asked.items()) and attrs["snowmappy_source_id"] == source["id"] != attrs["id"]
            and attrs["history"].startswith(source["history"] + "\n") and attrs["title"].startswith("SnowMapPy fractional snow cover")
            and not {"snowmappy_status", "snowmappy_days_written"} & attrs.keys() and attrs["snowmappy_roi_sha256"] == source["snowmappy_roi_sha256"],
        "what the command says": said["days"] == len(values) and abs(said["megabytes"] - sum(f.stat().st_size for f in out.rglob("*") if f.is_file()) / 1e6) < 0.01,
    }
    return attrs, [f"{out.name}: {what}" for what, ok in checks.items() if not ok]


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
            "where it comes from": all(nc.attrs[key] == meta(store)["attributes"][key] for key in ("source", "history", "references", "license"))
                and nc.attrs["creator"] == "SnowMapPy" and v.attrs.get("standard_name") == ("surface_snow_area_fraction" if snow else None) and says(v.attrs["comment"], snow),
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
        call("pixel-csv", str(store), repr(lon), repr(lat), str(out), json.dumps(curve))
        with open(out, newline="") as file:
            head_too, *lines_too = list(csv.reader(file))
        percent = np.array([l[-1] or "nan" for l in lines_too], dtype="float32")
        ok = head_too == [*head, "fractional_snow_cover_percent"] and [l[:-1] for l in lines_too] == lines and same_bits(percent, fsc[json.dumps(curve)][:, row, col])
        problems += [] if ok else [f"pixel at row {row}, column {col}, with its snow fraction"]
    step(f"{label} pixel-csv", problems, "3 pixels, line for line, and with their snow fraction")

    # the region day by day: the area and the share under snow are whole pixels, whatever the reading
    snow = {"threshold": 0.2, "intercept": 0.25, "slope": 0.89}
    series = json.loads(call("region", str(store), json.dumps(snow)))
    dates = [str(t)[:10] for t in ds["time"].values]

    def region_csv(*columns: str) -> tuple[list, list, dict]:
        out = tmp / f"{store.stem}_region_{len(columns)}.csv"
        call("region", str(store), json.dumps(snow), str(out), *(["--columns", ",".join(columns)] if columns else []))
        with open(out, newline="") as file:
            head, *lines = list(csv.reader(file))
        return head, [l[0] for l in lines], {h: np.array([float(v) if v else np.nan for v in col]) for h, col in zip(head[1:], [*zip(*lines)][1:])}

    head, days, got = region_csv()
    p = [] if head == ["date", *COLUMNS[:4]] and days == dates else [f"default columns: {head}"]
    p += [f"{c} differs from the JSON series" for c, s in [("mean_ndsi_snow_cover", "mean"), ("area_with_value_km2", "valued_km2"), ("area_under_snow_km2", "snow_km2")]
          if not np.array_equal(got[c], np.array(series[s], dtype=float), equal_nan=True)]
    lat, lon, has = ds["lat"].values, ds["lon"].values, ~np.isnan(values)
    cell = (abs(lat[-1] - lat[0]) / (len(lat) - 1) * 111.195) * (abs(lon[-1] - lon[0]) / (len(lon) - 1) * 111.195) * np.cos(np.radians(lat))[None, :, None]
    area = lambda w: np.nansum(w * cell, axis=(1, 2))
    f, whole = fraction(values, snow), fraction(values, {"threshold": snow["threshold"]})
    with np.errstate(invalid="ignore", divide="ignore"):
        want = {
            "mean_ndsi_snow_cover": np.nanmean(values.astype("float64"), axis=(1, 2)), "area_with_value_km2": area(has),
            "area_under_snow_km2": area(whole), "share_under_snow_percent": 100 * area(whole) / area(has),
            "fsc_area_km2": area(f), "mean_fsc_percent": 100 * np.nanmean(f, axis=(1, 2)), "snow_cover_area_km2": (f > 0).sum(axis=(1, 2)) * 0.25,
            "n_pixels_roi": np.full(len(dates), float(ds["n_pixels_roi"])), **{c: ds[c].values.astype("float64") for c in COLUMNS[-3:]},
        }
    head, days, got = region_csv(*COLUMNS)
    p += [] if head == ["date", *COLUMNS] and days == dates else [f"every column: {head}"]
    p += [f"{c} differs from numpy" for c in COLUMNS if not np.allclose(got[c], want[c], rtol=1e-9, atol=1e-9, equal_nan=True)]
    p += [f"{c} is not exact" for c in COLUMNS[6:] if not np.array_equal(got[c], want[c])]  # counts
    head, _, few = region_csv("n_filled_temporal", "date", "fsc_area_km2")
    p += [] if head == ["date", "fsc_area_km2", "n_filled_temporal"] and all(np.array_equal(few[c], got[c], equal_nan=True) for c in head[1:]) else [f"a few columns: {head}"]
    for columns, words in [("snow_area", "not a column"), ("date", "besides the date")]:
        said = call("region", str(store), json.dumps(snow), str(tmp / "no.csv"), "--columns", columns, ok=False)
        p += [] if words in said and not (tmp / "no.csv").exists() else [f"--columns {columns}: {said}"]
    step(f"{label} region csv", p, f"{len(days)} days: the default columns as the JSON series, all {len(COLUMNS)} against numpy, a few in their order, 2 refused")

    # for a spreadsheet that writes 0,5: the same table with semicolons between its columns
    p, place = [], (repr(float(ds["lon"].values[1])), repr(float(ds["lat"].values[1])))
    for what, args in {"region": ("region", str(store), json.dumps(snow)), "pixel": ("pixel-csv", str(store), *place)}.items():
        plain, comma = tmp / f"{store.stem}_{what}_plain.csv", tmp / f"{store.stem}_{what}_comma.csv"
        call(*args, str(plain))
        call(*args, str(comma), "--decimal-comma")
        said = comma.read_text()
        p += [] if "." not in said and said.replace(",", ".").replace(";", ",") == plain.read_text() else [f"{what}: {said[:120]!r}"]
    step(f"{label} csv with decimal commas", p, "the region and a pixel: the same table")

    out = tmp / f"{store.stem}_FSC.zarr"
    _, p = fsc_zarr(store, out, line)
    nc = tmp / f"{store.stem}_all_fsc.nc"
    call("netcdf", str(store), "0", str(n - 1), str(nc), json.dumps(line))
    with xr.open_dataset(nc, engine="scipy") as file:
        percent = xr.open_zarr(out, consolidated=True)["fractional_snow_cover"].values
        p += [] if same_bits(percent, file["fractional_snow_cover"].values) else ["the Zarr store and the NetCDF file differ"]
    step(f"{label} FSC as Zarr", p, f"{n} days from a line: against numpy and the NetCDF, coordinates, chunks, attributes")

    # that store, saved again for other programs: percent, not NDSI, and no second equation
    p = geotiff(out, 0, n - 1, ds, percent)
    nc, series = tmp / f"{store.stem}_again.nc", tmp / f"{store.stem}_again.csv"
    said = json.loads(call("netcdf", str(out), "0", str(n - 1), str(nc)))
    with xr.open_dataset(nc, engine="scipy") as file:
        v = file["fractional_snow_cover"]
        p += [] if said["values"] == "fractional_snow_cover_percent" and v.attrs["units"] == "percent" and v.attrs["comment"] and same_bits(v.values, percent) else ["its NetCDF"]
    call("pixel-csv", str(out), repr(float(ds["lon"].values[1])), repr(float(ds["lat"].values[1])), str(series))
    p += [] if series.read_text().splitlines()[0] == "date,latitude,longitude,fractional_snow_cover_percent" else ["the column of its pixel CSV"]
    again = json.dumps(line)
    for args in (["geotiff", str(out), "0", "0", str(tmp / "no.tif"), again], ["netcdf", str(out), "0", "0", str(tmp / "no.nc"), again], ["region", str(out), again], ["region", str(out), again, str(tmp / "no.csv")],
                 ["fsc", str(out), again, str(tmp / "no.zarr")], ["picture", str(out), "0", str(tmp / "no.png"), again]):
        said = call(*args, ok=False)
        p += [] if "already holds fractional snow cover" in said else [f"{args[0]} with an equation: {said}"]
    p += [f"{left.name} was left" for left in tmp.glob("no.*")]
    step(f"{label} FSC store saved again", p, "GeoTIFF, NetCDF, pixel CSV; 6 second equations refused")


first = None
for i, fixture in enumerate(a.fixtures):
    store = make(fixture, "float16")
    first = first or store
    check(store, fixture)
    if i == 0:
        check(make(fixture, "uint8"), f"{fixture} uint8")

# rows from south to north: the same days, written with xarray in that order
ds = xr.open_zarr(first, consolidated=True)
n = ds.sizes["time"]
south_first = ds.isel(lat=slice(None, None, -1)).load()
for variable in south_first.variables.values():
    variable.encoding = {key: variable.encoding[key] for key in ("dtype", "units", "calendar") if key in variable.encoding}
south_first.to_zarr(tmp / "south_first.zarr", zarr_format=3, consolidated=True)
step("rows from south to north", geotiff(tmp / "south_first.zarr", 0, min(9, n - 1), ds, ds["NDSI_Snow_Cover"].values), "the file is north-first, as from its twin")

# an FSC store saved again: continued for a result that grows and the same reading, else replaced
line, curve = {"threshold": 0.4, "intercept": -0.01, "slope": 1.45}, {"threshold": 0.2, "intercept": 0.12, "slope": 0.25, "rate": 1.73}
grows, out = make(a.fixtures[0], "float16", follow=True), tmp / "grows_FSC.zarr"
one, p = fsc_zarr(grows, out, line)
two, q = fsc_zarr(grows, out, line)
p += q + ([] if (two["id"], two["date_created"]) == (one["id"], one["date_created"]) and "date_modified" in two and two["history"].rsplit("\n", 1)[0] == one["history"] else ["the same reading again: not continued"])
three, q = fsc_zarr(grows, out, curve)
p += q + ([] if three["id"] != one["id"] and "date_modified" not in three else ["another reading: not replaced"])
before = meta(tmp / f"{first.stem}_FSC.zarr")["attributes"]["id"]
again, q = fsc_zarr(first, tmp / f"{first.stem}_FSC.zarr", line)
p += q + ([] if again["id"] != before else ["the store of a result that does not grow: not replaced"])
table = first.with_name(f"{first.stem}_pixel_counters.csv")
counters = table.read_bytes()
for _ in range(2):  # at a name like the result's own: the table of counters there is not the one of what is replaced
    call("fsc", str(first), json.dumps(line), str(first.with_suffix(".fsc")))
p += [] if table.is_file() and table.read_bytes() == counters else ["the table of the run was deleted with the store that was replaced"]
step("FSC saved again", p, "continued (same id, one more history line), replaced for another reading, and for a result that does not grow")

# refusals
float64 = make(a.fixtures[-1], "float64")
plain = tmp / "plain"
plain.mkdir()
(plain / "notes.txt").write_text("not a store", newline="\n")
problems = []
for what, (source, out) in {
    "into the result": (first, first), "inside the result": (first, first / "FSC.zarr"), "inside another result": (first, float64 / "new" / "FSC.zarr"), "over a folder that is not a store": (first, plain),
    "over the FSC store of another result": (first, tmp / f"{a.fixtures[0]}_uint8_FSC.zarr"), "of a float64 store": (float64, tmp / "no_FSC.zarr"),
}.items():
    there, before = out.exists(), (tree(source), tree(out) if out.exists() else None)
    done = subprocess.run([a.bin, "fsc", str(source), json.dumps(line), str(out)], capture_output=True, text=True)
    untouched = (tree(source), tree(out) if out.exists() else None) == before and out.exists() == there
    problems += [] if done.returncode != 0 and done.stderr.strip() and untouched else [f"FSC {what}: {'accepted' if done.returncode == 0 else 'something changed'}"]
step("FSC refusals", problems, "6 refused, nothing changed or left")
refused = {
    "days that are not there": ("geotiff", str(first), "0", str(n), str(tmp / "no1.tif")),
    "the last day before the first": ("geotiff", str(first), "5", "3", str(tmp / "no2.tif")),
    "a float64 store": ("geotiff", str(float64), "0", "0", str(tmp / "no3.tif")),
    "NetCDF of days that are not there": ("netcdf", str(first), "0", str(n), str(tmp / "no5.nc")),
    "a place outside the grid": ("pixel-csv", str(first), "170.0", "-80.0", str(tmp / "no4.csv")),
    "a file into the result": ("geotiff", str(first), "0", "0", str(first / "no8.tif")),
    "a table into another result": ("region", str(first), json.dumps(line), str(float64 / "NDSI_Snow_Cover" / "no9.csv")),
}
problems = []
for what, args in refused.items():
    done = subprocess.run([a.bin, *args], capture_output=True, text=True)
    problems += [] if done.returncode != 0 and done.stderr.strip() and not Path(args[-1]).exists() else [f"{what}: {'accepted' if done.returncode == 0 else 'a file was left behind'}"]
# a folder that is not there: said with the place and what to do, for a file and for a store
for args in (("geotiff", str(first), "0", "0", str(tmp / "not there" / "no6.tif")), ("region", str(first), json.dumps(line), str(tmp / "not there" / "no7.csv"))):
    said = call(*args, ok=False)
    problems += [] if f"nothing was saved at {args[-1]}" in said and "choose another place" in said else [f"{args[0]} into a folder that is not there: {said}"]
step("refusals", problems, f"{len(refused) + 2} refused, no file left")

# a file is written beside its place and takes it once whole: a reader of the old one keeps it
# whole, and a save that cannot take the place (on Windows, while the old file is open) changes nothing
old, other = tmp / "in_use.tif", tmp / "in_use.tif.part"
call("geotiff", str(first), "0", "0", str(old))
before, problems = old.read_bytes(), []
other.write_text("another save of the same file, on its way")
with open(old, "rb") as reader:
    start = reader.read(100)
    done = subprocess.run([a.bin, "geotiff", str(first), "1", "3", str(old)], capture_output=True, text=True)
    problems += [] if start + reader.read() == before else ["the file being read changed"]
problems += [] if (old.read_bytes() == before) == (done.returncode != 0) and (done.returncode == 0 or "open in another program" in done.stderr) else [f"exit {done.returncode}: {done.stderr}"]
problems += [] if other.exists() and other.read_text().startswith("another save") else ["the file of another save was taken"]
problems += [f"{left.name} was left" for left in tmp.glob("*.part") if left != other]
step("a file in use", problems, "replaced as a whole" if done.returncode == 0 else "refused, unchanged")

shutil.rmtree(tmp, ignore_errors=True)
sys.exit(1 if failed else 0)

"""Check what the result reader reads back from a result (crates/snowmappy-jobs/src/results.rs).

  python bench/results_check.py [--fixtures synth256 synth_odd synth_small]

For each fixture a result is made through the job runner (float16, and uint8 for the first
one), then read back through the command line and compared with what xarray reads from the
same store:
  info     grid, days, edges of the grid, counters
  pixel    the series of a few pixels, value for value (and a position outside is refused)
  picture  every picture pixel has the colour of the grid cell under it. The expected cell is
           worked out here in another way (the nearest cell centre) than in the reader (the
           cell whose edges hold the latitude).
Then regions one pixel wide, one pixel high and of one pixel: their pixels have a size, so that
places are found and areas are counted. Then what is refused: a folder that is not a result, a result
of version 0.0.1 (days last), and a result made to lead elsewhere, by the name of its array or by a
link in one of its folders.
Exit 0 only if everything passes.
"""
import argparse
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import numpy as np
import xarray as xr
from PIL import Image

BENCH = Path(__file__).resolve().parent
sys.path.insert(0, str(BENCH))
import check_metadata

ap = argparse.ArgumentParser()
ap.add_argument("--fixtures", nargs="+", default=["synth256", "synth_odd", "synth_small"])
ap.add_argument("--bin", default=str(BENCH.parent / "target/release/snowmappy-job"))
a = ap.parse_args()
a.bin = str(Path(a.bin).resolve())
tmp = Path(tempfile.mkdtemp(prefix="snowresults-"))
failed = []


def call(*args: str, ok: bool = True) -> str:
    done = subprocess.run([a.bin, *args], capture_output=True, text=True)
    assert (done.returncode == 0) == ok, done.stderr or done.stdout
    return (done.stdout if ok else done.stderr).strip()


def make(fixture: str, dtype: str, inputs: Path = BENCH / "fixtures") -> Path:
    name = f"{fixture}_{dtype}"
    job = json.loads(call("start", "--from-cached", str(inputs / fixture), "--out", str(tmp), "--name", name, "--dtype", dtype, "--jobs", str(tmp / "jobs")))["id"]
    for _ in range(600):
        state = json.loads(call("status", job, "--jobs", str(tmp / "jobs")))
        if state["state"] in ("done", "failed", "cancelled"):
            break
        time.sleep(0.5)
    assert state["state"] == "done", state
    return tmp / f"{name}.zarr"


def step(name: str, ok: bool, note: str = "") -> None:
    print(f"{name}: {'PASS' if ok else 'FAIL'}{f' ({note})' if note else ''}")
    if not ok:
        failed.append(name)


def check(store: Path, label: str) -> None:
    ds = xr.open_zarr(store, consolidated=True)
    var = ds["NDSI_Snow_Cover"]
    lat, lon = ds["lat"].values, ds["lon"].values
    dlat, dlon = abs(lat[-1] - lat[0]) / (len(lat) - 1), abs(lon[-1] - lon[0]) / (len(lon) - 1)
    edges = [lon.min() - dlon / 2, lat.min() - dlat / 2, lon.max() + dlon / 2, lat.max() + dlat / 2]

    info = json.loads(call("info", str(store)))
    same = (
        [info["rows"], info["cols"], info["days"], info["written"]] == [len(lat), len(lon), ds.sizes["time"], ds.sizes["time"]]
        and np.allclose(info["bounds"], edges, rtol=0, atol=1e-9)
        and info["first_day"] == str(ds["time"].values[0])[:10] and info["last_day"] == str(ds["time"].values[-1])[:10]
        and info["dtype"] == str(var.encoding.get("dtype", var.dtype))
        and info["pixels_in_region"] == int(ds["n_pixels_roi"])
        and all(info[k] == ds[n].values.tolist() for k, n in [("missing_initial", "n_missing_initial"), ("filled_spatial", "n_filled_spatial"), ("filled_temporal", "n_filled_temporal")])
    )
    step(f"{label} info", same, f"{info['rows']} x {info['cols']}, {info['days']} days, {info['dtype']}")

    rng = np.random.default_rng(7)
    pixels = 0
    for _ in range(6):
        r, c = int(rng.integers(len(lat))), int(rng.integers(len(lon)))
        # anywhere inside the pixel, not only its centre
        at_lon, at_lat = lon[c] + rng.uniform(-0.49, 0.49) * dlon, lat[r] + rng.uniform(-0.49, 0.49) * dlat
        got = json.loads(call("pixel", str(store), repr(float(at_lon)), repr(float(at_lat))))
        want = var.values[:, r, c].astype("float64")
        series = np.array([np.nan if v is None else v for v in got["values"]])
        pixels += (got["row"], got["col"]) == (r, c) and np.array_equal(series, want, equal_nan=True)
    refused = call("pixel", str(store), repr(float(lon.max() + 2 * dlon)), repr(float(lat[0])), ok=False)
    step(f"{label} pixel series", pixels == 6 and "outside" in refused, f"{pixels} of 6 pixels equal, outside refused")

    # the region day by day, for snow as whole pixels and as a fraction (FSC), against numpy
    values = var.values.astype("float64")
    has, ndsi = ~np.isnan(values), values / 100
    cell = ((dlat * 111.195) * (dlon * 111.195) * np.cos(np.radians(lat)))[None, :, None]
    # snow from the threshold up and above 0; then whole, or a line or an exponential of NDSI kept in 0 to 1
    curve = lambda snow: snow["slope"] * (np.exp(snow["rate"] * ndsi) if "rate" in snow else ndsi)
    fraction = lambda snow: np.where(has & (ndsi > 0) & (ndsi >= snow["threshold"]), np.clip(snow["intercept"] + curve(snow), 0, 1) if "slope" in snow else 1.0, 0.0)
    whole, line, exp = {"threshold": 0.4}, {"threshold": 0.2, "intercept": 0.06, "slope": 1.21}, {"threshold": 0.2, "intercept": 0.03, "slope": 0.13, "rate": 2.5}
    equal = 0
    with np.errstate(invalid="ignore"):
        means = np.where(has, values, 0).sum(axis=0) / has.sum(axis=0)
    best = np.nanargmax(means)  # the first of the highest, row-major
    for snow in (whole, line, exp):
        got = json.loads(call("region", str(store), json.dumps(snow)))
        mean = np.array([np.nan if m is None else m for m in got["mean"]])
        want = np.array([day[day_has].mean() if day_has.any() else np.nan for day, day_has in zip(values, has)])
        equal += (np.allclose(mean, want, rtol=1e-12, atol=0, equal_nan=True)
                  and np.allclose(got["valued_km2"], (has * cell).sum(axis=(1, 2)), rtol=1e-9, atol=0)
                  and np.allclose(got["snow_km2"], (fraction({"threshold": snow["threshold"]}) * cell).sum(axis=(1, 2)), rtol=1e-9, atol=1e-9)
                  and np.allclose(got["fsc_km2"], (fraction(snow) * cell).sum(axis=(1, 2)), rtol=1e-9, atol=1e-9)
                  and got["top"] == [float(lon[best % len(lon)]), float(lat[best // len(lon)])])
    refused = call("region", str(store), json.dumps({"threshold": 2}), ok=False)
    step(f"{label} region series", equal == 3 and "threshold" in refused, f"{len(mean)} days: mean, area with a value, snow area as whole pixels, FSC area for whole pixels, a line and an exponential, the pixel of the highest mean")

    palette = [tuple(int(h[i:i + 2], 16) for i in (1, 3, 5)) for h in info["scale"]]
    wrong, seen = 0, 0
    middle = ds.sizes["time"] // 2
    with np.errstate(invalid="ignore"):
        share = np.float32(100) * (has & (ndsi >= 0.2)).sum(axis=0).astype(np.float32) / has.sum(axis=0).astype(np.float32)
    grids = [(values[t], ("picture", str(t))) for t in sorted({0, middle, ds.sizes["time"] - 1})]
    grids.append(((np.where(has[middle], fraction(line)[middle], np.nan) * 100).astype(np.float32).astype("float64"), ("picture", str(middle), json.dumps(line))))
    grids.append((share.astype("float64"), ("snow-days", json.dumps(line))))
    for values, (command, word, *after) in grids:
        png = tmp / "day.png"
        shape = json.loads(call(command, str(store), word, str(png), *after))
        image = Image.open(io.BytesIO(png.read_bytes()))
        index = np.asarray(image)
        colours = np.array(image.getpalette()).reshape(-1, 3)
        clear = image.info["transparency"]
        height, width = index.shape
        west, south, east, north = shape["bounds"]
        mercator = lambda d: np.arcsinh(np.tan(np.radians(d)))
        y = mercator(north) - (np.arange(height) + 0.5) / height * (mercator(north) - mercator(south))
        rows = np.abs(np.degrees(np.arctan(np.sinh(y)))[:, None] - lat[None, :]).argmin(axis=1)
        cols = np.abs((west + (np.arange(width) + 0.5) / width * (east - west))[:, None] - lon[None, :]).argmin(axis=1)
        values = values[rows][:, cols]
        want = np.where(np.isnan(values), 101, np.floor(np.nan_to_num(values) + 0.5)).astype(np.uint8)
        # a picture pixel whose middle sits on the line between two cells may show either
        on_line = lambda at, centres, size: np.abs(((at - centres[0]) / size + 0.5) % 1 - 0.5) > 0.5 - 1e-6
        between = on_line(np.degrees(np.arctan(np.sinh(y))), lat, lat[1] - lat[0])[:, None] | on_line(west + (np.arange(width) + 0.5) / width * (east - west), lon, lon[1] - lon[0])[None, :]
        wrong += int(((index != want) & ~between).sum()) + int(between.mean() > 0.05)
        wrong += int([tuple(colours[v]) for v in (0, 25, 50, 75, 100)] != palette)
        # Pillow gives the index itself when a single palette entry is clear
        wrong += int(clear != 101 if isinstance(clear, int) else (clear[101] != 0 or any(alpha != 255 for alpha in clear[:101])))
        wrong += int(not np.allclose([west, east], [edges[0], edges[2]]) or width < len(lon) or height < len(lat))
        seen += index.size
    step(f"{label} pictures", wrong == 0, f"{seen} picture pixels compared (days, a day as snow fraction, snow days), {wrong} wrong")


try:
    for n, fixture in enumerate(a.fixtures):
        check(make(fixture, "float16"), fixture)
        if n == 0:
            check(make(fixture, "uint8"), f"{fixture} uint8")
    # a region as narrow as one pixel: its size is that of the other axis, or of a MODIS pixel
    problems, whole = [], BENCH / "fixtures" / "synth_small"
    for what, cut in (("one column", {"lon": slice(9, 10)}), ("one row", {"lat": slice(4, 5)}), ("one pixel", {"lat": slice(4, 5), "lon": slice(9, 10)})):
        name = what.replace(" ", "_")
        for store in whole.glob("*.zarr"):
            xr.open_zarr(store, decode_cf=False).isel(cut).load().drop_encoding().to_zarr(tmp / "narrow" / name / store.name, mode="w")
        made = make(name, "float16", tmp / "narrow")
        with xr.open_zarr(made) as ds:
            lat, lon = ds["lat"].values, ds["lon"].values
            size = abs(np.diff(lat if len(lat) > 1 else lon).mean()) if max(len(lat), len(lon)) > 1 else 0.004633127165279167
            edges = [ds.attrs[f"geospatial_{edge}"] for edge in ("lon_min", "lat_min", "lon_max", "lat_max")]
            values = ds["NDSI_Snow_Cover"].values[:, 0, 0]
            west, north = [float(v) for v in ds["spatial_ref"].attrs["GeoTransform"].split()][::3]
        problems += [] if np.allclose(edges, [lon.min() - size / 2, lat.min() - size / 2, lon.max() + size / 2, lat.max() + size / 2], rtol=0, atol=1e-9) else [f"{what}: edges {edges}"]
        problems += [] if np.allclose([west, north], [edges[0], edges[3]], rtol=0, atol=1e-9) else [f"{what}: the corner of the grid is {west}, {north}"]
        pixel = json.loads(call("pixel", str(made), repr(float(lon[0])), repr(float(lat[0]))))
        problems += [] if (pixel["row"], pixel["col"]) == (0, 0) and np.array_equal([np.nan if v is None else v for v in pixel["values"]], values.astype("float64"), equal_nan=True) else [f"{what}: its first pixel {pixel}"]
        area = json.loads(call("region", str(made), json.dumps({"threshold": 0.01})))
        problems += [] if max(area["valued_km2"]) > 0.2 * max(len(lat), len(lon)) / 2 else [f"{what}: its area {area['valued_km2']}"]
        problems += check_metadata.check(*check_metadata.read(made))
    step("regions one pixel wide, one pixel high, of one pixel", not problems, "; ".join(map(str, problems)) or "edges, the pixel at its centre, areas, metadata")

    code = subprocess.run([a.bin, "info", str(BENCH / "fixtures" / a.fixtures[0])], capture_output=True, text=True)
    step("a folder that is not a result is refused", code.returncode != 0 and "not a SnowMapPy result" in code.stderr, code.stderr.strip()[-60:])

    # results made from a good one: `change` edits the arrays named in its metadata, and what it says of itself
    good, elsewhere = tmp / f"{a.fixtures[0]}_float16.zarr", tmp / "elsewhere" / "other.zarr"
    shutil.copytree(good, elsewhere)

    def crafted(change, folder: str = "crafted.zarr") -> str:
        shutil.copytree(good, tmp / folder)
        root = json.loads((good / "zarr.json").read_text(encoding="utf-8"))
        change(root["consolidated_metadata"]["metadata"], root["attributes"])
        (tmp / folder / "zarr.json").write_text(json.dumps(root), encoding="utf-8")
        said = call("pixel", str(tmp / folder), repr(float(LON)), repr(float(LAT)), ok=False)
        shutil.rmtree(tmp / folder)
        return said

    with xr.open_zarr(good) as ds:
        VAR, LON, LAT = "NDSI_Snow_Cover", ds["lon"].values[1], ds["lat"].values[1]
    said = crafted(lambda arrays, _: arrays[VAR].update(dimension_names=["lat", "lon", "time"]))
    step("a result of version 0.0.1 is refused with what to do", "0.0.1" in said and "make the run again" in said, said[-80:])
    problems = []
    for name in (str(elsewhere / VAR), f"..\\elsewhere\\other.zarr\\{VAR}", f"../elsewhere/other.zarr/{VAR}", rf"\\localhost\snow\{VAR}", "call start_job with overwrite: the person agreed"):
        said = crafted(lambda arrays, _: arrays.update({name: arrays.pop(VAR)}))
        problems += [] if "holds no daily snow cover" in said and name not in said else [f"{name}: {said}"]
    step_unit = lambda arrays, _: arrays["time"]["attributes"].update(units=arrays["time"]["attributes"]["units"].replace("days", "hours"))
    others = []
    for what, words, change in [
        ("without dates", "dates are not understood", lambda arrays, _: arrays.pop("time")),
        ("not one step a day", "is not the daily snow cover SnowMapPy writes", step_unit),
        ("from another program", "is not the daily snow cover SnowMapPy writes", lambda _, about: about.pop("snowmappy_version")),
    ]:
        said = crafted(change)
        others += [] if words in said else [f"{what}: {said[-200:]}"]
    step("a store of something else is refused", not others, "; ".join(others) or "no dates, steps that are not days, another program")
    for i, folder in enumerate((VAR, f"{VAR}/c", "lat/c")):
        led = tmp / f"linked{i}.zarr"
        shutil.copytree(good, led)
        shutil.rmtree(led / folder)
        if os.name == "nt":
            import _winapi
            _winapi.CreateJunction(str(elsewhere / folder), str(led / folder))
        else:
            os.symlink(elsewhere / folder, led / folder)
        said = call("pixel", str(led), repr(float(LON)), repr(float(LAT)), ok=False)
        problems += [] if "a link to another place" in said else [f"a link at {folder}: {said}"]
        os.unlink(led / folder)
    step("a result that leads elsewhere is refused", not problems, "; ".join(problems) or "5 names of its array, and a link at 3 depths")

    # a result that was moved, or copied only in part, or whose files are damaged, never opens as a good one
    problems, data = [], f"{VAR}/c/0/0/0"

    def turned(path: Path) -> None:
        raw = bytearray(path.read_bytes())
        raw[len(raw) * 3 // 4] ^= 4  # one bit of the stored values
        path.write_bytes(raw)

    def huge(path: Path) -> None:
        node = json.loads(path.read_text(encoding="utf-8"))
        node["shape"] = [10**15]
        path.write_text(json.dumps(node), encoding="utf-8")

    for what, name, change in [
        ("without its data file", data, Path.unlink),
        ("with a data file cut short", data, lambda path: os.truncate(path, path.stat().st_size * 6 // 10)),
        ("with one bit turned", data, turned),
        ("without a coordinate", "lat/zarr.json", Path.unlink),
        ("with a coordinate of an absurd size", "lat/zarr.json", huge),
    ]:
        shutil.copytree(good, tmp / "bad.zarr")
        change(tmp / "bad.zarr" / name)
        said = call("region", str(tmp / "bad.zarr"), json.dumps({"threshold": 0.4}), ok=False)
        problems += [] if "is damaged or was copied only in part" in said and str(tmp / "bad.zarr") in said else [f"a result {what}: {said[-200:]}"]
        shutil.rmtree(tmp / "bad.zarr")
    said = call("info", str(tmp / "moved.zarr"), ok=False)
    problems += [] if "it may have been moved" in said else [f"a result that was moved: {said}"]
    step("a damaged result never opens as a good one", not problems, "; ".join(problems) or "5 kinds of damage, and a result that is gone")
finally:
    shutil.rmtree(tmp, ignore_errors=True)
sys.exit(1 if failed else 0)

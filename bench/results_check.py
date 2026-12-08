"""Check what the app's map reads back from a result (crates/snowmappy-jobs/src/results.rs).

  .venv/Scripts/python bench/results_check.py [--fixtures synth256 synth_odd synth_small]

For each fixture a result is made through the job runner (float16, and uint8 for the first
one), then read back through the command line and compared with what xarray reads from the
same store:
  info     grid, days, edges of the grid, counters
  pixel    the series of a few pixels, value for value (and a position outside is refused)
  picture  every picture pixel has the colour of the grid cell under it. The expected cell is
           worked out here in another way (the nearest cell centre) than in the reader (the
           cell whose edges hold the latitude).
Exit 0 only if everything passes.
"""
import argparse
import io
import json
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

    palette = [tuple(int(h[i:i + 2], 16) for i in (1, 3, 5)) for h in info["scale"]]
    wrong, seen = 0, 0
    for t in sorted({0, ds.sizes["time"] // 2, ds.sizes["time"] - 1}):
        png = tmp / "day.png"
        shape = json.loads(call("picture", str(store), str(t), str(png)))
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
        values = var.values[t].astype("float64")[rows][:, cols]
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
    step(f"{label} pictures", wrong == 0, f"{seen} picture pixels compared, {wrong} wrong")


try:
    for n, fixture in enumerate(a.fixtures):
        check(make(fixture, "float16"), fixture)
        if n == 0:
            check(make(fixture, "uint8"), f"{fixture} uint8")
    code = subprocess.run([a.bin, "info", str(BENCH / "fixtures" / a.fixtures[0])], capture_output=True, text=True)
    step("a folder that is not a result is refused", code.returncode != 0 and "not a SnowMapPy result" in code.stderr, code.stderr.strip()[-60:])
finally:
    shutil.rmtree(tmp, ignore_errors=True)
sys.exit(1 if failed else 0)

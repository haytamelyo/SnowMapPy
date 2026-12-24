"""Check the public Python API of the new package against the reference's, on cached fixtures.

  python bench/api_check.py [fixture ...] [--ref-python PYTHON]

For each fixture (default: synth_small, synth_terra, synth_edge) x 9 option combinations, the same
call of `modis_time_series_cloud` is made with the reference (in its own venv) and with the new
package, on the same datasets. It checks that
  - the store written by the new package passes both output checks against the golden;
  - the returned dataset has the reference's dims, dtype (float64) and coordinates, and the
    values of the reference's saved store, bit for bit (NaN in the same places, same sign of
    zero); the reference itself returns the values from before the rounding to float16;
  - the returned counters dictionary is equal.
The same once per fixture for inputs whose days do not line up (values of a part of the period,
classes without one of the days, days out of order; days in the reverse order are refused). A
dataset returned earlier must refuse to show the values of a later run that replaced its store, or
of itself saved over that store, unless it was loaded first; a run that fails leaves an earlier
result of its name as it was, and nothing else; a name may hold a folder; and an output over one of
its own inputs is refused, the input untouched.
Once per fixture, `process_modis_ndsi_cloud` runs with the Earth Engine loader replaced by the
fixture, with and without `save_original_data`: both output checks again, and the saved originals must
hold the fixture's values; then the command line runs the same way. Before the fixtures, every name in `__all__` of the package and its
two subpackages must exist with the reference's signature. Exit 0 only if everything passes.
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
COMBOS = [(m, s) for m in ("nearest", "linear", "cubic") for s in ("old", "new", "none")]


def datasets(fixture: Path) -> list:
    """Terra, Aqua, Terra classes, Aqua classes, DEM: the argument order of the public function."""
    def load(name):
        p = fixture / f"{name}.zarr"
        return xr.open_zarr(p) if p.exists() else None

    return [load(n) for n in ("MOD", "MYD", "MOD_class", "MYD_class", "DEM")]


def uneven(data: list) -> dict:
    """The same inputs with days that do not line up between a sensor's values and its classes."""
    terra, aqua, terra_class, aqua_class, dem = data
    pick = lambda d, days: d and d.isel(time=days)
    n = terra.sizes["time"]
    swapped = [0, 2, 1, *range(3, n)]
    return {
        "part": [pick(terra, slice(1, -2)), pick(aqua, slice(1, -2)), terra_class, aqua_class, dem],
        "class_missing": [terra, aqua, pick(terra_class, [i for i in range(n) if i != 5]), aqua_class, dem],
        "out_of_order": [pick(terra, swapped), aqua, pick(terra_class, swapped), aqua_class, dem],
    }


def cut_off(data: list) -> list:
    """The same inputs, the connection lost at the last days of Terra."""
    def lost(block, block_info=None):
        if block_info and block_info[0]["array-location"][0][1] == n:
            raise ConnectionError("the connection was lost")
        return block

    n = data[0].sizes["time"]
    terra = data[0].transpose("time", ...).chunk(time=4)
    return [terra.assign({VAR: terra[VAR].copy(data=terra[VAR].data.map_blocks(lost, dtype=terra[VAR].dtype))}), *data[1:]]


def call(data: list, out: Path, method: str, spatial: str, counters: bool = True, name: str = "out"):
    from SnowMapPy.cloud.processor import modis_time_series_cloud

    return modis_time_series_cloud(
        *data, str(out), name, var_name=VAR, source="cloud", interpolation_method=method,
        spatial_correction_method=spatial, verbose=False, save_pixel_counters=counters, output_dtype="float16",
        target_crs="EPSG:4326",
    )


def describe(ds, counters) -> tuple[dict, dict]:
    v = ds[VAR]
    info = {"dims": list(v.dims), "dtype": str(v.dtype), "time": [str(t)[:10] for t in ds["time"].values], "counters": counters}
    return info, {"values": v.values, "lat": ds["lat"].values, "lon": ds["lon"].values}


def surface() -> dict:
    """Every public name of the package and its two subpackages, with its signature when it has one."""
    import importlib
    import inspect

    names = {}
    for module in ("SnowMapPy", "SnowMapPy.core", "SnowMapPy.cloud"):
        m = importlib.import_module(module)
        for name in m.__all__:
            obj = getattr(m, name)
            try:
                names[f"{module}.{name}"] = str(inspect.signature(obj))
            except (TypeError, ValueError):
                names[f"{module}.{name}"] = type(obj).__name__
    return names


if "--surface" in sys.argv:  # in the reference venv: the public names, as JSON
    print(json.dumps(surface()))
    sys.exit(0)
if "--reference" in sys.argv:  # in the reference venv: python api_check.py --reference <fixture dir> <out dir>
    fixture, out = Path(sys.argv[2]), Path(sys.argv[3])
    for method, spatial in COMBOS:
        info, arrays = describe(*call(datasets(fixture), out / f"{method}_{spatial}", method, spatial))
        (out / f"{method}_{spatial}.json").write_text(json.dumps(info))
        np.savez(out / f"{method}_{spatial}.npz", **arrays)
    for tag, data in uneven(datasets(fixture)).items():
        call(data, out / tag, "nearest", "old")
    sys.exit(0)

import check_metadata
from compare_outputs import compare, same_bits

ap = argparse.ArgumentParser()
ap.add_argument("fixtures", nargs="*", default=["synth_small", "synth_terra", "synth_edge"])
ref_python = BENCH.parent / ".venv-ref" / ("Scripts" if sys.platform == "win32" else "bin") / "python"
ap.add_argument("--ref-python", default=str(ref_python))
a = ap.parse_args()


def judged(golden: Path, out: Path) -> list:
    return compare(golden, out) + check_metadata.check(*check_metadata.read(out / "out.zarr"))


def fake_loader(fixture: Path):
    """Stand-in for SnowMapPy.cloud.loader: the fixture instead of Earth Engine.

    The Zarr encoding is dropped, as Earth Engine data has none: with it, xarray refuses to save
    the originals in other chunks than the fixture's (in the reference just the same).
    """
    def load_modis_cloud_data(project_name, shapefile_path, start_date, end_date, crs="EPSG:4326"):
        terra, aqua, terra_class, aqua_class, dem = [d and d.drop_encoding() for d in datasets(fixture)]
        return terra, aqua, terra_class, aqua_class, dem, None

    module = types.ModuleType("SnowMapPy.cloud.loader")
    module.load_modis_cloud_data = load_modis_cloud_data
    return module


want = json.loads(subprocess.run([a.ref_python, "-I", __file__, "--surface"], check=True, capture_output=True, text=True).stdout.splitlines()[-1])
got = surface()
changed = [f"{k}: {got.get(k, 'missing')}, reference {v}" for k, v in want.items() if got.get(k) != v]
print(f"public names: {'FAIL ' + '; '.join(changed[:5]) if changed else f'PASS ({len(want)} names, same signatures as the reference)'}")
failed = bool(changed)
for name in a.fixtures:
    fixture, golden = BENCH / "fixtures" / name, BENCH / "golden" / name
    tmp = Path(tempfile.mkdtemp(prefix="snowapi-"))
    problems = []
    try:
        ref = tmp / "ref"
        ref.mkdir()
        subprocess.run([a.ref_python, "-I", __file__, "--reference", str(fixture), str(ref)], check=True, capture_output=True)
        for method, spatial in COMBOS:
            tag, out = f"{method}_{spatial}", tmp / f"new_{method}_{spatial}"
            ds, counters = call(datasets(fixture), out, method, spatial)
            info, arrays = describe(ds, counters)
            want, want_arrays = json.loads((ref / f"{tag}.json").read_text()), dict(np.load(ref / f"{tag}.npz"))
            problems += [f"{tag}: {p}" for p in judged(golden / tag, out)[:1]]
            problems += [f"{tag}: returned {k} {info[k] if k != 'counters' else 'differ'}, reference {want[k] if k != 'counters' else ''}"
                         for k in ("dims", "dtype", "time", "counters") if info[k] != want[k]]
            # since 1.0.0 the functions return the values of the saved file:
            # the reference's own saved store is the expected result, not its in-memory array
            saved = xr.open_zarr(ref / tag / "out.zarr")[VAR].transpose("lat", "lon", "time").values.astype(np.float64)
            for k, got in arrays.items():
                exp = saved if k == "values" else want_arrays[k]
                if got.shape != exp.shape or got.dtype != exp.dtype or not same_bits(got, exp).all():
                    problems.append(f"{tag}: returned {k} differs from the reference's")
        for tag, data in uneven(datasets(fixture)).items():
            call(data, tmp / tag, "nearest", "old")
            problems += [f"days that do not line up, {tag}: {p}" for p in judged(ref / tag, tmp / tag)[:1]]

        # a returned dataset is read from its store: never the values of a run that replaced it
        ds, _ = call(datasets(fixture), tmp / "again", "nearest", "old", counters=False)
        ds[VAR].values
        call(datasets(fixture), tmp / "again", "linear", "old", counters=False)
        try:
            ds[VAR].isel(time=0).values
            problems.append("a returned dataset shows the values of a later run")
        except RuntimeError as e:
            problems += [] if "another run has replaced it" in str(e) else [f"a returned dataset whose store was replaced: {e}"]

        # nor its own values, once it was saved over that store; loaded first, it can be
        ds, _ = call(datasets(fixture), tmp / "own", "nearest", "old", counters=False)
        store, before = tmp / "own" / "out.zarr", ds[VAR].values
        ds.load().drop_encoding().to_zarr(store, mode="w")
        if not same_bits(xr.open_zarr(store)[VAR].values, before).all():
            problems.append("a loaded dataset saved over its own store lost values")
        ds, _ = call(datasets(fixture), tmp / "own", "nearest", "old", counters=False)
        try:
            ds.drop_encoding().to_zarr(store, mode="w")
            problems.append("a returned dataset saved over its own store lost its values without a word")
        except RuntimeError as e:
            problems += [] if "written again" in str(e) else [f"a returned dataset saved over its own store: {e}"]

        # a run that fails: the earlier result of its name is as it was, and nothing is left beside it
        call(datasets(fixture), tmp / "kept", "nearest", "old")
        try:
            call(cut_off(datasets(fixture)), tmp / "kept", "nearest", "old")
            problems.append("a run whose connection was lost did not say so")
        except Exception as e:
            problems += [] if "the connection was lost" in str(e) else [f"a run whose connection was lost: {e}"]
        problems += [f"after a run that failed: {p}" for p in judged(golden / "nearest_old", tmp / "kept")[:1]]
        problems += [f"a run that failed left {f.name}" for f in (tmp / "kept").iterdir() if f.name not in ("out.zarr", "out_pixel_counters.csv")]
        try:
            call([d and (d.isel(time=slice(None, None, -1)) if "time" in d.dims else d) for d in datasets(fixture)], tmp / "back", "nearest", "old")
            problems.append("days in the reverse order were accepted")
        except ValueError:
            pass

        # a name with a folder in it, as 0.0.1 took; and a store that is an input of the run
        call(datasets(fixture), tmp / "named", "nearest", "old", name="2020/out")
        problems += [f"a name with a folder: {p}" for p in judged(golden / "nearest_old", tmp / "named" / "2020")[:1]]
        shutil.copytree(fixture, tmp / "inputs")
        try:
            call(datasets(tmp / "inputs"), tmp / "inputs", "nearest", "old", name="MOD")
            problems.append("an output over its own input was accepted")
        except ValueError:
            problems += [f"an input was changed: {p}" for p in compare(fixture, tmp / "inputs")[:1]]

        # without counters: empty lists and no CSV, as the reference
        _, counters = call(datasets(fixture), tmp / "quiet", "nearest", "old", counters=False)
        if any(counters.values()) or (tmp / "quiet" / "out_pixel_counters.csv").exists():
            problems.append("counters returned or written without save_pixel_counters")

        # the top-level function, with the fixture in place of Earth Engine
        sys.modules["SnowMapPy.cloud.loader"] = fake_loader(fixture)
        from SnowMapPy import process_modis_ndsi_cloud
        for save in (False, True):
            out = tmp / f"top_{save}"
            process_modis_ndsi_cloud("no-project", "roi.shp", "2000-01-01", "2000-12-31", str(out), file_name="out",
                                     save_original_data=save, save_pixel_counters=True, verbose=False)
            problems += [f"process_modis_ndsi_cloud(save_original_data={save}): {p}" for p in judged(golden / "nearest_old", out)[:1]]
            if save:
                problems += [f"saved originals: {p}" for p in compare(fixture, out)[:1]]

        # the command line, on the same stand-in loader
        from SnowMapPy import cli
        out, argv = tmp / "cli", sys.argv
        sys.argv = ["snowmappy", "-p", "no-project", "-s", __file__, "--start", "2000-01-01", "--end", "2000-12-31",
                    "-o", str(out), "-n", "out", "--export-counters-csv"]
        try:
            code = cli.run_cli()
        finally:
            sys.argv = argv
        problems += [f"command line: {p}" for p in ([f"exit code {code}"] if code else judged(golden / "nearest_old", out))[:1]]
    except Exception as e:  # a crash is a failure of this fixture, not of the whole check
        problems.append(f"{type(e).__name__}: {str(e)[-300:]}")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    failed += bool(problems)
    print(f"{name}: {'FAIL ' + '; '.join(problems[:5]) if problems else 'PASS (9 combos through the API, returned values equal the store saved by the reference; top-level function and command line)'}")
sys.exit(1 if failed else 0)

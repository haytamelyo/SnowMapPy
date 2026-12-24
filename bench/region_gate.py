"""Gate of SnowMapPy's reading of region files in any coordinate system: every vertex of one
shapefile per distinct .prj under a folder, converted by the reference stack (geopandas
read_file, pyogrio/GDAL, then to_crs("EPSG:4326") with pyproj) and by SnowMapPy's PROJ
binding (crates/snowmappy-ee/src/proj.rs, through its `reproject` example), compared bit for bit.
Run with the reference's Python, after building the tool
(`cargo build --release -p snowmappy-ee --example reproject`):

    python bench/region_gate.py FOLDER [--tool PATH]

The tool finds PROJ in target/proj (put there by crates/snowmappy-ee/fetch_proj.py, on Windows),
or elsewhere from the folder named by SNOWMAPPY_PROJ_DIR: the site-packages folder of the
reference's venv (pyproj 3.7.2).

PASS when every file gives the same 64-bit numbers for every vertex.
"""
import argparse, hashlib, json, subprocess, sys
from pathlib import Path
import numpy as np, geopandas as gpd, shapely

ap = argparse.ArgumentParser()
ap.add_argument("folder")
exe = "reproject.exe" if sys.platform == "win32" else "reproject"
ap.add_argument("--tool", default=str(Path(__file__).resolve().parents[1] / "target/release/examples" / exe))
a = ap.parse_args()

samples = {}
for prj in sorted(Path(a.folder).rglob("*.prj")):
    shp = prj.with_suffix(".shp")
    if shp.exists():
        samples.setdefault(hashlib.sha256(prj.read_bytes()).hexdigest(), shp)

jobs, wanted, names = [], [], []
for shp in samples.values():
    gdf = gpd.read_file(shp)
    if gdf.crs is None:
        continue
    z = bool(gdf.has_z.any())
    raw = shapely.get_coordinates(gdf.geometry.values, include_z=z)
    out = gdf if gdf.crs == "EPSG:4326" else gdf.to_crs("EPSG:4326")
    wanted.append(shapely.get_coordinates(out.geometry.values, include_z=z))
    as_bits = lambda v: [int(b) for b in np.ascontiguousarray(v, dtype="<f8").view("<u8")]
    jobs.append(json.dumps({"prj": shp.with_suffix(".prj").read_bytes().decode("latin-1"), "x": as_bits(raw[:, 0]), "y": as_bits(raw[:, 1]),
                            "z": as_bits(raw[:, 2]) if z else []}))
    names.append(shp)

answers = subprocess.run([a.tool], input="\n".join(jobs) + "\n", capture_output=True, text=True, check=True).stdout.splitlines()
same = 0
for shp, want, line in zip(names, wanted, answers):
    got = json.loads(line)
    if "error" in got:
        print(f"FAIL {shp.name}: {got['error']}")
        continue
    cols = [np.array(got[k], dtype=np.uint64).view(np.float64) for k in ("x", "y", "z") if got[k]]
    ok = np.array_equal(np.column_stack(cols).view(np.uint64), np.ascontiguousarray(want).view(np.uint64))
    same += ok
    print(f"{'same' if ok else 'DIFF'} {len(want):6d} vertices {'(converted)' if got['converted'] else '(already lon/lat)'} {shp.name}")
print(f"{'PASS' if same == len(names) else 'FAIL'}: {same}/{len(names)} files bit-identical")
sys.exit(0 if same == len(names) else 1)

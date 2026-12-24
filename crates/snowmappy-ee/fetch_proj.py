"""Puts PROJ next to the programs, on Windows x64: the PROJ 9.5.1 libraries and data shipped in
the pyproj 3.7.2 wheel, the very build the reference's geopandas uses, so that a region file in
another coordinate system is converted to the same bits.

    python crates/snowmappy-ee/fetch_proj.py [OUT]      (default: target/proj)

OUT/bin holds the libraries, OUT/share the data (proj.db and the grids pyproj ships),
OUT/LICENSE_proj PROJ's licence, to ship with the libraries.
The wheel comes from PyPI and is checked against its SHA-256 before anything is extracted.
"""
import hashlib
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

WHEEL = "pyproj-3.7.2-cp314-cp314-win_amd64.whl"
SHA256 = "5a964da1696b8522806f4276ab04ccfff8f9eb95133a92a25900697609d40112"

out = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).resolve().parents[2] / "target" / "proj")
with tempfile.TemporaryDirectory() as tmp:
    subprocess.run([sys.executable, "-m", "pip", "download", "pyproj==3.7.2", "--no-deps", "--only-binary=:all:",
                    "--platform", "win_amd64", "--python-version", "3.14", "--implementation", "cp", "-d", tmp, "-q"], check=True)
    wheel = Path(tmp) / WHEEL
    digest = hashlib.sha256(wheel.read_bytes()).hexdigest()
    if digest != SHA256:
        sys.exit(f"{WHEEL}: SHA-256 {digest}, expected {SHA256}; nothing extracted")
    shutil.rmtree(out, ignore_errors=True)
    with zipfile.ZipFile(wheel) as z:
        for name in z.namelist():
            for prefix, to in (("pyproj.libs/", "bin"), ("pyproj/proj_dir/share/proj/", "share"),
                               ("pyproj-3.7.2.dist-info/licenses/LICENSE_proj", "LICENSE_proj")):
                if name.startswith(prefix) and not name.endswith("/"):
                    target = out / to / name[len(prefix):]
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_bytes(z.read(name))
print(f"PROJ 9.5.1 (pyproj 3.7.2) in {out}")

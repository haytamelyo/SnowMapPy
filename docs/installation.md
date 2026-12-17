# Installation

This guide covers all installation methods for SnowMapPy 1.0.0.

---

## Prerequisites

Before installing SnowMapPy, make sure you have:

- **Python 3.11 or newer** (3.11, 3.12, 3.13 or 3.14)
- A Google account with access to Earth Engine, and a Google Cloud project registered for Earth Engine (see [Google Earth Engine Setup](gee-setup.md))
- Enough disk space for the output data

On the platforms listed below, no compiler is needed.

!!! tip "Recommended Setup"
    
    Use a virtual environment to avoid dependency conflicts:
    
    ```bash
    python -m venv snowmappy-env
    source snowmappy-env/bin/activate  # Linux/macOS
    snowmappy-env\Scripts\activate     # Windows
    ```

---

## Installation Methods

### PyPI (Recommended)

Install the latest release from PyPI:

```bash
pip install SnowMapPy
```

SnowMapPy contains a compiled core (written in Rust), shipped inside the package as `SnowMapPy._core`. pip installs a prebuilt wheel on these platforms:

| Platform | Architectures |
|----------|---------------|
| Windows | x64 |
| Linux | x86_64 and aarch64, glibc 2.28 or newer (manylinux_2_28) |
| macOS | Intel and Apple silicon |

Anywhere else, pip builds SnowMapPy from the source distribution, which needs a Rust toolchain: install it from [rustup.rs](https://rustup.rs) first, then run `pip install SnowMapPy` again.

### Upgrade Existing Installation

To upgrade to the latest version:

```bash
pip install --upgrade SnowMapPy
```

!!! note "Upgrading from 0.0.1"

    The Python functions keep their parameters, defaults and return types, and the `snowmappy` command keeps every flag and the interactive wizard. The output store changed: it is a Zarr v3 store, and `NDSI_Snow_Cover` is stored with dimensions `(time, lat, lon)` instead of `(lat, lon, time)` (`(time, y, x)` for a projected coordinate system). The dataset returned by the functions keeps `(lat, lon, time)` and the names `lat` and `lon`. Code that selects by name (`ds.sel(time=...)`) is unaffected, except that a store with a projected coordinate system names its axes `y` and `x`; code that relies on the position of the axes must transpose or use names. Reading Zarr v3 needs zarr-python 3 and a recent xarray: if your environment still has zarr 2, upgrade it too with `pip install --upgrade SnowMapPy zarr xarray`. See the [Changelog](changelog.md) and [Output Formats](user-guide/output.md).

### Development Version

Install the latest development version directly from GitHub. pip builds it from source, so a Rust toolchain ([rustup.rs](https://rustup.rs)) is needed:

```bash
pip install git+https://github.com/haytamelyo/SnowMapPy.git
```

### From Source

Building from a source checkout also needs a Rust toolchain ([rustup.rs](https://rustup.rs)):

```bash
# Clone the repository
git clone https://github.com/haytamelyo/SnowMapPy.git
cd SnowMapPy

# Build the compiled core and install the package
pip install .
```

For development, build with [maturin](https://www.maturin.rs/) in your active virtual environment instead:

```bash
pip install maturin
maturin develop --release
```

`maturin develop --release` compiles the core with optimisations and installs SnowMapPy into the active environment. Run it again after changing the Rust code.

---

## Dependencies

SnowMapPy depends on the same 19 packages as 0.0.1; pip installs them automatically:

| Package | Purpose |
|---------|---------|
| `earthengine-api`, `geemap`, `xee` | Google Earth Engine access and loading |
| `xarray`, `dask`, `zarr`, `numcodecs` | Lazy arrays and Zarr storage |
| `numpy`, `scipy`, `pandas` | Arrays, numerics and dates |
| `geopandas`, `shapely`, `pyproj`, `rasterio`, `rioxarray`, `affine` | Shapefiles, coordinate systems and clipping |
| `numba` | The 0.0.1 helper functions (not used by the gap-filling, which runs in the compiled core); not installed on Intel Macs with Python 3.14, for which Numba has no release |
| `tqdm` | Progress bar |
| `questionary` | Interactive wizard of the `snowmappy` command |

!!! note "xee is held below 0.1"

    SnowMapPy requires `xee>=0.0.15,<0.1`: xee 0.1 removed arguments the Earth Engine loader uses. If a newer xee is installed, pip replaces it with a compatible version.

---

## Google Earth Engine Setup

SnowMapPy downloads its data from Google Earth Engine. If you have not set it up yet:

### 1. Get Access to Earth Engine

Sign up at [Google Earth Engine](https://earthengine.google.com/) with your Google account.

!!! note
    
    Earth Engine is free for noncommercial use, such as research, education and nonprofit work.

### 2. Register a Cloud Project

1. Create a project in the [Google Cloud Console](https://console.cloud.google.com/), or select an existing one
2. Enable the Earth Engine API for it and register it for Earth Engine
3. Note its **project ID**: SnowMapPy takes it as `project_name` in Python and `-p` / `--project` on the command line

### 3. Authenticate

Sign in once per machine with earthengine-api's own command:

```bash
earthengine authenticate
```

or, from Python, `import ee; ee.Authenticate()`. This opens a Google sign-in and saves credentials on your machine; SnowMapPy uses them on every run. There is no separate sign-in command in SnowMapPy.

[Google Earth Engine Setup](gee-setup.md) gives every step in detail, with troubleshooting.

---

## Verify Installation

Check the installed version:

```python
import SnowMapPy

print(f"SnowMapPy version: {SnowMapPy.__version__}")
```

Expected output:

```text
SnowMapPy version: 1.0.0
```

The command-line tool reports the same version:

```bash
snowmappy --version
```

```text
SnowMapPy v1.0.0
```

Then check the connection to Earth Engine with your project ID:

```python
from SnowMapPy import initialize_earth_engine

ok = initialize_earth_engine("your-gee-project")
print("Earth Engine ready:", ok)
```

`initialize_earth_engine` returns `True` when Earth Engine is ready for that project. If it returns `False`, see [Troubleshooting](#troubleshooting) below and the [Google Earth Engine Setup](gee-setup.md) page.

---

## Troubleshooting

### Common Issues

??? failure "ModuleNotFoundError: No module named 'SnowMapPy'"
    
    **Cause**: Package not installed or wrong Python environment.
    
    **Solution**: 
    ```bash
    # Verify you're in the correct environment
    which python  # Linux/macOS
    where python  # Windows
    
    # Reinstall
    pip install SnowMapPy
    ```

??? failure "pip tries to compile SnowMapPy and fails"
    
    **Cause**: No prebuilt wheel matches your platform or Python version, so pip builds from the source distribution, which needs Rust.
    
    **Solution**:
    
    1. Check that your Python is 3.11 or newer: `python --version`
    2. Check that your platform is in the [wheel table](#pypi-recommended) above
    3. Otherwise install a Rust toolchain from [rustup.rs](https://rustup.rs), open a new terminal and run `pip install SnowMapPy` again

??? failure "Failed to initialize Earth Engine"
    
    **Cause**: No saved Earth Engine credentials on this machine, or a project that is not registered for Earth Engine.
    
    **Solution**:
    ```bash
    earthengine authenticate
    ```
    Then check the project ID as described below.

??? failure "Project not found or not registered for Earth Engine"
    
    **Cause**: Invalid project ID, or a project that is not set up for Earth Engine.
    
    **Solution**: 
    
    1. Verify your project exists in the [Google Cloud Console](https://console.cloud.google.com/)
    2. Enable the Earth Engine API for your project and register the project for Earth Engine
    3. Use the project ID (not the display name)

??? failure "MemoryError during processing"
    
    **Cause**: Not enough RAM for the size of the study area. In 1.0.0, memory grows with the area of the grid, not with the number of days, so splitting the period into shorter runs does not help.
    
    **Solution**:
    
    - Use a smaller study area, or close other memory-hungry programs
    - The returned dataset is read lazily from the saved store, as float64: select a period or a region before calling `.load()` or `.values` on it, rather than loading the whole time series at once

??? failure "xarray cannot open the .zarr output"
    
    **Cause**: The output is a Zarr v3 store, which zarr-python 2 and older xarray versions cannot read.
    
    **Solution**:
    ```bash
    pip install --upgrade zarr xarray
    ```

---

## Optional Dependencies

For development and testing:

```bash
pip install "SnowMapPy[dev]"
```

This installs:

- `pytest` - Testing framework
- `flake8` - Linting
- `black` - Code formatting
- `matplotlib` - Plotting, used by the visualization examples

matplotlib is not a dependency of SnowMapPy itself; install it on its own (`pip install matplotlib`) if you only want to run the plotting examples.

---

## Next Steps

Once installed, proceed to:

- [Quick Start](quickstart.md) - Run your first analysis
- [GEE Setup](gee-setup.md) - Detailed Google Earth Engine configuration

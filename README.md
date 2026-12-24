# SnowMapPy

[![PyPI version](https://badge.fury.io/py/SnowMapPy.svg)](https://pypi.org/project/SnowMapPy/)
[![Python 3.11+](https://img.shields.io/badge/python-3.11+-blue.svg)](https://www.python.org/downloads/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

A Python package for gap-filling daily MODIS NDSI (Normalized Difference Snow Index) snow cover from Google Earth Engine. SnowMapPy combines Terra (MOD10A1) and Aqua (MYD10A1) observations, fills gaps with a 6-day moving window, an elevation-based spatial snow correction and temporal interpolation, and writes the daily series to a Zarr store for Snow Cover Area (SCA) estimation. The algorithm is the one published in *SoftwareX* (see [Citation](#citation)).

**Documentation:** [https://haytamelyo.github.io/SnowMapPy](https://haytamelyo.github.io/SnowMapPy)

---

## Table of Contents

- [What is new in 1.0.0](#what-is-new-in-100)
- [Features](#features)
- [Installation](#installation)
- [Quick Start](#quick-start)
- [Command-Line Interface](#command-line-interface)
- [Algorithm](#algorithm)
- [Technical Specifications](#technical-specifications)
- [API Reference](#api-reference)
- [Configuration](#configuration)
- [Troubleshooting](#troubleshooting)
- [Citation](#citation)
- [License](#license)

---

## What is new in 1.0.0

The package name, `import SnowMapPy`, the `snowmappy` command, the parameters and defaults of `process_modis_ndsi_cloud` and `modis_time_series_cloud`, and every command-line flag of 0.0.1 are unchanged. **Output values are identical, bit for bit, to SnowMapPy 0.0.1**: the same float16 numbers, missing pixels (NaN) in the same places and the same pixel counters, for every combination of the three interpolation methods and the three spatial corrections. This was checked on synthetic test sets and on real basins downloaded from Earth Engine.

- **Compiled core.** The gap-filling runs in a compiled core written in Rust, shipped inside the wheel. Numba is no longer used on the main path (it stays installed for the 0.0.1 helpers, except on Intel Macs with Python 3.14, for which Numba has no release).
- **Faster.** On cached (already downloaded) synthetic inputs, through the Python function: 5 times faster than 0.0.1 at 120 days and 35 times faster at 1,920 days on a 256 x 256 px grid; 27 times faster on 1024 x 1024 px over 365 days. On two real regions already downloaded, the compiled core alone is about 40 times faster than 0.0.1 (908 x 1325 px over 120 days, and 281 x 477 px over 365 days). With a real Earth Engine download most of the time is the download itself, so the overall gain depends on the region and the connection.
- **Flat memory.** Each day is downloaded once and processed while the download goes on. Memory does not grow with the length of the time series.
- **Smaller store, fewer files.** Zarr v3 with the data in shard files, zstd compression and checksums. On three real outputs (one year and two four-month periods, up to 908 x 1,325 px), the store is 45 to 76 % smaller than 0.0.1's and holds 18 files instead of 126 to 369.
- **New dimension order in the store**: `(time, lat, lon)`, or `(time, y, x)` for a projected CRS (0.0.1: `(lat, lon, time)`, with the names `lat` and `lon` also for a projected CRS). The dataset returned by the functions keeps `(lat, lon, time)` and the names `lat` and `lon`.
- **Pixel counters in the store**, next to the data. The CSV is still written on request.
- **CF-1.13 and ACDD-1.3 metadata**, with the wrong labels of 0.0.1 fixed.
- **Returned dataset**: the data of the saved store, read lazily, so what you analyse is what is on disk. With `linear` and `cubic` these are the saved float16 values, where 0.0.1 returned the values before rounding (a difference of at most about 0.03). `.load()` gives the in-memory dataset of 0.0.1, to change in place or to save over its own store.
- **Opt-in `uint8` output** for `nearest` (`output_dtype="uint8"`, `--output-dtype uint8`).
- **`snowmappy mcp`**: an MCP server, so an AI assistant that supports MCP can start and follow runs and read their results (summaries, preview images, pixel series, metadata).
- `save_original_data=True` (`--save-original`) saves the downloaded data and gap-fills from those copies, so nothing is downloaded twice.
- The command line no longer prints the Earth Engine project name, and `import SnowMapPy` is fast (the 0.0.1 helpers load on first use).

---

## Features

| Feature | Description |
|---------|-------------|
| **Cloud Processing** | MODIS and SRTM data read from Google Earth Engine, reprojected on the Earth Engine server |
| **Sensor Fusion** | Terra (MOD10A1) first, Aqua (MYD10A1) fills where Terra is missing |
| **Gap-Filling** | 6-day moving window with quality control on the MODIS snow cover classes |
| **Elevation Correction** | DEM-based snow correction for gaps above 1000 m |
| **Compiled Core** | Gap-filling in a compiled core written in Rust, values bit-identical to 0.0.1 |
| **Streaming, Flat Memory** | Download and computation overlap; memory does not grow with the number of days |
| **Zarr v3 Sharded Store** | float16 by default, chunks in one shard file with zstd compression and crc32c checksums |
| **CF/ACDD Metadata** | CF-1.13 and ACDD-1.3 attributes, processing parameters recorded in the store |
| **Counters in the Store** | Per-day counts of missing, spatially filled and temporally filled pixels; CSV on request |
| **uint8 Output (opt-in)** | Whole numbers 0 to 100, 255 for missing, with `nearest` only |
| **MCP Server** | `snowmappy mcp` lets an AI assistant start and follow runs and read results |
| **Interactive CLI** | Guided wizard, or command-line flags for scripts |
| **Progress Tracking** | Progress bar during gap-filling |

---

## Installation

### Requirements

- **Python**: 3.11, 3.12, 3.13 or 3.14
- **Google Earth Engine**: an account and a Google Cloud project registered for Earth Engine
- **Internet**: required for Google Earth Engine data access
- **Memory**: does not grow with the number of days; it grows with the size of the study area grid
- **Study area**: between 56° S and 60° N, the latitudes the SRTM elevation model covers

### Install from PyPI

```bash
pip install SnowMapPy
```

pip installs a prebuilt wheel on Windows x64, Linux x86_64 and aarch64 (glibc 2.28 or newer), and macOS (Intel and Apple silicon): no compiler is needed. On any other platform pip builds the package from the source distribution, which needs a Rust toolchain ([rustup.rs](https://rustup.rs)).

To upgrade from 0.0.1:

```bash
pip install --upgrade SnowMapPy
```

### Install from Source

Building from a source checkout needs a Rust toolchain ([rustup.rs](https://rustup.rs)):

```bash
git clone https://github.com/haytamelyo/SnowMapPy.git
cd SnowMapPy
pip install .
```

For development, build the package in place with maturin, in a virtual environment:

```bash
pip install maturin
maturin develop --release
```

### Google Earth Engine Setup

1. **Sign up for Earth Engine** at [earthengine.google.com](https://earthengine.google.com/)

2. **Create or choose a Cloud project** registered for Earth Engine in the [Google Cloud Console](https://console.cloud.google.com/)

3. **Authenticate** (or run `ee.Authenticate()` in Python):
```bash
earthengine authenticate
```

4. **Verify**:
```python
import ee
ee.Initialize(project='your-project-name')
print("Authentication successful")
```

SnowMapPy uses this earthengine-api sign-in; pass the project name as `project_name` in Python or `-p` on the command line.

---

## Quick Start

### Python API

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-gee-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    crs="EPSG:4326",                            # default; a projected CRS such as "EPSG:32629" also works
    interpolation_method="nearest",             # Options: nearest, linear, cubic
    spatial_correction_method="elevation_mean", # Options: elevation_mean, neighbor_based, none
    save_pixel_counters=True                    # Also write the counters to a CSV file
)

print(f"Processed {len(result.time)} days")
```

### Output Structure

```text
output/
├── study_area_NDSI.zarr/               # Gap-filled NDSI time series (Zarr v3)
│   ├── zarr.json                       # Store metadata (CF-1.13, ACDD-1.3)
│   ├── NDSI_Snow_Cover/                # (time, lat, lon), float16, 0-100, NaN = missing
│   ├── time/                           # int32, days since 1970-01-01
│   ├── lat/                            # float64 (y/ for a projected CRS)
│   ├── lon/                            # float64 (x/ for a projected CRS)
│   ├── spatial_ref/                    # Grid mapping (CRS)
│   ├── n_pixels_roi/                   # Pixels inside the study area (int32)
│   ├── n_missing_initial/              # Per day: missing pixels before gap-filling (int32)
│   ├── n_filled_spatial/               # Per day: pixels filled by the spatial correction (int32)
│   └── n_filled_temporal/              # Per day: pixels filled by temporal interpolation (int32)
├── study_area_NDSI_pixel_counters.csv  # Only with save_pixel_counters=True
├── MOD.zarr/  MOD_class.zarr/          # Only with save_original_data=True: Terra values and classes
├── MYD.zarr/  MYD_class.zarr/          #   Aqua values and classes (when Aqua data exist)
└── DEM.zarr/                           #   SRTM elevation
```

The counters are always in the store. The CSV has the columns `date`, `original_nan_count`, `spatial_filled_count` and `temporal_filled_count`, as in 0.0.1.

### Reading the Output

```python
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")
snow = ds["NDSI_Snow_Cover"]          # (time, lat, lon), float16, NaN = missing
day = snow.sel(time="2020-03-15")     # one day's map
series = snow.isel(lat=10, lon=20)    # one pixel's time series
print(ds["n_missing_initial"].to_series().head())
```

---

## Command-Line Interface

### Interactive Mode

```bash
snowmappy
```

The wizard asks for the project, study area, dates, output and processing options in turn. It always writes the default `float16`; to choose another output type, use `--output-dtype` on the command line.

### Command-Line Arguments

```bash
snowmappy \
    -p your-gee-project \
    -s study_area.shp \
    --start 2020-01-01 \
    --end 2020-12-31 \
    -o ./output
```

| Option | Description | Default |
|--------|-------------|---------|
| `-p, --project` | GEE project name | Required |
| `-s, --shapefile` | Path to the study area shapefile | Required |
| `--start` | Start date (YYYY-MM-DD) | Required |
| `--end` | End date (YYYY-MM-DD) | Required |
| `-o, --output` | Output directory | Required |
| `-n, --name` | Output filename | `<shapefile>_NDSI` |
| `-i, --interpolation` | Interpolation method: `nearest`, `linear`, `cubic` | `nearest` |
| `--spatial-correction` | Spatial correction method: `elevation_mean`, `neighbor_based`, `none` | `elevation_mean` |
| `--crs` | Coordinate reference system | `EPSG:4326` |
| `--save-original` | Save the original Terra/Aqua/DEM data | Off |
| `--output-dtype` | Stored data type: `float16`, `float32`, `float64`, `uint8` (`uint8` only with `nearest`) | `float16` |
| `--save-counters, --export-counters-csv` | Save the pixel counters CSV | Off |
| `--version` | Show the version and exit | |
| `-h, --help` | Show the help and exit | |

Example with the smallest output type and the counters CSV:

```bash
snowmappy -p your-gee-project -s study_area.shp --start 2020-01-01 --end 2020-12-31 -o ./output --output-dtype uint8 --save-counters
```

### MCP Server

```bash
snowmappy mcp --allow-dir /path/to/folder
```

`snowmappy mcp` starts an MCP (Model Context Protocol) server on standard input and output, so an AI assistant that supports MCP can start and follow gap-filling runs and read their results (summaries, preview images, pixel series and metadata). The assistant's host application starts the server; the assistant can only read and write inside the allowed folders.

Runs download from Earth Engine with the sign-in of `earthengine authenticate` and the project you choose once with `earthengine set_project your-gee-project`. The assistant is never told your account or your project. A run can also read inputs saved with `--save-original` (and the default `--crs`), without a sign-in.

| Option | Description |
|--------|-------------|
| `--allow-dir FOLDER` | A folder whose files the assistant may read and write; repeat for more folders. Default: a `SnowMapPy` folder in your home folder |
| `--jobs FOLDER` | The folder that holds the runs |

A generic MCP host configuration:

```json
{
  "mcpServers": {
    "snowmappy": {
      "command": "snowmappy",
      "args": ["mcp", "--allow-dir", "/path/to/folder"]
    }
  }
}
```

---

## Algorithm

### 6-Day Moving Window

SnowMapPy processes each day using a 6-day temporal window:

```text
Day:    t-3   t-2   t-1    t    t+1   t+2
        └──────┬──────┘    │    └───┬───┘
         3 days before     │  2 days after
                      current day
```

Each output day is computed from the 3 days before it, the day itself and the 2 days after it.

### Processing Pipeline

```text
Terra MOD10A1  ──┐
                 ├──► Quality Control ──► Sensor Fusion ──► 6-Day Window
Aqua MYD10A1  ───┘                                               │
                                                                 ▼
SRTM DEM ─────────────────────────────────────────────► Spatial Correction
                                                                 │
                                                                 ▼
                                                       Temporal Interpolation
                                                                 │
                                                                 ▼
                                                            Zarr Output
```

In order:

1. **Each input day, once:** pixels outside the study area (where the DEM is missing) and pixels whose class is masked (see below) are set to missing. Terra and Aqua are merged: Aqua is used only where Terra is missing and Aqua is not. Before 2002-07-04 there is no Aqua data and Terra is used alone; after 2026-12-01, Terra's last day, Aqua is.
2. **Each output day, from the merged days of its window:**
    1. spatial correction of the current day (1000 m elevation threshold);
    2. values above 100 are set to missing in all 6 days of the window;
    3. temporal interpolation of the current day from each pixel's 6 values;
    4. values are clipped to 0..100, and every pixel below 1000 m is set to 0 (snow-free), whatever the satellites saw: the method was made for mountains;
    5. the day is written in the output type (float16 by default).

### Quality Control

Pixels with these MODIS `NDSI_Snow_Cover_Class` values are masked before processing:

| Class | Description | Action |
|-------|-------------|--------|
| 200 | Missing data | Masked |
| 201 | No decision | Masked |
| 211 | Night | Masked |
| 237 | Inland water | Masked |
| 239 | Ocean | Masked |
| 250 | Cloud | Masked |
| 254 | Detector saturated | Masked |

### Spatial Correction Methods

| Method | Description |
|--------|-------------|
| `elevation_mean` | Set gaps that lie above the mean elevation of the snow-covered (NDSI = 100) pixels to 100; skipped on days when too many pixels above 1000 m are missing or too few pixels are snow-covered (recommended, default; alias `old` in Python) |
| `neighbor_based` | Set a gap at 1000 m or higher to 100 when it lies above the mean elevation of the snow-covered pixels around it (alias `new` in Python) |
| `none` | No spatial correction |

### Interpolation Methods

| Method | Description |
|--------|-------------|
| `nearest` | Most recent earlier valid observation in the window; if there is none, the next later one (default). Keeps observed whole values, so it is the only method allowed with `uint8` |
| `linear` | Linear interpolation between valid observations; a day before the first or after the last valid observation takes that observation's value |
| `cubic` | Catmull-Rom cubic spline (smoothest transitions); falls back to linear when there are too few valid observations; edges as with `linear` |

---

## Technical Specifications

### Storage Format

The output is a **Zarr v3** store, `<file_name>.zarr`:

- `NDSI_Snow_Cover` has dimensions `(time, lat, lon)`; for a projected CRS they are named `(time, y, x)`. With a geographic CRS, code that selects by name (`ds.sel(time=...)`, `ds.isel(lat=...)`) works as with 0.0.1; code that relies on axis positions must transpose or use names, and code for a projected CRS must use `y` and `x`.
- Chunks of 32 days x 64 x 64 px, stored in one shard file with zstd compression and crc32c checksums. Chunks that are entirely missing are not written.
- A store has at most 19 files while its data fit in one shard file (up to 131,072 chunks, about 36 years of a 900 x 1,300 px region); a larger store has one more file per further shard (0.0.1 wrote one file per chunk).
- On three real outputs (one year and two four-month periods), the store is 45 to 76 % smaller than with 0.0.1 and holds 18 files instead of 126 to 369.
- `time` is stored as int32 days since 1970-01-01; xarray decodes it to dates.
- Open it with `xarray.open_zarr("<file_name>.zarr")`; reading Zarr v3 needs zarr-python 3 and a recent xarray.

### Metadata

- Attributes follow CF-1.13 and ACDD-1.3 (`Conventions: "CF-1.13, ACDD-1.3"`).
- No `scale_factor` or `add_offset` on the data, so xarray keeps float16 on read; `valid_range` is in the type of the data; the missing value is the Zarr fill value.
- `snowmappy_invalid_class_values` and `snowmappy_invalid_class_meanings` list the classes actually masked (200, 201, 211, 237, 239, 250, 254).
- Projected grids get correct coordinate names and bounds.
- The processing parameters are typed attributes (for example `snowmappy_interpolation_method`, `snowmappy_spatial_correction_method`, `snowmappy_elevation_threshold_m`), with `history`, a unique `id`, the software version (`product_version`) and the paper and dataset `references`.
- The Earth Engine project name is never written into the output.

### Memory

| Technique | Effect |
|-----------|--------|
| Streaming | Each day is downloaded once and processed while the download goes on |
| Bounded window | Memory holds one batch of input days at a time (at most 64), never the whole time series |
| Writing while computing | The output is written while the computation runs, beside its place, and takes it once complete: a run that fails leaves an earlier result as it was |
| Server-side reprojection | Earth Engine reprojects the data before transfer |
| Lazy result | The returned dataset is read from the store on demand (Dask) |

Measured through the Python function on a 256 x 256 px grid: about 446 MB at 480 days and 431 MB at 1,920 days (0.0.1: 885 MB and 2,324 MB). Downloading from Earth Engine with the command line, a 281 x 477 px region took 645 MB for 4 months, 789 MB for one year and 755 MB for two years (0.0.1's loader: 2,138 MB for that year). Peak memory scales with the grid area, not the number of days.

### Data Types

- **`float16`** (default, as in 0.0.1): NaN for missing pixels. Whole NDSI values 0 to 100 are stored exactly; the fractional values of `linear` and `cubic` are rounded to float16.
- **`float32`, `float64`**: on request (`output_dtype`, `--output-dtype`).
- **`uint8`** (opt-in, `nearest` only): whole numbers 0 to 100, 255 = missing (`_FillValue: 255`, so xarray reads missing pixels back as NaN). It is refused before any work with `linear` or `cubic`, and a result with a value that is not a whole number stops the run with an error: nothing is rounded. 10 to 16 % smaller than float16 on three real outputs, with the same values.
- **Coordinates**: `lat` and `lon` (or `y` and `x`) float64, `time` int32.
- **Counters**: int32.
- **Returned dataset**: float64, dimensions `(lat, lon, time)`, the values of the saved store.

---

## API Reference

### `process_modis_ndsi_cloud`

Main processing function: downloads the MODIS and DEM data from Earth Engine for a study area and date range, gap-fills them and writes `<output_path>/<file_name>.zarr`.

```python
def process_modis_ndsi_cloud(
    project_name: str,
    shapefile_path: str,
    start_date: str,
    end_date: str,
    output_path: str,
    file_name: str | None = None,
    crs: str = "EPSG:4326",
    save_original_data: bool = False,
    terra_file_name: str = "MOD",
    aqua_file_name: str = "MYD",
    dem_file_name: str = "DEM",
    interpolation_method: Literal["nearest", "linear", "cubic"] = "nearest",
    spatial_correction_method: Literal["old", "new", "none", "elevation_mean", "neighbor_based"] = "old",
    save_pixel_counters: bool = False,
    verbose: bool = True,
    output_dtype: str = "float16"
) -> Tuple[xr.Dataset, dict]
```

**Parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `project_name` | str | Google Cloud project registered for Earth Engine |
| `shapefile_path` | str | Path to the study area shapefile (required) |
| `start_date` | str | Start date (YYYY-MM-DD); a date before 2000-02-24 is adjusted |
| `end_date` | str | End date (YYYY-MM-DD); a date after the latest available data is adjusted |
| `output_path` | str | Output directory |
| `file_name` | str or None | Output store name without `.zarr` (default: `<shapefile>_NDSI`) |
| `crs` | str | Target CRS, reprojected on the Earth Engine server (default: `EPSG:4326`) |
| `save_original_data` | bool | Save the downloaded Terra/Aqua values and classes and the DEM as Zarr stores; the gap-filling then reads these copies |
| `terra_file_name` | str | Name of the saved Terra stores (default `MOD`: `MOD.zarr` and `MOD_class.zarr`) |
| `aqua_file_name` | str | Name of the saved Aqua stores (default `MYD`: `MYD.zarr` and `MYD_class.zarr`) |
| `dem_file_name` | str | Name of the saved DEM store (default `DEM`: `DEM.zarr`) |
| `interpolation_method` | str | `nearest` (default), `linear`, or `cubic` |
| `spatial_correction_method` | str | `elevation_mean` (also `old`, the default), `neighbor_based` (also `new`), or `none` |
| `save_pixel_counters` | bool | Write `<file_name>_pixel_counters.csv` and fill the returned counters |
| `verbose` | bool | Print progress messages and a progress bar |
| `output_dtype` | str | `float16` (default), `float32`, `float64`, or `uint8` (with `nearest` only) |

**Returns:** a tuple `(xr.Dataset, dict)`:

- the dataset holds `NDSI_Snow_Cover` read lazily (Dask) from the saved store, as float64 with dimensions `(lat, lon, time)` (the names `lat` and `lon` are kept for a projected CRS). The counters are not in it: open the store to read them. Call `.load()` before you change values in place or save the dataset over its own store. With `nearest` the values are those 0.0.1 returned; with `linear` and `cubic`, 0.0.1 returned the float64 values before the float16 rounding of the saved file, and 1.0.0 returns the saved values (a difference of at most about 0.03).
- the counters dictionary has the keys `date`, `original_nan_count`, `spatial_filled_count` and `temporal_filled_count`, one value per day, as in 0.0.1. Its lists are empty unless `save_pixel_counters=True`.

**Raises:** `ValueError` before any download for an unknown method or output type, and for `uint8` with `linear` or `cubic`.

### `modis_time_series_cloud`

Gap-fills datasets you already hold and writes `<output_zarr>/<file_name>.zarr`. It returns the same `(xr.Dataset, dict)` as `process_modis_ndsi_cloud`.

```python
def modis_time_series_cloud(
    mod_ds: xr.Dataset,
    myd_ds: xr.Dataset,
    mod_class_ds: xr.Dataset,
    myd_class_ds: xr.Dataset,
    dem_ds: xr.Dataset,
    output_zarr: str,
    file_name: str,
    var_name: str = "NDSI_Snow_Cover",
    source: str = "cloud",
    oparams_file: str | None = None,
    interpolation_method: Literal["nearest", "linear", "cubic"] = "nearest",
    spatial_correction_method: Literal["old", "new", "none", "elevation_mean", "neighbor_based"] = "old",
    verbose: bool = True,
    save_pixel_counters: bool = False,
    output_dtype: str = "float16",
    target_crs: str = None
) -> Tuple[xr.Dataset, dict]
```

The inputs may be Dask-backed or opened from disk; they are read one batch of days at a time (a stored time chunk, at most 64 days), and their dimensions are found by name (`lat`, `lon`, `time`) in any order. Pass `None` for `myd_ds` and `myd_class_ds` to use Terra only. `target_crs` is the CRS of the grid (default: EPSG:4326). `source` and `oparams_file` are kept for backward compatibility and ignored.

For example, to gap-fill again with another method from the stores saved by `save_original_data=True`, without downloading again:

```python
import xarray as xr
from SnowMapPy import modis_time_series_cloud

def open_store(name):
    return xr.open_zarr(f"./output/{name}.zarr")

result, counters = modis_time_series_cloud(
    open_store("MOD"), open_store("MYD"),
    open_store("MOD_class"), open_store("MYD_class"),
    open_store("DEM"),
    output_zarr="./output",
    file_name="study_area_NDSI_linear",
    interpolation_method="linear",
)
```

If the first run used a projected `crs`, pass the same value as `target_crs`.

### Other Public Names

All other public names of 0.0.1 (for example `load_modis_cloud_data`, `initialize_earth_engine`, `process_files_array`, `save_as_zarr`, `interpolate_temporal`, the Numba kernels and the console printers) are still importable from the same places (`SnowMapPy`, `SnowMapPy.core`, `SnowMapPy.cloud`) and behave as before. See the API reference in the [documentation](https://haytamelyo.github.io/SnowMapPy).

---

## Configuration

### Date Range

MODIS data availability:
- **Terra**: February 24, 2000 - December 1, 2026, when NASA [ended its data collection](https://science.nasa.gov/blogs/science-news/2026/11/17/nasas-terra-mission-to-end/)
- **Aqua**: July 4, 2002 - present

Where one of them has no images, the other is used alone.

Dates outside availability are automatically adjusted.

### Performance Recommendations

- A long period can run in one call: memory does not grow with the number of days, so there is no need to split it into years.
- Peak memory grows with the area of the grid (the number of pixels), so very large study areas need the most memory.
- Most of the run time is usually the Earth Engine download. To compare options on the same region and dates, run once with `save_original_data=True`, then gap-fill the saved stores with `modis_time_series_cloud`.
- For the smallest store with `nearest`, use `output_dtype="uint8"` (`--output-dtype uint8`).

---

## Troubleshooting

### Authentication Error

```bash
# Re-authenticate with GEE
earthengine authenticate
```

Then pass a Cloud project registered for Earth Engine as `project_name` (Python) or `-p` (command line). SnowMapPy has no sign-in command of its own.

### pip Asks for Rust

If `pip install SnowMapPy` tries to compile the package, there is no prebuilt wheel for your platform or Python version. Install Rust from [rustup.rs](https://rustup.rs) and run pip again, or use Python 3.11 to 3.14 on one of the platforms listed under [Installation](#installation).

### Memory Issues

- Memory no longer depends on the length of the time series; it grows with the number of pixels of the grid.
- Reduce the study area extent, or split a very large area into several shapefiles.

### Slow Downloads

Data download time scales with:
- Study area size
- Time range length
- GEE server load

The computation runs while the download goes on, so the download usually sets the total time.

### Opening the Output

- The store is Zarr v3: reading it needs zarr-python 3 and a recent xarray (`pip install --upgrade "zarr>=3" xarray`).
- Code written for 0.0.1 stores that relies on the `(lat, lon, time)` axis order must use dimension names or transpose: `ds["NDSI_Snow_Cover"].transpose("lat", "lon", "time")`. For a projected CRS the store names the axes `y` and `x`; `ds.rename({"y": "lat", "x": "lon"})` gives back the 0.0.1 names.

### Sums or Means Return `inf`

xarray's `sum` and `mean` (and NumPy's `sum`) add float16 values in float16, which overflows on long series. Convert before reducing:

```python
mean_map = ds["NDSI_Snow_Cover"].astype("float32").mean("time")
```

The dataset returned by the functions is already float64.

### `uint8` Is Refused

`output_dtype="uint8"` works with `interpolation_method="nearest"` only, because `linear` and `cubic` give fractions. Use `nearest`, or keep the default `float16`.

### CRS Issues

Ensure the shapefile has a valid CRS (a `.prj` file):

```python
import geopandas as gpd
gdf = gpd.read_file("input.shp")
gdf = gdf.to_crs("EPSG:4326")
gdf.to_file("output.shp")
```

---

## Citation

If you use SnowMapPy in your research, please cite the paper, and the package and the relevant publications below.

### Paper

Elyoussfi, H., Bechri, H., Bousbaa, M., Belaqziz, S., Sproles, E. A., Acharki, S., Chehbouni, A., and Boudhar, A. (2026). SnowMapPy: An automated GEE Python tool for snow cover mapping and monitoring in the Moroccan Atlas Mountains. *SoftwareX*, 35, 103006. https://doi.org/10.1016/j.softx.2026.103006

```bibtex
@article{elyoussfi2026snowmappy,
  author  = {Elyoussfi, Haytam and Bechri, Hatim and Bousbaa, Mostafa and Belaqziz, Salwa and Sproles, Eric A. and Acharki, Siham and Chehbouni, Abdelghani and Boudhar, Abdelghani},
  title   = {SnowMapPy: An automated GEE Python tool for snow cover mapping and monitoring in the Moroccan Atlas Mountains},
  journal = {SoftwareX},
  volume  = {35},
  pages   = {103006},
  year    = {2026},
  doi     = {10.1016/j.softx.2026.103006}
}
```

### Software

```bibtex
@software{snowmappy2025,
  author       = {Elyoussfi, Haytam and Bechri, Hatim and Bousbaa, Mostafa},
  title        = {SnowMapPy: MODIS Snow Cover Processing for Google Earth Engine},
  year         = {2026},
  version      = {1.0.0},
  publisher    = {GitHub},
  url          = {https://github.com/haytamelyo/SnowMapPy}
}
```

### Related Publications

Elyoussfi, H., Boudhar, A., Belaqziz, S., Bousbaa, M., Bechri, H., Sproles, E. A., and Benzhair, F. (2025). SnowMapPy v1.0: A Python Package for Automated Snow Cover Mapping and Monitoring in Mountain Regions. *EGU General Assembly 2025*, Vienna, Austria, 27 Apr–2 May 2025, EGU25-20632. https://doi.org/10.5194/egusphere-egu25-20632

Bousbaa, M., et al. (2024). An accurate snow cover product for the Moroccan Atlas Mountains. *International Journal of Applied Earth Observation and Geoinformation*, 129, 103851. https://doi.org/10.1016/j.jag.2024.103851

---

## License

MIT License - see [LICENSE](LICENSE) for details. The licences of the packages compiled into the core are in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

The output stores carry the data licence `CC-BY-4.0` in their `license` attribute.

---

## Authors

- **Haytam Elyoussfi** - Lead Developer - [haytam.elyoussfi@um6p.ma](mailto:haytam.elyoussfi@um6p.ma)
- **Hatim Bechri** - [hatim.bechri@uqtr.ca](mailto:hatim.bechri@uqtr.ca)
- **Mostafa Bousbaa** - [Mostafa.bousbaa@um6p.ma](mailto:Mostafa.bousbaa@um6p.ma)

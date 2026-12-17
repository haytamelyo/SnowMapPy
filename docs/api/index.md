# API Reference

Reference for the public Python API of SnowMapPy 1.0.0. The two processing functions,
`process_modis_ndsi_cloud` and `modis_time_series_cloud`, keep the parameters, defaults and return
type of 0.0.1, and every other public name of 0.0.1 is still importable from the same place.

---

## Module Overview

| Module | Contents |
|--------|----------|
| [`SnowMapPy`](core.md) | The top-level package: `process_modis_ndsi_cloud`, `__version__`, re-exports of the main names of `SnowMapPy.cloud` and `SnowMapPy.core`, and the Numba kernels of 0.0.1 |
| [`SnowMapPy.cloud`](cloud.md) | Earth Engine sign-in and loading, `modis_time_series_cloud`, and the 0.0.1 time loop `process_files_array` |
| [`SnowMapPy.core`](core-utils.md) | Helpers kept from 0.0.1: Zarr input and output, spatial operations, temporal interpolation, quality control, dates, console output, memory |

The gap-filling runs in a compiled core written in Rust, shipped in the wheel as `SnowMapPy._core`.
That module is internal: use it through the functions documented here.

`import SnowMapPy` loads only the package and its compiled core. Each public name is imported the
first time it is used, so numba, rasterio, geopandas and the Earth Engine client are loaded only by the
functions that need them.

---

## Quick Reference

### Main Processing Function

```python
from SnowMapPy import process_modis_ndsi_cloud

ds, counters = process_modis_ndsi_cloud(
    project_name="your-gee-project",   # Cloud project registered for Earth Engine
    shapefile_path="study_area.shp",   # study area
    start_date="2020-01-01",           # YYYY-MM-DD
    end_date="2020-12-31",             # YYYY-MM-DD
    output_path="./output",            # writes ./output/study_area_NDSI.zarr
    interpolation_method="nearest",    # "nearest", "linear" or "cubic"
    spatial_correction_method="old",   # "old" (= "elevation_mean"), "new" (= "neighbor_based") or "none"
    output_dtype="float16",            # "float16", "float32", "float64", or "uint8" with "nearest"
)
```

All parameters and their defaults: [`process_modis_ndsi_cloud`](core.md#process_modis_ndsi_cloud).

### Earth Engine Sign-in

Sign in once with the Earth Engine command line tool (or `ee.Authenticate()` in Python):

```bash
earthengine authenticate
```

`process_modis_ndsi_cloud` and `load_modis_cloud_data` then start the Earth Engine session themselves
with `project_name`. To start it explicitly:

```python
from SnowMapPy.cloud import initialize_earth_engine

ok = initialize_earth_engine("your-gee-project")   # True on success, False otherwise
```

See [Google Earth Engine Setup](../gee-setup.md).

### Direct Imports

```python
from SnowMapPy import (
    __version__,                 # "1.0.0"
    process_modis_ndsi_cloud,    # download from Earth Engine, gap-fill, write Zarr
    modis_time_series_cloud,     # gap-fill datasets you already hold, write Zarr
)

from SnowMapPy.cloud import (
    initialize_earth_engine,     # Earth Engine session for a Cloud project
    load_modis_cloud_data,       # Terra, Aqua, their classes and the DEM as lazy datasets
)

from SnowMapPy.core import (
    load_zarr_dataset,           # open a Zarr store with xarray
    get_invalid_modis_classes,   # the MODIS classes treated as missing
)
```

---

## Detailed Documentation

<div class="grid cards" markdown>

-   :material-package-variant:{ .lg .middle } **Core Module**

    ---

    The top-level `SnowMapPy` package: `process_modis_ndsi_cloud`, the version string, the
    re-exported names and the 0.0.1 Numba kernels.

    [:octicons-arrow-right-24: View docs](core.md)

-   :material-cloud:{ .lg .middle } **Cloud Module**

    ---

    Earth Engine sign-in, data loading, `modis_time_series_cloud` and the 0.0.1 time loop.

    [:octicons-arrow-right-24: View docs](cloud.md)

-   :material-tools:{ .lg .middle } **Core Utilities**

    ---

    Zarr input and output, spatial operations, interpolation, quality control, dates, console
    and memory helpers.

    [:octicons-arrow-right-24: View docs](core-utils.md)

</div>

---

## Type Definitions

### Common Parameter Types

| Parameter | Type | Description |
|-----------|------|-------------|
| `project_name` | `str` | Google Cloud project registered for Earth Engine |
| `shapefile_path` | `str` | Path to the `.shp` file of the study area (required) |
| `start_date` | `str` | Start date, `YYYY-MM-DD` |
| `end_date` | `str` | End date, `YYYY-MM-DD` |
| `output_path` | `str` | Folder for the output store and other files |
| `file_name` | `str` or `None` | Name of the output store without `.zarr`; in `process_modis_ndsi_cloud`, `None` (the default) gives `<shapefile name>_NDSI` |
| `interpolation_method` | `str` | `"nearest"` (default), `"linear"` or `"cubic"` |
| `spatial_correction_method` | `str` | `"old"` (default) or its alias `"elevation_mean"`, `"new"` or its alias `"neighbor_based"`, `"none"` |
| `output_dtype` | `str` | Stored type: `"float16"` (default), `"float32"`, `"float64"`, or `"uint8"` with `"nearest"` only |

### Return Types

Both processing functions return a tuple `(ds, counters)`:

| Return | Type | Description |
|--------|------|-------------|
| `ds` | `xarray.Dataset` | The saved store, opened lazily (dask): one variable `NDSI_Snow_Cover` with dims `(lat, lon, time)`, presented as float64 |
| `counters` | `dict` | Pixel counters per output day (empty lists unless `save_pixel_counters=True`) |

The store on disk orders the data as `(time, lat, lon)`, or `(time, y, x)` for a projected CRS; the
returned dataset keeps `(lat, lon, time)` and the names `lat` and `lon`, as in 0.0.1. See
[Output Formats](../user-guide/output.md).

### Counters Dictionary

```python
counters = {
    "date": [...],                    # "YYYY-MM-DD", one entry per output day
    "original_nan_count": [...],      # missing pixels in the study area before gap-filling
    "spatial_filled_count": [...],    # pixels filled by the spatial snow correction
    "temporal_filled_count": [...],   # pixels filled by temporal interpolation
}
```

The keys and values are the same as in 0.0.1. The same numbers are always stored in the Zarr store
as `n_missing_initial`, `n_filled_spatial` and `n_filled_temporal` (int32, one value per day), next to
`n_pixels_roi`, the number of pixels in the study area.

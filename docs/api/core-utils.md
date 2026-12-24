# Core Utilities

## Overview

`SnowMapPy.core` holds the helper functions of 0.0.1: Zarr input and output, spatial operations,
temporal interpolation, date handling, quality control, console output and memory estimates. They
are importable as before and behave as before. The gap-filling of 1.0.0 runs in the compiled core and
does not use the Zarr, interpolation or quality-control helpers; the Earth Engine loader still uses the
date and chunking helpers, and the console helpers print the messages of a run.

Names marked **core only** are importable from `SnowMapPy.core` only; all others are also re-exported
from `SnowMapPy`.

```python
from SnowMapPy.core import get_invalid_modis_classes, validate_modis_date_range

print(get_invalid_modis_classes())  # [200, 201, 211, 237, 239, 250, 254]
start, end, adjusted = validate_modis_date_range("1999-12-01", "2000-12-31", verbose=False)
print(start, adjusted)              # 2000-02-24 True
```

---

## Spatial Utilities

| Function | Description |
|----------|-------------|
| `clip_dem_to_roi(dem_path, roi, save_dir, file_name, oparams_file=None)` | Clip the DEM raster file `dem_path` to the first geometry of `roi` (a GeoDataFrame), set the pixels outside it to NaN, save it with `save_as_zarr` (as float16, its default) as `<save_dir>/<file_name>.zarr` and return it as an `xarray.Dataset` with an `elevation` variable on `(lat, lon)` |
| `check_overlap(src, roi)` | `True` if the bounding box of `roi` overlaps the bounds of the open rasterio dataset `src` |
| `reproject_raster(src_path, dst_path, src_transform, src_crs, dst_transform, dst_crs, shape, method=Resampling.nearest)` | Reproject every band of the raster file `src_path` to `dst_crs`, `dst_transform` and `shape` `(rows, cols)`, written to `dst_path` (rasterio resampling `method`) |
| `reproject_shp(roi, target_crs)` | Return `roi.to_crs(target_crs)` |
| `handle_reprojection(modis_path, dem_path, output_path, priority='MODIS')` | With `priority='MODIS'`, reproject the DEM onto the grid of the MODIS raster; otherwise the MODIS raster onto the grid of the DEM. Written to `output_path` |

---

## Data I/O

| Function | Description |
|----------|-------------|
| `save_as_zarr(ds, output_folder, file_name, chunks=None, compression_level=3, dtype='float16', params_file=None)` | Write `ds` to `<output_folder>/<file_name>.zarr` with Zstandard compression at `compression_level` and return the path. Data variables are cast to `dtype` (`'float16'`, `'float32'` or `'float64'`; `None` keeps their type; any other value, integer types included, raises `ValueError`), coordinates keep their type. `chunks` is `(lat, lon, time)`; `None` picks sizes from the data. `params_file` is ignored |
| `save_as_zarr_optimized(ds, output_folder, file_name, auto_optimize=True, optimization_target='balanced', sample_fraction=0.1, dtype='float16', verbose=True)` | With `auto_optimize`, pick the compression level and chunks with `find_optimal_zarr_params`, then call `save_as_zarr`. Returns `(zarr_path, optimization_results)` |
| `find_optimal_zarr_params(ds, sample_fraction=0.1, compression_levels=None, chunk_factors=None, target_metric='balanced', verbose=True)` | Write a sample of a 3-D dataset with each compression level and chunk shape and return the best for `target_metric` (`'size'`, `'speed'` or `'balanced'`): a dict with `compression_level`, `chunks`, `estimated_size_mb`, `write_speed_mb_s` and `all_results` |
| `load_dem_and_nanmask(dem_data)` | From a Zarr store path or a Dataset with an `elevation` variable, return `(dem, nanmask)`: the 2-D elevation as float64 and the boolean mask of its NaN pixels |
| `load_shapefile(shp_path)` | Return `geopandas.read_file(shp_path)` |
| `load_zarr_dataset(zarr_path)` | Return `xarray.open_zarr(zarr_path)`; opens the stores written by the processing functions |
| `optimal_combination(data, save_dir=None, vname=None, chunk_factors=None, compressors=None, sample_size=256)` | **core only.** Deprecated: does nothing, issues a `DeprecationWarning` and returns `None` |

!!! note "The processing functions do not use `save_as_zarr`"

    `process_modis_ndsi_cloud` and `modis_time_series_cloud` write their store from the compiled
    core, with their own layout and metadata. See [Output Formats](../user-guide/output.md).

### Example

```python
from SnowMapPy.core import load_zarr_dataset

ds = load_zarr_dataset("./output/study_area_NDSI.zarr")
snow = ds["NDSI_Snow_Cover"]        # dims (time, lat, lon), or (time, y, x) for a projected CRS
missing = ds["n_missing_initial"]   # missing pixels per day before gap-filling
print(float(snow.sel(time="2020-03-15").astype("float32").mean()))
```

---

## Temporal Processing

### Interpolation

| Function | Description |
|----------|-------------|
| `interpolate_temporal(data, nanmask, method='nearest')` | Fill the NaN of a `(lat, lon, time)` array along time with `'nearest'`, `'linear'` or `'cubic'` (Numba kernels); pixels where the 2-D `nanmask` is True are left unchanged. Raises `ValueError` for another method or mismatched shapes |
| `get_interpolation_methods()` | Return `['nearest', 'linear', 'cubic']` |
| `validate_interpolation_method(method)` | `True` if `method`, in any case, is one of them |
| `vectorized_interpolation_griddata_parallel(data, nanmask, n_jobs=-1)` | **core only.** Deprecated: calls `interpolate_temporal(data, nanmask, method='nearest')` with a `DeprecationWarning`; `n_jobs` is ignored |

```python
import numpy as np
from SnowMapPy.core import interpolate_temporal

data = np.array([[[10.0, np.nan, 30.0, np.nan]]])   # one pixel, four days
nanmask = np.zeros((1, 1), dtype=bool)
print(interpolate_temporal(data, nanmask, method="linear"))  # [[[10. 20. 30. 30.]]]
```

### Dates and Time Series

| Name | Description |
|------|-------------|
| `MODIS_FIRST_AVAILABLE_DATE` | `"2000-02-24"`, the first MODIS Terra day |
| `MODIS_TERRA_FIRST_AVAILABLE_DATE` | **core only.** `"2000-02-24"` |
| `MODIS_TERRA_LAST_AVAILABLE_DATE` | **core only.** `"2026-12-01"`, the last MODIS Terra day |
| `MODIS_AQUA_FIRST_AVAILABLE_DATE` | **core only.** `"2002-07-04"`, the first MODIS Aqua day |
| `validate_modis_date_range(start_date, end_date, project_name=None, verbose=True)` | Return `(start_date, end_date, adjusted)`. A start before 2000-02-24 is moved to 2000-02-24; with `project_name`, an end after the latest image on Earth Engine is moved to that image's date. Raises `ValueError` for a date that cannot be read, a start after the end, or, after the adjustments, an end less than 6 days after the start |
| `check_aqua_availability(start_date, end_date)` | **core only.** Return a dict with `aqua_available`, `aqua_start_date`, `aqua_end_date` and `reason` for the range |
| `prompt_user_date_adjustment(original_date, adjusted_date, date_type='end')` | Ask on the terminal whether to continue with an adjusted date; `True` to continue |
| `generate_time_series(mod_dates, daysbefore, daysafter)` | Return `(series, movwind, currentday_ind)`: the daily `pandas.DatetimeIndex` from the first to the last date, `range(-daysbefore, daysafter + 1)`, and the index of day 0 in it |
| `extract_date(filename)` | Return the `datetime` of a file name ending in `_YYYY-MM-DD.<extension>` |
| `generate_file_lists(dir_MOD, dir_MYD)` | Return `(MODfiles, MYDfiles)`: the sorted `.zarr` names in each folder that start with the folder's name |
| `get_map_dimensions(dir_MOD, dir_MYD, MODfiles, MYDfiles)` | Return `(row_mod, col_mod, row_myd, col_myd)`, read from the `SCA` array of the first store of each list |
| `calculate_optimal_chunks(shape, dtype=numpy.float32, target_chunk_mb=64.0, max_memory_gb=None)` | Dask chunk sizes for a `(lat, lon, time)` or `(lat, lon)` shape |

---

## Quality Control

| Function | Description |
|----------|-------------|
| `get_invalid_modis_classes()` | Return `[200, 201, 211, 237, 239, 250, 254]`: missing data, no decision, night, inland water, ocean, cloud, detector saturated. These classes are treated as missing |
| `get_valid_modis_classes()` | Return `[1, 2, 3]` (as in 0.0.1; not used by the gap-filling) |
| `validate_modis_class(class_value)` | `True` if `class_value` is in `get_valid_modis_classes()` |
| `create_modis_class_mask(class_data, invalid_classes=None)` | Boolean array, `True` where `class_data` is in `invalid_classes` (default: `get_invalid_modis_classes()`) |
| `apply_modis_quality_mask(value_data, class_data, invalid_classes=None)` | Copy of `value_data` with NaN where the class is invalid |

---

## Console Utilities

| Function | Description |
|----------|-------------|
| `suppress_warnings()` | Ignore all Python warnings, which silences the Zarr, PROJ, xarray and Earth Engine messages. `import SnowMapPy` already ignores all warnings, as 0.0.1 did |
| `print_banner(title=None)` | Print the SnowMapPy banner |
| `print_section(title, char='-', width=40)` | Print a section header |
| `print_config(label, value)` | Print a setting as label and value |
| `print_success(message)`, `print_error(message)`, `print_warning(message)`, `print_info(message)` | Print a status message |
| `print_complete(message=None, elapsed_seconds=None)` | Print the completion message, with the elapsed time if given |
| `green(text)`, `red(text)`, `blue(text)`, `cyan(text)`, `yellow(text)`, `white(text)`, `bold(text)`, `dim(text)` | **core only.** Return `text` with terminal colour or style codes |

---

## Memory Utilities

These helpers measure the memory of the current process or estimate it for the processing model of
0.0.1, which held the output in memory. Their estimates do not describe 1.0.0, whose memory use does
not grow with the length of the time series: see [Memory Optimization](../user-guide/memory.md).
Measuring uses the `psutil` package, which is not a direct dependency of SnowMapPy; the table says
what each helper does without it.

| Function | Description |
|----------|-------------|
| `get_memory_usage_mb()`, `get_memory_usage_gb()` | **core only.** Memory of the current process in MB or GB; `-1` without `psutil` |
| `log_memory(stage, verbose=True)` | **core only.** Print and return the current memory in GB; without `psutil`, print nothing and return `-1` |
| `MemoryTracker(operation_name='', verbose=True)` | **core only.** Context manager that records the process memory on entry and exit; `peak_gb` is the larger of the two (`-1` without `psutil`) |
| `check_memory_available(required_gb, safety_factor=1.5)` | **core only.** `True` if the available memory is at least `required_gb * safety_factor`; always `True` without `psutil` |
| `cleanup(*args)` | **core only.** Delete the given objects and run the garbage collector |
| `estimate_array_memory_gb(shape, dtype=numpy.float64)` | **core only.** Size of a NumPy array in GB |
| `estimate_dataset_memory(n_days, lat_pixels, lon_pixels, dtype='float64')` | **core only.** Estimates of the 0.0.1 model, as a dict |
| `print_memory_summary(config)` | **core only.** Print the estimates of `estimate_dataset_memory` for a configuration dict |
| `estimate_memory_for_processing(n_time, n_lat, n_lon, save_original=False, dtype='float32')` | Estimates of the 0.0.1 model, as a dict |

```python
from SnowMapPy.core import get_memory_usage_mb

current_mb = get_memory_usage_mb()
print(f"Current memory: {current_mb:.1f} MB")
```

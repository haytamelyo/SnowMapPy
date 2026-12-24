# Core Module

The top-level `SnowMapPy` package. It holds the main entry point, `process_modis_ndsi_cloud`, the
version string, re-exports of the main names of [`SnowMapPy.cloud`](cloud.md) and
[`SnowMapPy.core`](core-utils.md), and the Numba kernels of 0.0.1. Apart from `__version__` and
`__author__`, each name is imported on first use, so `import SnowMapPy` stays fast.

---

## process_modis_ndsi_cloud

The main entry point. It downloads MODIS Terra (MOD10A1) and Aqua (MYD10A1) daily snow cover and the
SRTM DEM from Google Earth Engine for a study area and a date range, gap-fills the snow cover and
writes it as a Zarr store. Each day is downloaded once and processed while the download goes on;
memory holds one batch of input days at a time (at most 64), so it does not grow with the length of the time series.

The parameters, defaults and return type are those of 0.0.1, and the output values are identical,
bit for bit, to those of 0.0.1.

### Signature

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
    output_dtype: str = "float16",
) -> Tuple[xarray.Dataset, dict]: ...
```

### Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `project_name` | `str` | *required* | Google Cloud project registered for Earth Engine. Sign in first with `earthengine authenticate` |
| `shapefile_path` | `str` | *required* | Shapefile of the study area. The data are clipped to its first geometry |
| `start_date` | `str` | *required* | Start date, `YYYY-MM-DD`. A date before 2000-02-24 (first Terra image) is moved to 2000-02-24 |
| `end_date` | `str` | *required* | End date, `YYYY-MM-DD`. A date after the latest image on Earth Engine is moved to that image's date |
| `output_path` | `str` | *required* | Folder for the output store and the other files |
| `file_name` | `str` or `None` | `None` | Name of the output store, without `.zarr`. `None` gives `<shapefile name>_NDSI` |
| `crs` | `str` | `"EPSG:4326"` | CRS of the output grid. Earth Engine reprojects the data on its servers |
| `save_original_data` | `bool` | `False` | Also save the downloaded Terra, Aqua and DEM data as Zarr stores; the gap-filling then reads these copies, so nothing is downloaded twice |
| `terra_file_name` | `str` | `"MOD"` | Store name of the saved Terra data |
| `aqua_file_name` | `str` | `"MYD"` | Store name of the saved Aqua data |
| `dem_file_name` | `str` | `"DEM"` | Store name of the saved DEM |
| `interpolation_method` | `str` | `"nearest"` | Temporal interpolation: `"nearest"`, `"linear"` or `"cubic"` |
| `spatial_correction_method` | `str` | `"old"` | Spatial snow correction: `"old"` or `"elevation_mean"`, `"new"` or `"neighbor_based"`, `"none"` |
| `save_pixel_counters` | `bool` | `False` | Write the pixel counters to a CSV file and return them in `counters` |
| `verbose` | `bool` | `True` | Print the run settings and a progress bar |
| `output_dtype` | `str` | `"float16"` | Stored type: `"float16"`, `"float32"` or `"float64"`; `"uint8"` with `"nearest"` only |

Aqua data start on 2002-07-04: before that day the run uses Terra only. Terra data end on 2026-12-01:
after that day the run uses Aqua only.

### Returns

A tuple `(ds, counters)`:

1. **`ds`** (`xarray.Dataset`): the saved store, opened lazily (dask) and presented as float64, with
   one variable `NDSI_Snow_Cover` of dims `(lat, lon, time)`, the coordinates `lat`, `lon` and
   `time`, the grid mapping `spatial_ref`, and the attributes of the store. For a projected CRS,
   `lat` and `lon` hold the y and x coordinates in the units of the CRS, as in 0.0.1. What you
   analyse in memory is exactly what is on disk. The values are read when you use them, so the store
   must stay in place until then: give each run its own `file_name`. If another run has replaced the
   store, or it was written again, reading `ds` raises `RuntimeError`. `ds.load()` gives a dataset of
   its own, in memory as in 0.0.1: call it before you change values in place or save `ds` over its
   own store.
2. **`counters`** (`dict`): the keys `date`, `original_nan_count`, `spatial_filled_count` and
   `temporal_filled_count`, each a list with one entry per output day; the lists are empty unless
   `save_pixel_counters=True`. See [Counters Dictionary](index.md#counters-dictionary).

!!! note "Returned values compared with 0.0.1"

    With `"nearest"` the returned values are the same as those 0.0.1 returned. With `"linear"` and
    `"cubic"`, 0.0.1 returned the float64 values from before the float16 rounding of the saved file;
    1.0.0 returns the saved values. The difference is at most about 0.03.

### Files Written

All files go to `output_path`:

| File | When | Content |
|------|------|---------|
| `<file_name>.zarr` | always | Zarr v3 store: `NDSI_Snow_Cover` with dims `(time, lat, lon)`, or `(time, y, x)` for a projected CRS, and the pixel counters `n_pixels_roi`, `n_missing_initial`, `n_filled_spatial`, `n_filled_temporal` |
| `<file_name>_pixel_counters.csv` | `save_pixel_counters=True` | Columns `date`, `original_nan_count`, `spatial_filled_count`, `temporal_filled_count`, as in 0.0.1 |
| `<terra_file_name>.zarr`, `<terra_file_name>_class.zarr` | `save_original_data=True` | Downloaded Terra values and quality classes |
| `<aqua_file_name>.zarr`, `<aqua_file_name>_class.zarr` | `save_original_data=True`, Aqua available | Downloaded Aqua values and quality classes |
| `<dem_file_name>.zarr` | `save_original_data=True` | Downloaded DEM |

Open the output with `xarray.open_zarr("<output_path>/<file_name>.zarr")`. Layout, compression and
metadata of the store: [Output Formats](../user-guide/output.md).

### Interpolation Methods

Each output day is filled from the 6-day window around it (3 days before, the day, 2 days after).

| Value | Description |
|-------|-------------|
| `"nearest"` | The closest earlier valid value; if there is none, the closest later one (default) |
| `"linear"` | Linear interpolation between the valid values before and after the gap; at the edges, the nearest valid value |
| `"cubic"` | Catmull-Rom cubic spline; linear interpolation when there are too few valid values; at the edges, the nearest valid value |

Details: [Interpolation Methods](../user-guide/interpolation.md).

### Spatial Correction Methods

| Value | Description |
|-------|-------------|
| `"old"` or `"elevation_mean"` | Missing pixels higher than the mean elevation of the snow-covered pixels (value 100) are set to 100, unless too many pixels above 1000 m are missing that day or too few pixels are snow-covered (default; the command line calls it `elevation_mean`) |
| `"new"` or `"neighbor_based"` | A missing pixel at 1000 m or higher is set to 100 when it lies higher than the mean elevation of its snow-covered neighbours |
| `"none"` | No spatial correction |

Details: [Spatial Correction](../user-guide/spatial-correction.md).

### Output Types

| `output_dtype` | Stored as | Notes |
|----------------|-----------|-------|
| `"float16"` | float16, NaN for missing | Default, as in 0.0.1 |
| `"float32"`, `"float64"` | float32, float64, NaN for missing | Larger store; keeps more of the precision of `"linear"` and `"cubic"` |
| `"uint8"` | whole numbers 0 to 100, 255 for missing | Opt-in, `"nearest"` only. The store has `_FillValue: 255`, so xarray reads missing pixels back as NaN. Refused before any download with `"linear"` or `"cubic"`; a value that is not a whole number stops the run with an error (nothing is rounded) |

Other integer types are refused with a `ValueError`.

### Example

```python
from SnowMapPy import process_modis_ndsi_cloud

# Basic usage: writes ./output/study_area_NDSI.zarr
ds, counters = process_modis_ndsi_cloud(
    project_name="your-gee-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
)

# More options
ds, counters = process_modis_ndsi_cloud(
    project_name="your-gee-project",
    shapefile_path="study_area.shp",
    start_date="2015-10-01",
    end_date="2020-09-30",
    output_path="./output",
    file_name="snow_cover_multiyear",
    crs="EPSG:32629",                       # UTM zone 29N, reprojected by Earth Engine
    interpolation_method="linear",
    spatial_correction_method="elevation_mean",
    save_original_data=True,                # also keep MOD.zarr, MYD.zarr, DEM.zarr...
    save_pixel_counters=True,               # also write snow_cover_multiyear_pixel_counters.csv
)

# Access results
snow = ds["NDSI_Snow_Cover"]                # dims (lat, lon, time)
print(f"Processed {ds.sizes['time']} days on {ds.sizes['lat']} x {ds.sizes['lon']} pixels")
print(f"Pixels filled by interpolation: {sum(counters['temporal_filled_count'])}")
```

### Raises

| Exception | Condition |
|-----------|-----------|
| `ValueError` | `interpolation_method`, `spatial_correction_method` or `output_dtype` is not accepted, or `output_dtype="uint8"` with `"linear"` or `"cubic"` (checked before any download) |
| `ValueError` | A date cannot be read, the start date is after the end date, or, after the dates are adjusted, the end date is less than 6 days after the start date |
| `ValueError` | `crs` cannot describe the grid: it has no X and Y axes, or the grid lies outside the area where it is defined |
| `RuntimeError` | Earth Engine cannot be initialized with `project_name`, or the shapefile cannot be turned into an Earth Engine geometry |
| `RuntimeError` | The compiled core stops the run, for example a `"uint8"` result with a value that is not a whole number |

---

## __version__

Package version string.

```python
from SnowMapPy import __version__

print(__version__)  # "1.0.0"
```

`SnowMapPy.__author__` holds the author list: `"Haytam Elyoussfi, Hatim Bechri, Mostafa Bousbaa"`.

---

## Re-exported Names

These names can be imported from `SnowMapPy` as well as from the module where they are documented.

| Names | Documented in |
|-------|---------------|
| `modis_time_series_cloud`, `load_modis_cloud_data`, `initialize_earth_engine`, `process_files_array` | [Cloud Module](cloud.md) |
| `save_as_zarr`, `save_as_zarr_optimized`, `find_optimal_zarr_params`, `load_dem_and_nanmask`, `load_shapefile`, `load_zarr_dataset` | [Core Utilities: Data I/O](core-utils.md#data-io) |
| `clip_dem_to_roi`, `check_overlap`, `reproject_raster`, `reproject_shp`, `handle_reprojection` | [Core Utilities: Spatial Utilities](core-utils.md#spatial-utilities) |
| `interpolate_temporal`, `get_interpolation_methods`, `validate_interpolation_method`, `extract_date`, `generate_file_lists`, `get_map_dimensions`, `generate_time_series`, `validate_modis_date_range`, `MODIS_FIRST_AVAILABLE_DATE`, `prompt_user_date_adjustment`, `calculate_optimal_chunks` | [Core Utilities: Temporal Processing](core-utils.md#temporal-processing) |
| `validate_modis_class`, `get_valid_modis_classes`, `get_invalid_modis_classes`, `create_modis_class_mask`, `apply_modis_quality_mask` | [Core Utilities: Quality Control](core-utils.md#quality-control) |
| `suppress_warnings`, `print_banner`, `print_section`, `print_config`, `print_success`, `print_error`, `print_warning`, `print_info`, `print_complete` | [Core Utilities: Console Utilities](core-utils.md#console-utilities) |
| `estimate_memory_for_processing` | [Core Utilities: Memory Utilities](core-utils.md#memory-utilities) |

---

## Numba Kernels of 0.0.1

The JIT-compiled kernels of 0.0.1, kept for code that calls them. They are available from `SnowMapPy`
only. The gap-filling of 1.0.0 runs in the compiled core and does not call them; Numba compiles each
kernel on its first call. The 3-D kernels take `(lat, lon, time)` arrays and, where they have one, a
2-D boolean `nanmask` of shape `(lat, lon)`.

| Name | Description |
|------|-------------|
| `interpolate_nearest_3d(data, nanmask)` | Fill each NaN along time with the closest earlier valid value or, if there is none, the closest later one. Pixels where `nanmask` is True are left unchanged |
| `interpolate_linear_3d(data, nanmask)` | Linear interpolation between the valid values before and after each gap; edges take the nearest valid value. Pixels where `nanmask` is True are left unchanged |
| `interpolate_cubic_3d(data, nanmask)` | Catmull-Rom cubic spline; linear when there are too few valid values; edges take the nearest valid value. Pixels where `nanmask` is True are left unchanged |
| `merge_terra_aqua_3d(terra_data, aqua_data, terra_class, aqua_class, invalid_classes)` | Terra where it is valid, else Aqua where it is valid, else NaN. A value is invalid when it is NaN or its class is in `invalid_classes` |
| `apply_elevation_snow_correction(ndsi_data, dem, threshold_elevation=1000.0, snow_threshold=100.0, max_gap_ratio=0.6)` | On a 2-D day: set missing pixels higher than the mean elevation of the pixels equal to `snow_threshold` to `snow_threshold`, unless no pixel lies above `threshold_elevation`, the share of missing pixels above it reaches `max_gap_ratio`, or too few pixels are snow-covered. Returns the corrected array |
| `apply_spatial_snow_correction(ndsi_data, dem, window_size=3, min_elevation=1000.0)` | On a 2-D day: set a missing pixel at `min_elevation` or higher to 100 when it lies higher than the mean elevation of the snow-covered pixels in its `window_size` x `window_size` neighbourhood. Returns `(corrected array, number of pixels filled)` |
| `clip_values_3d(data, min_val, max_val)` | Clip the non-NaN values to `[min_val, max_val]` |
| `apply_nanmask_3d(data, nanmask)` | Set every time step to NaN where `nanmask` is True |
| `INVALID_CLASSES` | float64 array of the masked MODIS classes: 200, 201, 211, 237, 239, 250, 254 |

# Cloud Module

## Overview

`SnowMapPy.cloud` connects to Google Earth Engine, loads the MODIS data and runs the gap-filling.
Its public names, all also importable from `SnowMapPy`:

| Name | Purpose |
|------|---------|
| [`process_modis_ndsi_cloud`](core.md#process_modis_ndsi_cloud) | Download, gap-fill and save in one call (documented on the [Core Module](core.md) page) |
| [`initialize_earth_engine`](#initialize_earth_engine) | Start an Earth Engine session for a Cloud project |
| [`load_modis_cloud_data`](#load_modis_cloud_data) | Load Terra, Aqua, their quality classes and the DEM as lazy xarray datasets |
| [`modis_time_series_cloud`](#modis_time_series_cloud) | Gap-fill datasets you already hold and save the result |
| [`process_files_array`](#process_files_array) | The 0.0.1 time loop, kept unchanged |

---

## initialize_earth_engine

Start an Earth Engine session for a Cloud project. `load_modis_cloud_data` and
`process_modis_ndsi_cloud` call it themselves, so you need it only to work with Earth Engine directly.

### Signature

```python
def initialize_earth_engine(project_name, force_auth=False): ...
```

### Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `project_name` | `str` | *required* | Google Cloud project registered for Earth Engine |
| `force_auth` | `bool` | `False` | Run the browser sign-in even if a session can be started with the saved credentials |

### Returns

`True` if the session started, `False` otherwise (the reason is printed).

### Example

```python
from SnowMapPy.cloud import initialize_earth_engine

if not initialize_earth_engine("your-gee-project"):
    raise SystemExit("Earth Engine is not available")
```

### Notes

- Sign in once beforehand with `earthengine authenticate` (or `ee.Authenticate()` in Python). If no
  session can be started with the saved credentials, the function opens the browser sign-in itself.
- The project must be registered for Earth Engine. See [Google Earth Engine Setup](../gee-setup.md).

---

## load_modis_cloud_data

Load MODIS Terra (MOD10A1) and Aqua (MYD10A1) daily snow cover with their quality classes, and the
SRTM DEM, for a study area and a date range. The datasets are lazy (dask): pixels are downloaded only
when they are read, and again at each read, so call `.load()` on a dataset (or save it) to use it
more than once.

### Signature

```python
def load_modis_cloud_data(project_name, shapefile_path, start_date, end_date, crs="EPSG:4326"): ...
```

### Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `project_name` | `str` | *required* | Google Cloud project registered for Earth Engine |
| `shapefile_path` | `str` | *required* | Shapefile of the study area |
| `start_date` | `str` | *required* | Start date, `YYYY-MM-DD`; a date before 2000-02-24 is moved to 2000-02-24 |
| `end_date` | `str` | *required* | End date, `YYYY-MM-DD`; a date after the latest image is moved to that image's date |
| `crs` | `str` | `"EPSG:4326"` | CRS of the grid; Earth Engine reprojects the data on its servers |

### Returns

A tuple `(terra_value, aqua_value, terra_class, aqua_class, dem, roi_gdf)`:

| Item | Type | Content |
|------|------|---------|
| `terra_value` | `xarray.Dataset` | Variable `NDSI_Snow_Cover` |
| `aqua_value` | `xarray.Dataset` or `None` | Variable `NDSI_Snow_Cover`; `None` when the range ends before 2002-07-04 |
| `terra_class` | `xarray.Dataset` | Variable `NDSI_Snow_Cover_Class` |
| `aqua_class` | `xarray.Dataset` or `None` | Variable `NDSI_Snow_Cover_Class`; `None` like `aqua_value` |
| `dem` | `xarray.Dataset` | Variable `elevation`, on the same grid as the MODIS data |
| `roi_gdf` | `geopandas.GeoDataFrame` | The study area in `crs` |

The spatial dimensions are named `lat` and `lon`, also for a projected CRS (where they hold y and x),
and `lat` runs from north to south. The datasets are clipped to the first geometry of the shapefile.

Terra's last day was 2026-12-01. The later days are in the Terra datasets too, without values, so that
the gap-filling takes them from Aqua alone (see [the algorithm](../user-guide/algorithm.md)).

### Raises

| Exception | Condition |
|-----------|-----------|
| `RuntimeError` | Earth Engine cannot be initialized, or the shapefile cannot be turned into an Earth Engine geometry |
| `ValueError` | A date cannot be read, the start date is after the end date, or, after the dates are adjusted, the end date is less than 6 days after the start date |

---

## modis_time_series_cloud

Gap-fill MODIS datasets you already hold (from `load_modis_cloud_data`, from stores saved with
`save_original_data=True`, or built yourself) and write the result as a Zarr store. The inputs are
read one batch of days at a time (a stored time chunk, at most 64 days), lazily if they are dask-backed or opened from disk, and the output is
written while the computation runs, so memory does not grow with the length of the time series. It
takes its place once it is complete: a run that fails leaves an earlier output of its name as it was. The
parameters, defaults and return type are those of 0.0.1.

### Signature

```python
def modis_time_series_cloud(
    mod_ds: xarray.Dataset,
    myd_ds: xarray.Dataset,
    mod_class_ds: xarray.Dataset,
    myd_class_ds: xarray.Dataset,
    dem_ds: xarray.Dataset,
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
    target_crs: str = None,
) -> Tuple[xarray.Dataset, dict]: ...
```

### Parameters

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `mod_ds` | `xarray.Dataset` | *required* | Terra values in the variable `var_name`, dims `lat`, `lon`, `time` in any order |
| `myd_ds` | `xarray.Dataset` or `None` | *required* | Aqua values on the same grid, or `None` for Terra only |
| `mod_class_ds` | `xarray.Dataset` | *required* | Terra quality classes in the variable `NDSI_Snow_Cover_Class` |
| `myd_class_ds` | `xarray.Dataset` or `None` | *required* | Aqua quality classes, or `None` |
| `dem_ds` | `xarray.Dataset` | *required* | Elevation in metres in the variable `elevation`, dims `lat` and `lon` (a single time step is accepted) |
| `output_zarr` | `str` | *required* | Folder of the output store |
| `file_name` | `str` | *required* | Name of the output store, without `.zarr`; it may hold folders inside `output_zarr`, such as `"2020/basin"` |
| `var_name` | `str` | `"NDSI_Snow_Cover"` | Name of the snow cover variable, in the inputs and in the output |
| `source` | `str` | `"cloud"` | Kept for compatibility; the dimensions are found by name |
| `oparams_file` | `str` or `None` | `None` | Deprecated, ignored |
| `interpolation_method` | `str` | `"nearest"` | `"nearest"`, `"linear"` or `"cubic"` (see [Interpolation Methods](core.md#interpolation-methods)) |
| `spatial_correction_method` | `str` | `"old"` | `"old"` or `"elevation_mean"`, `"new"` or `"neighbor_based"`, `"none"` (see [Spatial Correction Methods](core.md#spatial-correction-methods)) |
| `verbose` | `bool` | `True` | Print messages and a progress bar |
| `save_pixel_counters` | `bool` | `False` | Write `<file_name>_pixel_counters.csv` in `output_zarr` and return the counters |
| `output_dtype` | `str` | `"float16"` | Stored type: `"float16"`, `"float32"` or `"float64"`; `"uint8"` with `"nearest"` only (see [Output Types](core.md#output-types)) |
| `target_crs` | `str` | `None` | CRS of the grid, written in the metadata; `None` means EPSG:4326. With a projected CRS the store names its dimensions `y` and `x` |

Days are matched by calendar date, so the classes may cover other days than the values, and a day
with no image counts as all missing. The daily series
runs from the first to the last Terra date; its first 3 and last 2 days serve only as window padding,
so the output starts 3 days after the first Terra date and ends 2 days before the last one.

### Returns

The same as [`process_modis_ndsi_cloud`](core.md#returns): `(ds, counters)`, where `ds` is the saved
store `<output_zarr>/<file_name>.zarr` opened lazily, one variable `var_name` with dims
`(lat, lon, time)` presented as float64, and `counters` the pixel counters dictionary (empty lists
unless `save_pixel_counters=True`). `ds` reads its values from the store when they are used: give
each run its own `file_name`, and call `ds.load()` before you change values in place or save `ds`
over its own store.

### Raises

| Exception | Condition |
|-----------|-----------|
| `ValueError` | An option is not accepted (as for `process_modis_ndsi_cloud`), a dataset lacks `var_name`, Terra and Aqua grids differ in size, the output would replace a store its inputs are read from, or `target_crs` cannot describe the grid |
| `RuntimeError` | The compiled core stops the run, for example fewer than 6 days of input, a DEM on another grid than the snow cover, or a `"uint8"` result with a value that is not a whole number |

### Example

From the loader:

```python
from SnowMapPy.cloud import load_modis_cloud_data, modis_time_series_cloud

terra, aqua, terra_class, aqua_class, dem, roi = load_modis_cloud_data(
    "your-gee-project", "study_area.shp", "2020-01-01", "2020-12-31", crs="EPSG:4326",
)

ds, counters = modis_time_series_cloud(
    terra, aqua, terra_class, aqua_class, dem,
    output_zarr="./output",
    file_name="study_area_NDSI",
    target_crs="EPSG:4326",          # the CRS given to the loader
)
```

From the stores written by `process_modis_ndsi_cloud(..., save_original_data=True)`, for example to
try another interpolation method without downloading again:

```python
import xarray as xr
from SnowMapPy import modis_time_series_cloud

terra = xr.open_zarr("./output/MOD.zarr")
terra_class = xr.open_zarr("./output/MOD_class.zarr")
aqua = xr.open_zarr("./output/MYD.zarr")              # absent if the range ends before 2002-07-04:
aqua_class = xr.open_zarr("./output/MYD_class.zarr")  # pass None for both
dem = xr.open_zarr("./output/DEM.zarr")

ds, counters = modis_time_series_cloud(
    terra, aqua, terra_class, aqua_class, dem,
    output_zarr="./output",
    file_name="study_area_NDSI_linear",
    interpolation_method="linear",
    save_pixel_counters=True,
)
```

Pass `target_crs` with the CRS of the saved data when it is not EPSG:4326.

---

## process_files_array

The time loop of 0.0.1, kept unchanged for code that calls it. It runs on NumPy and the Numba
kernels, keeps the whole output in memory and returns float64 values before any rounding. The
processing functions of 1.0.0 do not call it: their compiled core reproduces its values bit for bit
and writes them to disk as it goes.

### Signature

```python
def process_files_array(
    series: pandas.DatetimeIndex,
    movwind: range,
    currentday_ind: int,
    mod_data: xarray.Dataset,
    myd_data: xarray.Dataset,
    mod_class_data: xarray.Dataset,
    myd_class_data: xarray.Dataset,
    dem: numpy.ndarray,
    nanmask: numpy.ndarray,
    daysbefore: int,
    daysafter: int,
    var_name: str,
    interpolation_method: Literal["nearest", "linear", "cubic"] = "nearest",
    spatial_correction_method: Literal["old", "new", "none", "elevation_mean", "neighbor_based"] = "old",
    verbose: bool = True,
    save_pixel_counters: bool = False,
) -> Tuple[numpy.ndarray, list, dict]: ...
```

### Parameters

| Parameter | Description |
|-----------|-------------|
| `series`, `movwind`, `currentday_ind` | The daily series, the window offsets and the index of the current day in the window, as returned by `generate_time_series(dates, 3, 2)` |
| `mod_data`, `myd_data` | Terra and Aqua values (variable `var_name`), dims `(lat, lon, time)`, with `time` as `YYYY-MM-DD` strings, as 0.0.1 prepared them. `myd_data` cannot be `None` |
| `mod_class_data`, `myd_class_data` | Terra and Aqua classes (variable `NDSI_Snow_Cover_Class`), same layout |
| `dem`, `nanmask` | 2-D elevation and mask of the pixels outside the study area, as returned by `load_dem_and_nanmask` |
| `daysbefore`, `daysafter` | Days before and after the current day in the window: 3 and 2 |
| `var_name` | Name of the snow cover variable |
| `interpolation_method`, `spatial_correction_method` | As for `process_modis_ndsi_cloud` |
| `verbose` | Show a progress bar |
| `save_pixel_counters` | Fill the counters dictionary |

### Returns

`(out_arr, out_dates, counters)`: a float64 array `(lat, lon, time)` of the output days, the list of
their dates, and the counters dictionary (empty lists unless `save_pixel_counters=True`).

---

## Data Sources

### MODIS Snow Cover Products

| Product | Satellite | Earth Engine collection | Bands used | Days |
|---------|-----------|-------------------------|------------|------|
| MOD10A1 | Terra | `MODIS/061/MOD10A1` | `NDSI_Snow_Cover`, `NDSI_Snow_Cover_Class` | 2000-02-24 to 2026-12-01 |
| MYD10A1 | Aqua | `MODIS/061/MYD10A1` | `NDSI_Snow_Cover`, `NDSI_Snow_Cover_Class` | From 2002-07-04 |

### DEM Data

| Product | Earth Engine asset | Band used |
|---------|--------------------|-----------|
| SRTM | `USGS/SRTMGL1_003` | `elevation` |

The DEM is read on the same grid as the MODIS data. Pixels where it is missing are treated as outside
the study area.

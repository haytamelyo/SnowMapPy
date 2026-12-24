# Output Formats

Understanding and working with SnowMapPy output data.

---

## Zarr Output Format

SnowMapPy writes its result as a **Zarr v3** store, `<output_path>/<file_name>.zarr`. The default `file_name` is the name of the shapefile followed by `_NDSI` (for `study_area.shp`: `study_area_NDSI.zarr`); on the command line it is set with `-n`.

### Why Zarr?

| Feature | Benefit |
|---------|---------|
| **Chunked storage** | Read one day or one pixel's time series without reading the whole store |
| **Compression** | zstd on every chunk; chunks that are entirely missing are not written |
| **Few files** | At most 19 files while the data fit in one shard file |
| **Checksums** | Every chunk carries one (those of the snow cover two: zstd's own and a crc32c), so reading a damaged file gives an error, not wrong values |
| **Lazy loading** | xarray and Dask read only what a computation needs |

Chunks are 32 days x 64 x 64 px, stored in one shard file of up to 131,072 chunks (about 36 years of a 900 x 1,300 px region); a larger store is split along time into further shard files. On three real outputs (one year and two four-month periods), the store is 45 to 76 % smaller than with SnowMapPy 0.0.1 and holds 18 files, where 0.0.1 wrote one file per chunk (126 to 369 files).

!!! note "Reading Zarr v3"

    Reading the store needs zarr-python 3 and a recent xarray. An environment that still has zarr 2 must upgrade: `pip install --upgrade "zarr>=3" xarray`. Tools that read only Zarr v2 cannot open it; export the data to GeoTIFF or NetCDF for them (see [Exporting to Other Formats](#exporting-to-other-formats)).

### Output Structure

```text
output/
├── study_area_NDSI.zarr/
│   ├── zarr.json              # group: global attributes and the metadata of every array
│   ├── NDSI_Snow_Cover/
│   │   ├── zarr.json          # shape, data type, chunks, codecs, attributes
│   │   └── c/0/0/0            # one shard file holding every stored chunk
│   ├── time/                  # zarr.json + c/0
│   ├── lat/                   # y/ for a projected CRS
│   ├── lon/                   # x/ for a projected CRS
│   ├── spatial_ref/           # grid mapping (CRS description), attributes only
│   ├── n_pixels_roi/          # pixel counters (see below)
│   ├── n_missing_initial/
│   ├── n_filled_spatial/
│   └── n_filled_temporal/
└── study_area_NDSI_pixel_counters.csv   # only with save_pixel_counters=True / --save-counters
```

With `save_original_data=True` (`--save-original`), the downloaded inputs are saved beside it as `MOD.zarr`, `MOD_class.zarr`, `MYD.zarr`, `MYD_class.zarr` and `DEM.zarr` (names set by `terra_file_name`, `aqua_file_name` and `dem_file_name`; no Aqua stores for a period without Aqua data).

---

## Loading Output Data

### With xarray (Recommended)

```python
import xarray as xr

# Open the dataset (lazily: nothing is read yet)
ds = xr.open_zarr("output/study_area_NDSI.zarr")

# View structure
print(ds)

# Access the snow cover variable
ndsi = ds["NDSI_Snow_Cover"]
print(ndsi.dims)  # ('time', 'lat', 'lon'), or ('time', 'y', 'x') for a projected CRS
```

!!! warning "Sums and means of float16 data"

    The store keeps the values as float16. NumPy accumulates float16 data in float16, which overflows on large sums: `ds["NDSI_Snow_Cover"].mean()` returns `inf`. Convert first:

    ```python
    import xarray as xr

    ds = xr.open_zarr("output/study_area_NDSI.zarr")
    mean_map = ds["NDSI_Snow_Cover"].astype("float32").mean("time")
    ```

!!! info "Dimension order"

    `NDSI_Snow_Cover` is stored as `(time, lat, lon)`; SnowMapPy 0.0.1 stored `(lat, lon, time)`. Code that selects by name (`ds.sel(time=...)`, `ds.isel(lat=...)`) works unchanged; code that relies on the axis positions must use names or transpose: `ds["NDSI_Snow_Cover"].transpose("lat", "lon", "time")`.

### Returned Dataset

`process_modis_ndsi_cloud` and `modis_time_series_cloud` return the saved store, opened lazily (Dask) and presented as in 0.0.1: dimensions `(lat, lon, time)` with the names `lat` and `lon` (also for a projected CRS), values as float64. What you analyse in memory is exactly what is on disk. Call `.load()` before you change values in place or save the dataset over its own store: it then has a copy of its own in memory, as in 0.0.1.

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
)
snow = result["NDSI_Snow_Cover"]  # (lat, lon, time), float64, read from the store on demand
```

With `nearest`, the returned values are the same as 0.0.1 returned. With `linear` and `cubic`, 0.0.1 returned the float64 values from before the float16 rounding of the saved file; 1.0.0 returns the saved float16 values (a difference of at most about 0.03).

### With Dask (For Large Data)

`xr.open_zarr` already returns Dask-backed arrays, one Dask chunk per stored chunk (32 days x 64 x 64 px):

```python
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")

# Operations are lazy
mean_snow = ds["NDSI_Snow_Cover"].astype("float32").mean(dim="time")

# Compute when ready
result = mean_snow.compute()
```

### Direct Zarr Access

```python
import zarr

# Low-level access
group = zarr.open_group("output/study_area_NDSI.zarr", mode="r")
print(sorted(group.array_keys()))

snow = group["NDSI_Snow_Cover"]
print(snow.shape, snow.dtype, snow.chunks, snow.shards)
```

---

## Data Variables

### NDSI_Snow_Cover (Primary Output)

| Attribute | Value |
|-----------|-------|
| Name | `NDSI_Snow_Cover` |
| Long name | Gap-filled MODIS NDSI snow cover |
| Values | NDSI x 100, from 0 to 100 (the MOD10A1/MYD10A1 `NDSI_Snow_Cover` convention); not a snow cover fraction |
| Units | `1` |
| Valid range | 0 to 100 |
| Dimensions | `(time, lat, lon)`, or `(time, y, x)` for a projected CRS |
| Data Type | float16 (default); float32, float64 or uint8 on request |
| No Data | NaN (uint8: 255, read back as NaN) |

What a value means:

- **NaN outside the study area**: the pixel is outside the shapefile (or has no DEM value: SRTM covers the land between 56° S and 60° N).
- **0 below 1000 m**: every pixel below 1000 m is set to 0, whatever was observed. A 0 there does not mean that no snow was seen.
- **0 to 100 elsewhere**: the observed or gap-filled NDSI snow cover.
- **NaN above 1000 m inside the study area**: no valid value in the 6-day window and no spatial fill.

### Data Types

| `output_dtype` / `--output-dtype` | Stored as | Missing pixels |
|-----------------------------------|-----------|----------------|
| `float16` (default) | float16; whole values 0 to 100 are exact, fractions from `linear` and `cubic` are rounded | NaN |
| `float32`, `float64` | float32, float64 | NaN |
| `uint8` (opt-in, `nearest` only) | whole numbers 0 to 100 | 255, with `_FillValue: 255`, so xarray reads it back as NaN |

`uint8` is refused before any work with `linear` or `cubic`, and a result with a value that is not a whole number stops the run with an error: nothing is rounded. On three real outputs it was 10 to 16 % smaller than float16, with the same values. xarray decodes a `uint8` store to float32 with NaN for missing pixels.

### Coordinates

| Coordinate | Description |
|------------|-------------|
| `time` | Stored as int32 "days since 1970-01-01" (proleptic Gregorian calendar); xarray decodes it to dates |
| `lat` | Latitude, `degrees_north`, float64; from north to south for data downloaded by SnowMapPy |
| `lon` | Longitude, `degrees_east`, float64 |
| `y`, `x` | For a projected CRS, instead of `lat` and `lon`: projection coordinates in the units of the CRS |
| `spatial_ref` | Grid mapping: the CRS as `crs_wkt` and `spatial_ref` (WKT) and the pixel grid as `GeoTransform`, read by rioxarray |

---

## Exporting to Other Formats

The examples below use rioxarray, which is installed with SnowMapPy. GeoTIFF and NetCDF have no float16, so the data are converted to float32 first.

### GeoTIFF (Single Time Step)

```python
import rioxarray  # adds the .rio accessor
import xarray as xr

# Load data
ds = xr.open_zarr("output/study_area_NDSI.zarr")

# Select a single day
day = ds["NDSI_Snow_Cover"].sel(time="2020-01-15").astype("float32")

# Write GeoTIFF (the CRS and pixel grid come from spatial_ref)
day.rio.to_raster("snow_cover_2020-01-15.tif", compress="LZW")
```

### GeoTIFF Stack (Multi-Band)

```python
import rioxarray  # adds the .rio accessor
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")

# One band per day; select a period first, the stack is loaded in memory
stack = ds["NDSI_Snow_Cover"].sel(time=slice("2020-01-01", "2020-03-31")).astype("float32")
stack.rio.to_raster("snow_cover_stack.tif", compress="LZW")
```

### NetCDF

```python
import xarray as xr

# Load Zarr
ds = xr.open_zarr("output/study_area_NDSI.zarr")

# NetCDF has no float16 type and no boolean attributes
ds["NDSI_Snow_Cover"] = ds["NDSI_Snow_Cover"].astype("float32")
ds.attrs = {k: int(v) if isinstance(v, bool) else v for k, v in ds.attrs.items()}

# Save as NetCDF
ds.to_netcdf("snow_cover.nc")
```

xarray writes NetCDF-4 if the `netCDF4` or `h5netcdf` package is installed, otherwise NetCDF-3
with SciPy.

### CSV (Time Series at Point)

```python
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")

# Extract time series at a point
lat, lon = 31.25, -7.5  # Example coordinates
ts = ds["NDSI_Snow_Cover"].sel(lat=lat, lon=lon, method="nearest")

# Save to CSV: one row per day
ts.astype("float32").to_series().to_csv("snow_timeseries.csv")
```

---

## Metadata

### Dataset Attributes

The attributes follow CF-1.13 and ACDD-1.3 (`Conventions: "CF-1.13, ACDD-1.3"`):

| Group | Attributes |
|-------|------------|
| Identification | `Conventions`, `title`, `summary`, `keywords`, `keywords_vocabulary`, `id` (unique for each run), `product_version` (the SnowMapPy version), `processing_level` |
| Provenance | `source`, `platform`, `platform_vocabulary`, `instrument`, `instrument_vocabulary`, `history`, `date_created` |
| Attribution | `creator_name`, `creator_email`, `creator_url`, `creator_type`, `institution`, `acknowledgment`, `references` (the paper and the dataset DOIs), `license` (`CC-BY-4.0`, for the data) |
| Space and time | `geospatial_bounds` and `geospatial_bounds_crs`, `geospatial_lat_min`/`_max`, `geospatial_lon_min`/`_max` (always in degrees) with their units, the grid resolution (`geospatial_lat_resolution`/`geospatial_lon_resolution`, or for a projected CRS `geospatial_y_resolution`/`geospatial_x_resolution` with `geospatial_y_units`/`geospatial_x_units`), `time_coverage_start`, `time_coverage_end`, `time_coverage_duration`, `time_coverage_resolution` |
| Processing | `snowmappy_version`, `snowmappy_interpolation_method`, `snowmappy_spatial_correction_method`, `snowmappy_window_days_before`, `snowmappy_window_days_after`, `snowmappy_elevation_threshold_m`, `snowmappy_invalid_class_values`, `snowmappy_invalid_class_meanings`, `snowmappy_merge_rule`, `snowmappy_aqua_available`, `snowmappy_roi_name`, `snowmappy_roi_sha256`, `snowmappy_config` |

`snowmappy_config` is a JSON string with every run parameter. The processing attributes are typed (numbers, lists, booleans), so they can be read without parsing text. The Earth Engine project name is never written into the output.

Access processing metadata:

```python
import json
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")

# View all attributes
print(ds.attrs)

# Common attributes
print(ds.attrs["Conventions"])                     # CF-1.13, ACDD-1.3
print(ds.attrs["product_version"])                 # 1.0.0
print(ds.attrs["snowmappy_interpolation_method"])  # nearest
print(ds.attrs["time_coverage_start"], ds.attrs["time_coverage_end"])
config = json.loads(ds.attrs["snowmappy_config"])  # every run parameter, as a dict
```

!!! info "Changes from 0.0.1"

    The 0.0.1 attributes are replaced by the ones above. The quality-control description now lists the classes actually masked (200, 201, 211, 237, 239, 250, 254). The data variable has no `scale_factor` or `add_offset` (xarray keeps float16 on read) and no `standard_name` (NDSI snow cover is not a snow area fraction); its `valid_range` is in the type of the data, and the missing value is the Zarr fill value. Projected grids get correct coordinate names (`y`, `x`) and bounds in degrees.

### Processing Counters

Every store holds four int32 pixel counters, whatever the options:

| Store variable | CSV column and `counters` key | Meaning |
|----------------|-------------------------------|---------|
| `n_pixels_roi` (no dimension) | | Pixels inside the study area |
| `n_missing_initial` (`time`) | `original_nan_count` | Missing pixels inside the study area on the day, after quality control and the Terra/Aqua merge, before any filling |
| `n_filled_spatial` (`time`) | `spatial_filled_count` | Pixels set to 100 by the spatial correction |
| `n_filled_temporal` (`time`) | `temporal_filled_count` | Pixels filled by temporal interpolation: those missing just before it (values above 100 count as missing) minus those still missing after it |

```python
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")
counters = ds[["n_missing_initial", "n_filled_spatial", "n_filled_temporal"]].reset_coords(drop=True).to_dataframe()
counters["missing_share"] = counters["n_missing_initial"] / int(ds["n_pixels_roi"])
print(counters.head())
```

With `save_pixel_counters=True` (command line: `--save-counters`, or its alias `--export-counters-csv`), the same numbers are also written to `<file_name>_pixel_counters.csv` beside the store, with the columns of 0.0.1: `date`, `original_nan_count`, `spatial_filled_count`, `temporal_filled_count`. The `counters` dict returned by the functions has the same keys, one value per day; without `save_pixel_counters=True` its lists are empty.

```python
import pandas as pd
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    save_pixel_counters=True,
)

df = pd.DataFrame(counters)
print(df.columns.tolist())
# ['date', 'original_nan_count', 'spatial_filled_count', 'temporal_filled_count']
```

---

## Working with Large Outputs

### Subset by Time

```python
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")

# Select date range
winter = ds.sel(time=slice("2020-12-01", "2021-02-28"))
```

### Subset by Region

```python
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")

# Select bounding box
subset = ds.sel(
    lon=slice(-7.5, -6.0),
    lat=slice(32.5, 31.5),  # lat runs from north to south: give the slice north first
)
```

For a projected CRS, use `x` and `y` in the units of the CRS (`y` also runs from north to south).

### Compute Statistics

```python
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")
snow = ds["NDSI_Snow_Cover"].astype("float32")  # float16 sums overflow

# Temporal statistics
mean_snow = snow.mean(dim="time")
max_snow = snow.max(dim="time")
snow_days = (snow > 50).sum(dim="time")

# Spatial statistics
area_mean = snow.mean(dim=["lat", "lon"])
```

---

## Best Practices

!!! tip "Working with Large Data"

    1. Use **lazy loading** with `xr.open_zarr()` - don't load the entire dataset
    2. **Subset before computing** - select only the days and area you need
    3. **Convert to float32** before sums and means of float16 data
    4. Use the **counters** in the store to find cloudy days without reading the maps

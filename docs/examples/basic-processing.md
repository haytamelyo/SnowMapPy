# Basic Processing Example

Step-by-step guide to process one year of MODIS snow cover data.

---

## Overview

This example demonstrates the complete workflow for processing one year of snow cover data for a mountain
study area: prepare a shapefile, run the gap-filling, look at the result and its pixel counters, plot it,
and open the saved store again later.

---

## Prerequisites

- An Earth Engine project, and a one-time sign-in with `earthengine authenticate`
  (see [Google Earth Engine Setup](../gee-setup.md)).
- SnowMapPy, plus matplotlib for the plots: `pip install SnowMapPy matplotlib`.

```python
# Import required packages
from SnowMapPy import process_modis_ndsi_cloud
import xarray as xr
import matplotlib.pyplot as plt
```

---

## Step 1: Prepare Study Area

Create or obtain a shapefile defining your study area:

```python
# Option 1: Use existing shapefile
shapefile_path = "path/to/your/study_area.shp"

# Option 2: Create from coordinates using geopandas
import geopandas as gpd
from shapely.geometry import box

# Define bounding box (minx, miny, maxx, maxy)
# Example: a mountain study area
bounds = box(6.5, 45.5, 10.5, 47.5)
gdf = gpd.GeoDataFrame({'geometry': [bounds]}, crs="EPSG:4326")
gdf.to_file("study_area.shp")
shapefile_path = "study_area.shp"
```

The shapefile can be in any coordinate system, as long as its `.prj` file is there: SnowMapPy
reprojects it.

---

## Step 2: Process Snow Cover Data

Run the main processing function:

```python
from SnowMapPy import process_modis_ndsi_cloud

# Process 2020 snow cover
result, counters = process_modis_ndsi_cloud(
    project_name="your-gee-project",
    shapefile_path=shapefile_path,
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    interpolation_method="nearest",
    spatial_correction_method="elevation_mean",
    save_pixel_counters=True
)
```

Each day is downloaded once and gap-filled while the download goes on, so the progress bar advances
during the download. Memory does not grow with the number of days.

Expected console output (abridged):

```text
Processing Parameters
----------------------------------------
  Study area: study_area.shp
  Date range: 2020-01-01 to 2020-12-31
  Output: study_area_NDSI.zarr
  Target CRS: EPSG:4326
  Interpolation: nearest
  Spatial correction: elevation_mean

→ Loading Terra data from Earth Engine...
→ Loading Aqua data from Earth Engine...
→ Loading DEM data from Earth Engine...
→ Clipping data to study area...
✓ Data loaded successfully
→ Running time series analysis...
→ Applying spatio-temporal gap-filling algorithm...
Gap-filling: 100%|██████████| ...
✓ Pixel counters saved
✓ Gap-filled snow cover saved

============================================================
  Processing complete!
============================================================
```

The run writes in `./output`:

- `study_area_NDSI.zarr`: the gap-filled time series, a Zarr store (a folder of at most 19 files; the
  default name is the shapefile name followed by `_NDSI`, pass `file_name=` to choose another);
- `study_area_NDSI_pixel_counters.csv`: the pixel counters, written because of `save_pixel_counters=True`.

---

## Step 3: Explore Results

Examine the processed data:

```python
# View dataset structure
print(result)
print(f"\nDimensions: {dict(result.sizes)}")
print(f"Variables: {list(result.data_vars)}")
print(f"Time range: {result.time.values[0]} to {result.time.values[-1]}")
```

Output (sizes depend on your study area):

```text
<xarray.Dataset> Size: ...
Dimensions:          (time: ..., lat: ..., lon: ...)
Coordinates:
  * time             (time) datetime64[ns] ...
  * lat              (lat) float64 ...
  * lon              (lon) float64 ...
    spatial_ref      int64 ...
Data variables:
    NDSI_Snow_Cover  (lat, lon, time) float64 dask.array<chunksize=(64, 64, 32), meta=np.ndarray>
Attributes:
    Conventions:     CF-1.13, ACDD-1.3
    ...
```

What `result` holds:

- one variable, `NDSI_Snow_Cover`: NDSI snow cover from 0 to 100, NaN where a pixel is missing or
  outside the study area;
- the values of the saved file, read lazily (dask) from disk and presented as float64 with dimensions
  `(lat, lon, time)`; `lat` runs from north to south;
- the metadata of the store in `result.attrs`, for example `result.attrs["snowmappy_interpolation_method"]`.

The time axis starts 3 days after `start_date` and ends 3 days before `end_date`: Earth Engine treats
`end_date` as exclusive, and each output day is gap-filled from the 3 days before it and the 2 days
after it, so the first 3 and the last 2 downloaded days only serve as that window. To cover a whole
period, ask for a few more days on each side (see [Multi-Year Analysis](multi-year.md)).

---

## Step 4: Check Processing Statistics

Review gap-filling statistics. With `save_pixel_counters=True` the returned `counters` dictionary has one
value per output day:

```python
import pandas as pd

stats = pd.DataFrame(counters).set_index("date")
print(stats.head())
print(stats.sum())
```

| Column | Meaning |
|---|---|
| `original_nan_count` | Missing pixels in the study area before gap-filling |
| `spatial_filled_count` | Pixels filled by the spatial snow correction |
| `temporal_filled_count` | Pixels filled by temporal interpolation |

The same numbers are stored in the Zarr store on every run, whether or not you asked for the CSV:

```python
import xarray as xr

store = xr.open_zarr("./output/study_area_NDSI.zarr")
print("Pixels in the study area:", int(store["n_pixels_roi"]))

daily = store[["n_missing_initial", "n_filled_spatial", "n_filled_temporal"]].drop_vars("spatial_ref").to_dataframe()
print(daily.head())
```

`n_missing_initial`, `n_filled_spatial` and `n_filled_temporal` are the CSV columns `original_nan_count`,
`spatial_filled_count` and `temporal_filled_count`.

---

## Step 5: Visualize Results

### Single Day Map

```python
import matplotlib.pyplot as plt

# Select a winter day
winter_day = result['NDSI_Snow_Cover'].sel(time='2020-02-15')

# Create map
fig, ax = plt.subplots(figsize=(10, 8))
winter_day.plot(
    ax=ax,
    x='lon', y='lat',
    cmap='Blues',
    vmin=0, vmax=100,
    cbar_kwargs={'label': 'NDSI snow cover (0-100)'}
)
ax.set_title('Snow Cover - February 15, 2020')
ax.set_xlabel('Longitude')
ax.set_ylabel('Latitude')
plt.tight_layout()
plt.savefig('snow_map_winter.png', dpi=150)
plt.show()
```

### Time Series at Point

```python
# Extract time series at a location
lat, lon = 46.8, 8.2  # Example coordinates
ts = result['NDSI_Snow_Cover'].sel(lat=lat, lon=lon, method='nearest')

# Plot time series
fig, ax = plt.subplots(figsize=(12, 4))
ts.plot(ax=ax, linewidth=1)
ax.set_xlabel('Date')
ax.set_ylabel('NDSI snow cover (0-100)')
ax.set_title(f'Snow Cover Time Series at ({lat}°N, {lon}°E)')
ax.grid(True, alpha=0.3)
plt.tight_layout()
plt.savefig('snow_timeseries.png', dpi=150)
plt.show()
```

### Annual Statistics

```python
# Calculate annual statistics
snow = result['NDSI_Snow_Cover']
mean_snow = snow.mean(dim='time')
max_snow = snow.max(dim='time')
# Pixels outside the study area are NaN on every day: keep them blank
snow_days = (snow > 50).sum(dim='time').where(mean_snow.notnull())

# Create multi-panel figure
fig, axes = plt.subplots(1, 3, figsize=(15, 5))

mean_snow.plot(ax=axes[0], x='lon', y='lat', cmap='Blues', cbar_kwargs={'label': 'NDSI snow cover'})
axes[0].set_title('Mean NDSI snow cover')

max_snow.plot(ax=axes[1], x='lon', y='lat', cmap='Blues', cbar_kwargs={'label': 'NDSI snow cover'})
axes[1].set_title('Maximum NDSI snow cover')

snow_days.plot(ax=axes[2], x='lon', y='lat', cmap='YlGnBu', cbar_kwargs={'label': 'days'})
axes[2].set_title('Days with NDSI snow cover > 50')

plt.tight_layout()
plt.savefig('annual_statistics.png', dpi=150)
plt.show()
```

---

## Step 6: Save Results

The data is saved to Zarr automatically while the run goes on. Reload it later:

```python
import xarray as xr

# Reload from disk
ds = xr.open_zarr('./output/study_area_NDSI.zarr')

# Continue analysis...
print(ds)
```

The store differs from `result` in a few ways:

- `NDSI_Snow_Cover` is stored as float16 with dimensions `(time, lat, lon)`; select by dimension name
  and the order does not matter. With a projected `crs` the spatial dimensions are named `y` and `x`.
- It also holds the pixel counters (`n_pixels_roi`, `n_missing_initial`, `n_filled_spatial`,
  `n_filled_temporal`) and the grid mapping `spatial_ref`, from which rioxarray reads the coordinate
  system (see [Export Workflows](export.md)).
- Cast to float32 before sums and means over many days (`ds['NDSI_Snow_Cover'].astype('float32')`):
  float16 sums lose precision and overflow over long periods.

See [Output Formats](../user-guide/output.md) for the full description of the store.

---

## Complete Script

```python
"""
Complete example: Process one year of MODIS snow cover data
"""
from SnowMapPy import process_modis_ndsi_cloud
import matplotlib.pyplot as plt

# Configuration
PROJECT = "your-gee-project"
SHAPEFILE = "study_area.shp"
START_DATE = "2020-01-01"
END_DATE = "2020-12-31"
OUTPUT_DIR = "./output"

# Process data
print("Starting snow cover processing...")
result, counters = process_modis_ndsi_cloud(
    project_name=PROJECT,
    shapefile_path=SHAPEFILE,
    start_date=START_DATE,
    end_date=END_DATE,
    output_path=OUTPUT_DIR,
    interpolation_method="nearest",
    spatial_correction_method="elevation_mean",
    save_pixel_counters=True
)

# Print summary
print(f"\nProcessed {result.sizes['time']} days")
print(f"Grid size: {result.sizes['lat']} x {result.sizes['lon']}")
print(f"Pixels filled by temporal interpolation: {sum(counters['temporal_filled_count']):,}")

# Create visualization
fig, axes = plt.subplots(1, 2, figsize=(14, 5))
snow = result['NDSI_Snow_Cover']

# Winter day
snow.sel(time='2020-02-15').plot(
    ax=axes[0], x='lon', y='lat', cmap='Blues', vmin=0, vmax=100
)
axes[0].set_title('Winter (Feb 15)')

# Summer day
snow.sel(time='2020-07-15').plot(
    ax=axes[1], x='lon', y='lat', cmap='Blues', vmin=0, vmax=100
)
axes[1].set_title('Summer (Jul 15)')

plt.tight_layout()
plt.savefig('seasonal_comparison.png', dpi=150)
print("Created seasonal_comparison.png")
```

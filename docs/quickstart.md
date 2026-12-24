# Quick Start

Run a first gap-filling job, then open, export and plot the result.

---

## Prerequisites Check

Before you begin, make sure that:

1. **SnowMapPy is installed**: `pip install SnowMapPy` (see [Installation](installation.md))
2. **You are signed in to Earth Engine**: `earthengine authenticate` (once per machine)
3. **You have a Cloud project registered for Earth Engine**, and know its project ID (see [Google Earth Engine Setup](gee-setup.md))
4. **You have a shapefile of your study area**: a polygon `.shp` with its companion files, including the `.prj` that gives its coordinate system. Any coordinate system works; SnowMapPy reprojects the polygon as needed.

!!! tip "One polygon per study area"

    The data are clipped to the first feature of the shapefile. If your study area is made of several features, dissolve them into one before the run.

---

## Your First Analysis

Here's a minimal example that processes one month of snow cover data:

```python
from SnowMapPy import process_modis_ndsi_cloud

# Process snow cover data for January 2020
result, counters = process_modis_ndsi_cloud(
    project_name="your-gee-project",   # Cloud project registered for Earth Engine
    shapefile_path="study_area.shp",   # Your study area
    start_date="2020-01-01",           # Start date
    end_date="2020-01-31",             # End date
    output_path="./output"             # Output directory
)

print(f"{result.sizes['time']} days of gap-filled snow cover")
```

!!! info "What's happening?"
    
    1. SnowMapPy initializes Earth Engine with your project, using the credentials saved by `earthengine authenticate`
    2. It checks the dates: MODIS Terra runs from 2000-02-24 to 2026-12-01 and Aqua starts on 2002-07-04 (where one of them has no images, the other is used alone); dates outside the available range are adjusted
    3. Earth Engine prepares MODIS Terra and Aqua snow cover with their quality classes, and the SRTM elevation model, reprojected on the server to `crs` (default `EPSG:4326`) and limited to the extent of the study area; SnowMapPy then clips them to the study area polygon
    4. Each day is downloaded once and gap-filled while the download goes on: quality control, Terra/Aqua fusion, 6-day window, spatial correction and temporal interpolation, in the compiled core
    5. The result is written to `output/study_area_NDSI.zarr` and returned

---

## Understanding the Output

A run writes one Zarr store in `output_path`, named after the shapefile unless you set `file_name`. The other entries below appear only with the options noted:

```text
output/
├── study_area_NDSI.zarr/                 # gap-filled time series (default name: <shapefile name>_NDSI)
├── study_area_NDSI_pixel_counters.csv    # only with save_pixel_counters=True
├── MOD.zarr/  MOD_class.zarr/            # only with save_original_data=True: Terra values and classes
├── MYD.zarr/  MYD_class.zarr/            #   Aqua values and classes (when Aqua data exist for the dates)
└── DEM.zarr/                             #   elevation
```

`result` is an `xarray.Dataset`: the saved store, opened lazily (dask), with `NDSI_Snow_Cover` presented as float64 with dimensions `(lat, lon, time)`, as in 0.0.1. What you analyse in memory is exactly what is on disk.

```python
# Explore the data
print(result)
```

Output (sizes depend on your study area and dates):

```text
<xarray.Dataset>
Dimensions:          (time: ..., lat: ..., lon: ...)
Coordinates:
  * time             (time) datetime64[ns] ...
  * lat              (lat) float64 ...
  * lon              (lon) float64 ...
    spatial_ref      int64 ...
Data variables:
    NDSI_Snow_Cover  (lat, lon, time) float64 dask.array<...>
Attributes:
    Conventions:     CF-1.13, ACDD-1.3
    ...
```

Values are NDSI snow cover from 0 to 100. Every pixel below 1000 m is written as 0, snow-free, whatever the satellites saw: the published method was made for mountains, so a 0 there does not mean that no snow was seen. Pixels outside the study area, and pixels that could not be filled, are NaN. With a projected `crs`, `lat` and `lon` hold the projected y and x coordinates, as in 0.0.1.

`counters` is a dictionary with the keys `date`, `original_nan_count`, `spatial_filled_count` and `temporal_filled_count`. Its lists are filled when you pass `save_pixel_counters=True`, and are empty otherwise.

### The Store on Disk

The store itself can be opened with xarray in any later session:

```python
import xarray as xr

store = xr.open_zarr("output/study_area_NDSI.zarr")

print(store["NDSI_Snow_Cover"].dims)    # ('time', 'lat', 'lon')
print(store["NDSI_Snow_Cover"].dtype)   # float16
print(int(store["n_pixels_roi"]))       # pixels inside the study area
print(store["n_missing_initial"].values[:5])
```

On disk, `NDSI_Snow_Cover` is float16 (the default `output_dtype`) with dimensions `(time, lat, lon)`, or `(time, y, x)` for a projected `crs`. The store also holds the pixel counters: `n_pixels_roi` (one value) and `n_missing_initial`, `n_filled_spatial` and `n_filled_temporal` (one value per day), the same numbers as the CSV columns `original_nan_count`, `spatial_filled_count` and `temporal_filled_count` respectively. The counters are always in the store, even without `save_pixel_counters=True`. Its metadata follow CF-1.13 and ACDD-1.3. [Output Formats](user-guide/output.md) describes the store in full.

### Access the Data

```python
snow = result["NDSI_Snow_Cover"]

# Snow cover map of one day
day = snow.sel(time="2020-01-10")
print(f"Shape: {day.shape}")
print(f"Min: {float(day.min()):.2f}, Max: {float(day.max()):.2f}")

# Time series at one location (use coordinates inside your study area)
point_ts = snow.sel(lat=46.8, lon=8.2, method="nearest")
print(f"Time series length: {len(point_ts)}")
```

### Save to GeoTIFF

rioxarray is installed with SnowMapPy. The coordinate system comes from the `spatial_ref` coordinate of the result:

```python
import rioxarray  # adds the .rio accessor to xarray objects

# Export the first day to GeoTIFF
day = result["NDSI_Snow_Cover"].isel(time=0)
day.rio.set_spatial_dims(x_dim="lon", y_dim="lat").rio.to_raster("snow_cover_day1.tif")
```

---

## Visualize Results

The plotting examples need matplotlib, which is not a dependency of SnowMapPy: `pip install matplotlib`.

### Static Map

```python
import matplotlib.pyplot as plt

# Plot the first day
day = result["NDSI_Snow_Cover"].isel(time=0)

fig, ax = plt.subplots(figsize=(10, 8))
day.plot(
    ax=ax,
    cmap="Blues",
    vmin=0, vmax=100,
    cbar_kwargs={"label": "NDSI snow cover"}
)
ax.set_title(f"Snow cover - {str(day.time.values)[:10]}")
plt.savefig("snow_cover_map.png", dpi=150)
plt.show()
```

### Animated Time Series

```python
import matplotlib.pyplot as plt
from matplotlib.animation import FuncAnimation

snow = result["NDSI_Snow_Cover"]
fig, ax = plt.subplots(figsize=(10, 8))

def update(frame):
    ax.clear()
    snow.isel(time=frame).plot(
        ax=ax, cmap="Blues", vmin=0, vmax=100,
        add_colorbar=False
    )
    ax.set_title(f"Snow cover - {str(snow.time.values[frame])[:10]}")
    return ax

anim = FuncAnimation(fig, update, frames=snow.sizes["time"], interval=200)
anim.save("snow_animation.gif", writer="pillow", fps=5)
```

---

## Common Options

Customize the processing with these parameters:

```python
result, counters = process_modis_ndsi_cloud(
    project_name="your-gee-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",

    # Custom output name
    file_name="my_analysis",            # Creates my_analysis.zarr

    # Coordinate system of the output, reprojected on the Earth Engine server
    crs="EPSG:4326",                    # default; e.g. "EPSG:32629" for UTM zone 29N

    # Interpolation method
    interpolation_method="nearest",     # "nearest", "linear" or "cubic"

    # Spatial correction using DEM
    spatial_correction_method="elevation_mean",  # "neighbor_based" or "none"

    # Stored data type
    output_dtype="float16",             # default; "float32", "float64", or "uint8" (nearest only)

    # Extra outputs
    save_pixel_counters=True,           # also writes my_analysis_pixel_counters.csv
    save_original_data=False,           # True also saves the downloaded Terra, Aqua and DEM data
)
```

`output_dtype="uint8"` is an opt-in, smaller store: whole numbers 0 to 100 with 255 for missing pixels, which xarray reads back as NaN. It works with `interpolation_method="nearest"` only and is refused with `linear` and `cubic`. float16 stays the default.

---

## Next Steps

Now that you've run your first analysis:

| Topic | Description |
|-------|-------------|
| [GEE Setup](gee-setup.md) | Detailed Earth Engine configuration |
| [Interpolation](user-guide/interpolation.md) | Choose the right interpolation method |
| [Spatial Correction](user-guide/spatial-correction.md) | DEM-based snow correction |
| [Output Formats](user-guide/output.md) | The Zarr store, its variables and metadata |
| [API Reference](api/index.md) | Full parameter documentation |
| [Examples](examples/index.md) | Worked workflow examples |

---

## Command-Line Interface

Prefer the command line? The `snowmappy` command runs the same processing:

```bash
snowmappy \
    --project your-gee-project \
    --shapefile study_area.shp \
    --start 2020-01-01 \
    --end 2020-12-31 \
    --output ./output
```

Run `snowmappy` without arguments for an interactive wizard that asks for each setting. See [CLI Reference](cli.md) for all options.

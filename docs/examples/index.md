# Examples

Workflow examples for SnowMapPy 1.0.0. They need an Earth Engine project (see
[Google Earth Engine Setup](../gee-setup.md)) and a shapefile of your study area; replace the file
names, dates and coordinates in them with your own.

---

## Example Gallery

<div class="grid cards" markdown>

-   :material-map:{ .lg .middle } **Basic Processing**

    ---

    Process one year of snow cover data for a study area.
    
    [:octicons-arrow-right-24: View example](basic-processing.md)

-   :material-chart-timeline:{ .lg .middle } **Multi-Year Analysis**

    ---

    Process multiple decades and analyze trends.
    
    [:octicons-arrow-right-24: View example](multi-year.md)

-   :material-export:{ .lg .middle } **Export Workflows**

    ---

    Export to GeoTIFF, NetCDF, CSV and GeoPackage.
    
    [:octicons-arrow-right-24: View example](export.md)

-   :material-chart-line:{ .lg .middle } **Visualization**

    ---

    Create maps, animations, and time series plots.
    
    [:octicons-arrow-right-24: View example](visualization.md)

</div>

---

## Quick Examples

### Minimal Processing

The simplest possible processing workflow:

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output"
)
```

The result is saved as `./output/study_area_NDSI.zarr` (the shapefile name followed by `_NDSI`).
`result` is that saved store, opened lazily, with the variable `NDSI_Snow_Cover` and dimensions
`(lat, lon, time)`.

### Custom Configuration

Full control over processing parameters:

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2015-10-01",
    end_date="2020-09-30",
    output_path="./output",
    file_name="snow_cover_5years",
    crs="EPSG:4326",
    interpolation_method="linear",
    spatial_correction_method="elevation_mean",
    output_dtype="float32",
    save_pixel_counters=True
)
```

This writes `./output/snow_cover_5years.zarr` and, because of `save_pixel_counters=True`,
`./output/snow_cover_5years_pixel_counters.csv`.

!!! tip "Smaller files with `uint8`"
    With `interpolation_method="nearest"` (the default) you can pass `output_dtype="uint8"`: whole
    numbers 0 to 100, with 255 for missing pixels, which xarray reads back as NaN. It is refused with
    `linear` and `cubic`. `float16` stays the default.

### Batch Processing

Process multiple regions or time periods:

```python
from pathlib import Path

from SnowMapPy import process_modis_ndsi_cloud

# Define regions
regions = [
    "region_north.shp",
    "region_central.shp",
    "region_south.shp"
]

# Process each region
for region in regions:
    region_name = Path(region).stem
    print(f"Processing {region_name}...")

    result, counters = process_modis_ndsi_cloud(
        project_name="your-project",
        shapefile_path=region,
        start_date="2020-01-01",
        end_date="2020-12-31",
        output_path="./output",
        file_name=f"snow_{region_name}",
        save_pixel_counters=True,
        verbose=False
    )

    # One value per output day (the lists are empty unless save_pixel_counters=True)
    print(f"  {len(counters['date'])} days, "
          f"{sum(counters['temporal_filled_count']):,} pixels filled by temporal interpolation")
```

### Extract Time Series

Extract and analyze time series at specific locations:

```python
import matplotlib.pyplot as plt
import xarray as xr

# Load processed data
ds = xr.open_zarr("./output/study_area_NDSI.zarr")

# Define analysis points (latitude, longitude) inside the study area
points = {
    "Station A": (46.8, 8.2),
    "Station B": (47.0, 9.5),
    "Station C": (45.9, 7.8)
}

# Extract and plot time series
fig, ax = plt.subplots(figsize=(12, 6))

for name, (lat, lon) in points.items():
    ts = ds["NDSI_Snow_Cover"].sel(lat=lat, lon=lon, method="nearest")
    ts.plot(ax=ax, label=name, linewidth=1.5)

ax.set_xlabel("Date")
ax.set_ylabel("NDSI snow cover (0-100)")
ax.set_title("Snow Cover Time Series")
ax.legend()
ax.grid(True, alpha=0.3)
plt.tight_layout()
plt.savefig("timeseries.png", dpi=150)
```

!!! note "Select by dimension name"
    The store keeps `NDSI_Snow_Cover` as `(time, lat, lon)`; the dataset returned by the functions
    presents it as `(lat, lon, time)`. Selecting by name (`sel(time=...)`, `sel(lat=..., lon=...)`)
    works on both. With a projected `crs` the store names the spatial dimensions `y` and `x`, while
    the returned dataset keeps `lat` and `lon` (holding metres). See
    [Output Formats](../user-guide/output.md).

---

## Jupyter Notebooks

The repository does not ship notebooks; the examples on these pages can be run in notebook cells.
The plotting examples need matplotlib, which is not a SnowMapPy dependency:

```bash
# Install SnowMapPy (prebuilt wheels, no compiler needed on common platforms)
pip install SnowMapPy

# Plotting and notebooks
pip install matplotlib jupyter

# Sign in to Earth Engine once
earthengine authenticate

# Start Jupyter
jupyter notebook
```

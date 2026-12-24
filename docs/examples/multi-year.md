# Multi-Year Analysis

Process multiple decades of snow cover data and analyze long-term trends.

---

## Overview

This example demonstrates how to:

1. Process multiple years of data, in one run or one run per year
2. Combine yearly datasets
3. Analyze long-term trends

MODIS Terra data run from 2000-02-24 to 2026-12-01, and Aqua data start on 2002-07-04. Earlier start
dates are moved to 2000-02-24. Before 2002-07-04 the gap-filling uses Terra alone, and after 2026-12-01
Aqua alone. Keep that in mind when you look for a trend: one satellite sees less through the clouds than
two, so on those days more of the map is filled than observed.

---

## Strategy: One Run or One Run per Year

### One run for the whole period

Memory does not grow with the length of the time series: SnowMapPy holds one batch of input days at a time (at most 64)
and writes the output while it computes. The length of the period does not limit a single call:

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-gee-project",
    shapefile_path="study_area.shp",
    start_date="2000-12-25",
    end_date="2024-01-08",
    output_path="./output",
    file_name="snow_cover_2001_2023",
    interpolation_method="nearest"
)

print(f"Completed: {result.sizes['time']} days processed")
```

Each output day is gap-filled from the 3 days before it and the 2 days after it, so the output starts
3 days after `start_date` and ends 3 days before `end_date` (Earth Engine treats `end_date` as exclusive).
The dates above ask for a week more on each side, so that the output covers all of 2001-01-01 to
2023-12-31, plus a few days before and after.

### One run per year

Most of the time of a long run is the Earth Engine download. Splitting it by year keeps each part short:
every year is a complete store on its own, an interrupted download costs one year (and leaves no store for
it), and later years can be added without processing the earlier ones again. Ask each year for a week more on each side, as above;
the overlapping days are dropped when the years are combined.

```python
from pathlib import Path

from SnowMapPy import process_modis_ndsi_cloud

# Configuration
PROJECT = "your-gee-project"
SHAPEFILE = "study_area.shp"
OUTPUT_DIR = Path("./output")
YEARS = range(2001, 2024)  # 2001 to 2023

# Process each year
for year in YEARS:
    print(f"\n{'='*50}")
    print(f"Processing {year}")
    print('='*50)

    result, counters = process_modis_ndsi_cloud(
        project_name=PROJECT,
        shapefile_path=SHAPEFILE,
        start_date=f"{year - 1}-12-25",
        end_date=f"{year + 1}-01-08",
        output_path=str(OUTPUT_DIR),
        file_name=f"snow_cover_{year}",
        interpolation_method="nearest"
    )

    print(f"  Completed: {result.sizes['time']} days processed")
```

The value of a day depends only on the six days of its window, so a day computed in two neighbouring
runs has the same value in both.

---

## Combine Yearly Datasets

After processing, combine into a single dataset, keeping each year's own days:

```python
from pathlib import Path

import pandas as pd
import xarray as xr

output_dir = Path("./output")
YEARS = range(2001, 2024)
variables = ["NDSI_Snow_Cover", "n_missing_initial", "n_filled_spatial", "n_filled_temporal"]

# Load each year and drop the days that belong to its neighbours
datasets = []
for year in YEARS:
    ds = xr.open_zarr(output_dir / f"snow_cover_{year}.zarr")
    ds = ds[variables].sel(time=slice(f"{year}-01-01", f"{year}-12-31"))
    datasets.append(ds)
    print(f"  Loaded {year}: {ds.sizes['time']} days")

# Concatenate along time dimension; global attributes that differ between years are dropped
combined = xr.concat(datasets, dim="time", combine_attrs="drop_conflicts")

# Every day of the period should be there once
expected = pd.date_range(f"{YEARS[0]}-01-01", f"{YEARS[-1]}-12-31", freq="D")
missing = expected.difference(combined.indexes["time"])
print(f"\nCombined dataset: {combined.sizes['time']} days, {len(missing)} missing")

# Save combined dataset: regular 32-day chunks, and the encoding of the yearly stores dropped
combined = combined.chunk({"time": 32}).drop_encoding()
combined.to_zarr(output_dir / "snow_cover_2001_2023.zarr", mode="w")
```

The combined store keeps the data as float16, the daily pixel counters and the attributes of the
variables. Of the global metadata, it keeps the attributes that are the same in every yearly store (for
example `snowmappy_interpolation_method` and `license`); those that differ between years (such as `id`,
`history` and the time coverage) are dropped rather than copied from the first year.

---

## Trend Analysis

The examples below open `snow_cover_2001_2023.zarr`, made either by the single run or by the
combination above. They select 2001 to 2023 by date, which drops the few extra days at both ends of the
single run, and cast the data to float32: float16 sums over many days lose precision and overflow.

### Annual Snow Cover Statistics

```python
import matplotlib.pyplot as plt
import pandas as pd
import xarray as xr
from scipy import stats

# Load combined data
ds = xr.open_zarr("./output/snow_cover_2001_2023.zarr")
snow = ds['NDSI_Snow_Cover'].sel(time=slice('2001-01-01', '2023-12-31')).astype('float32')

# Mean over the study area for each day, then over each year
annual_mean = snow.mean(dim=['lat', 'lon']).groupby('time.year').mean().compute()

# Create DataFrame for analysis
df = pd.DataFrame({
    'year': annual_mean.year.values,
    'mean_ndsi': annual_mean.values
})

# Linear trend
slope, intercept, r_value, p_value, std_err = stats.linregress(
    df['year'], df['mean_ndsi']
)

print(f"Trend: {slope:.3f} NDSI/year")
print(f"R²: {r_value**2:.3f}")
print(f"p-value: {p_value:.4f}")

# Plot
fig, ax = plt.subplots(figsize=(12, 5))
ax.bar(df['year'], df['mean_ndsi'], color='steelblue', alpha=0.7)
ax.plot(df['year'], intercept + slope * df['year'], 'r--',
        label=f'Trend: {slope:.3f}/year (p={p_value:.3f})')
ax.set_xlabel('Year')
ax.set_ylabel('Mean NDSI snow cover (0-100)')
ax.set_title('Annual Mean Snow Cover (2001-2023)')
ax.legend()
ax.grid(True, alpha=0.3)
plt.tight_layout()
plt.savefig('annual_trend.png', dpi=150)
```

### Snow Season Analysis

```python
import pandas as pd
import xarray as xr

ds = xr.open_zarr("./output/snow_cover_2001_2023.zarr")
snow = ds['NDSI_Snow_Cover'].sel(time=slice('2001-01-01', '2023-12-31')).astype('float32')

# Regional mean time series, computed once (one value per day)
regional = snow.mean(dim=['lat', 'lon']).to_series()

# Calculate snow season metrics for each water year (October to September)
results = []

for year in range(2001, 2023):
    season = regional[f"{year}-10-01":f"{year + 1}-09-30"]

    # Days with a regional mean NDSI snow cover above 50
    snowy = season[season > 50]

    results.append({
        'water_year': f"{year}-{year + 1}",
        'snow_days': len(snowy),
        'max_ndsi': season.max(),
        'first_snow': snowy.index.min(),  # NaT if there is none
        'last_snow': snowy.index.max()
    })

df = pd.DataFrame(results)
print(df)
```

### Spatial Trend Maps

```python
import matplotlib.pyplot as plt
import numpy as np
import xarray as xr
from scipy import stats

ds = xr.open_zarr("./output/snow_cover_2001_2023.zarr")
snow = ds['NDSI_Snow_Cover'].sel(time=slice('2001-01-01', '2023-12-31')).astype('float32')

# Calculate pixel-wise trend
def calculate_trend(y):
    """Calculate linear trend slope (per year)."""
    mask = ~np.isnan(y)
    if mask.sum() < 3:
        return np.nan
    x = np.arange(len(y))
    slope, _, _, _, _ = stats.linregress(x[mask], y[mask])
    return slope

# Annual means per pixel: (year, lat, lon), small enough to hold in memory
annual_mean = snow.groupby('time.year').mean(dim='time').compute()

# Apply trend calculation
trend_map = xr.apply_ufunc(
    calculate_trend,
    annual_mean,
    input_core_dims=[['year']],
    vectorize=True
)

# Plot trend map
fig, ax = plt.subplots(figsize=(10, 8))
trend_map.plot(
    ax=ax,
    x='lon', y='lat',
    cmap='RdBu',
    center=0,
    vmin=-2, vmax=2,
    cbar_kwargs={'label': 'NDSI snow cover trend (per year)'}
)
ax.set_title('Snow Cover Trends (2001-2023)')
plt.tight_layout()
plt.savefig('trend_map.png', dpi=150)
```

---

## Memory Considerations

Processing memory does not depend on the number of days. Measured through the Python function on a
256 x 256 px grid: about 446 MB for 480 days and 431 MB for 1,920 days (SnowMapPy 0.0.1: 885 MB and
2,324 MB). Peak memory grows with the area of the grid, not with the length of the period, so a long
period does not need to be split for memory; split it only for the practical reasons given above. See
[Memory Optimization](../user-guide/memory.md).

For the analysis of a long store:

1. **Keep data lazy** - `xr.open_zarr` reads only the metadata and coordinates; the values are read
   when a result is needed, and dask then reads the store in blocks of 32 days and reduces them one by one.
2. **Cast to float32 before reducing** - float16 sums over many days lose precision and overflow.
3. **Reduce early, compute once** - take spatial means or annual means first, call `.compute()` on the
   small result, and reuse it.

```python
# Example: daily climatology, computed block by block
import xarray as xr

ds = xr.open_zarr("./output/snow_cover_2001_2023.zarr")
snow = ds['NDSI_Snow_Cover'].sel(time=slice('2001-01-01', '2023-12-31')).astype('float32')

# Mean NDSI snow cover of each calendar day over all years: (dayofyear, lat, lon)
climatology = snow.groupby('time.dayofyear').mean(dim='time')
climatology.to_netcdf("climatology_2001_2023.nc")
```

# Export Workflows

Export SnowMapPy results to various formats for use in GIS software and other applications.

---

## Overview

SnowMapPy saves its result as a Zarr store (`<file_name>.zarr` in `output_path`). The examples below open
that store with xarray and write other formats with rioxarray and xarray, both installed with SnowMapPy.

What matters for exporting:

- `NDSI_Snow_Cover` is stored with dimensions `(time, lat, lon)` (`(time, y, x)` for a projected `crs`),
  `lat` running from north to south.
- The store carries a CF grid mapping, `spatial_ref`, with the coordinate system and the pixel grid, so
  rioxarray knows the CRS without being told: after `import rioxarray`, `ds.rio.crs` returns it.
- The values are float16 by default, with NaN for missing pixels. NetCDF has no float16 type and
  float32 is the usual floating-point type of GeoTIFF files, so the examples convert to float32. Every
  float16 value is exactly representable in float32: the numbers do not change.
- A store saved with `output_dtype="uint8"` reads back as float32 with NaN for missing pixels (xarray
  applies its `_FillValue` of 255), so the same code works for it.

```python
import xarray as xr
import rioxarray  # adds the .rio accessor

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
print(ds.rio.crs)  # the crs of the run, EPSG:4326 by default
```

---

## Export to GeoTIFF

### Single Time Step

Export one day as a GeoTIFF:

```python
import numpy as np
import xarray as xr
import rioxarray  # adds the .rio accessor

# Load data
ds = xr.open_zarr('./output/study_area_NDSI.zarr')

# Select a specific date
date = '2020-02-15'
day = ds['NDSI_Snow_Cover'].sel(time=date).astype('float32')

# Missing pixels stay NaN, and NaN is declared as the "no data" value
day = day.rio.write_nodata(np.nan, encoded=False)

# Write GeoTIFF (CRS and pixel grid come from the store)
day.rio.to_raster(f'snow_cover_{date}.tif', compress='deflate')

print(f"Saved: snow_cover_{date}.tif")
```

### Multi-Band Stack

Export a period as one multi-band GeoTIFF, one band per day, each band named by its date:

```python
import numpy as np
import xarray as xr
import rioxarray  # adds the .rio accessor

ds = xr.open_zarr('./output/study_area_NDSI.zarr')

# (time, lat, lon): time becomes the band dimension
stack = ds['NDSI_Snow_Cover'].sel(time=slice('2020-01-01', '2020-03-31')).astype('float32')
stack = stack.rio.write_nodata(np.nan, encoded=False)

# Band descriptions: one date per band
stack = stack.assign_attrs(long_name=tuple(stack.time.dt.strftime('%Y-%m-%d').values))

stack.rio.to_raster('snow_cover_stack.tif', compress='deflate')
print(f"Saved: snow_cover_stack.tif ({stack.sizes['time']} bands)")
```

### Batch Export

Export each day as a separate GeoTIFF:

```python
from pathlib import Path

import numpy as np
import xarray as xr
import rioxarray  # adds the .rio accessor

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
output_dir = Path('./geotiffs')
output_dir.mkdir(exist_ok=True)

snow = ds['NDSI_Snow_Cover']

# The store keeps days in blocks of 32: reading one month at a time
# decompresses each block once or twice instead of once per day.
for _, month in snow.resample(time='MS'):
    month = month.astype('float32').load()
    for date in month.time.dt.strftime('%Y-%m-%d').values:
        day = month.sel(time=date).rio.write_nodata(np.nan, encoded=False)
        day.rio.to_raster(output_dir / f'snow_{date}.tif', compress='deflate')

print(f"Exported {snow.sizes['time']} GeoTIFFs to {output_dir}/")
```

---

## Export to NetCDF

### Full Dataset

The store already carries CF-1.13 and ACDD-1.3 metadata; the NetCDF file keeps it, along with the pixel
counters and the `spatial_ref` grid mapping.

```python
import xarray as xr

ds = xr.open_zarr('./output/study_area_NDSI.zarr')

# NetCDF has no float16 type and no boolean attributes
ds['NDSI_Snow_Cover'] = ds['NDSI_Snow_Cover'].astype('float32')
ds.attrs = {k: int(v) if isinstance(v, bool) else v for k, v in ds.attrs.items()}

# xarray writes NetCDF4 if the netCDF4 or h5netcdf library is installed,
# otherwise NetCDF3 with scipy (installed with SnowMapPy)
ds.to_netcdf('snow_cover.nc')
```

For a compressed NetCDF4 file, install the netCDF4 library (`pip install netCDF4`) and pass an encoding:

```python
# ds as prepared above (float32 data, no boolean attributes)
ds.to_netcdf(
    'snow_cover.nc',
    engine='netcdf4',
    encoding={'NDSI_Snow_Cover': {'zlib': True, 'complevel': 4}}
)
```

### Subset Before Export

```python
import xarray as xr

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
snow = ds['NDSI_Snow_Cover'].astype('float32')

# Temporal subset
winter = snow.sel(time=slice('2020-12-01', '2021-02-28'))
winter.to_netcdf('winter_2020_2021.nc')

# Spatial subset (lat runs from north to south: slice from the larger value)
subset = snow.sel(lon=slice(8.0, 9.0), lat=slice(47.0, 46.0))
subset.to_netcdf('subset_region.nc')

# Monthly mean (float32 avoids float16 overflow in the sums)
monthly = snow.resample(time='MS').mean()
monthly.to_netcdf('monthly_mean.nc')
```

---

## Export to CSV

### Point Time Series

```python
import pandas as pd
import xarray as xr

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
snow = ds['NDSI_Snow_Cover'].astype('float32')

# Define analysis points (latitude, longitude)
points = {
    'station_A': (46.8, 8.2),
    'station_B': (47.0, 9.5),
    'station_C': (45.9, 7.8)
}

# One column per station, one row per day
df = pd.DataFrame({
    name: snow.sel(lat=lat, lon=lon, method='nearest').to_series()
    for name, (lat, lon) in points.items()
}).rename_axis('date')

df.to_csv('point_timeseries.csv')
print(f"Saved: point_timeseries.csv ({len(df)} days)")
```

### Regional Statistics

Daily statistics over the study area, with the pixel counters stored next to the data:

```python
import pandas as pd
import xarray as xr

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
snow = ds['NDSI_Snow_Cover'].astype('float32')
space = ['lat', 'lon']

df = pd.DataFrame({
    'mean': snow.mean(space).to_series(),
    'std': snow.std(space).to_series(),
    'min': snow.min(space).to_series(),
    'max': snow.max(space).to_series(),
    # share of the pixels with data whose NDSI snow cover is above 50
    'share_above_50': ((snow > 50).sum(space) / snow.count(space)).to_series(),
})

# Pixel counters of each day (also written as <name>_pixel_counters.csv with save_pixel_counters=True)
counters = ds[['n_missing_initial', 'n_filled_spatial', 'n_filled_temporal']].drop_vars('spatial_ref').to_dataframe()

df.join(counters).rename_axis('date').to_csv('daily_statistics.csv')
```

---

## Export for QGIS

QGIS opens the GeoTIFFs above directly; the multi-band stack shows one band per day, named by its date.

### Virtual Raster (VRT)

Create a VRT from the daily GeoTIFFs of the batch export. `gdalbuildvrt` is one of the GDAL command-line
tools, which come with QGIS or with the `gdal` package of conda-forge (not with rasterio):

```python
from pathlib import Path
import subprocess

# First, export individual GeoTIFFs
# (use batch export code above)

# Then create VRT
geotiffs = sorted(Path('./geotiffs').glob('snow_*.tif'))
file_list = Path('./geotiffs/files.txt')
file_list.write_text("".join(f"{tif}\n" for tif in geotiffs))

# Create VRT using GDAL
subprocess.run([
    'gdalbuildvrt',
    '-separate',
    '-input_file_list', str(file_list),
    './snow_timeseries.vrt'
], check=True)

print("Created: snow_timeseries.vrt")
```

### GeoPackage

```python
import numpy as np
import xarray as xr
import rioxarray  # adds the .rio accessor

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
day = ds['NDSI_Snow_Cover'].sel(time='2020-02-15').astype('float32')
day = day.rio.write_nodata(np.nan, encoded=False)

day.rio.to_raster('snow_cover.gpkg', driver='GPKG')
```

---

## Format Comparison

| Format | Use Case | Pros | Cons |
|--------|----------|------|------|
| **Zarr** | SnowMapPy output, large data | Chunked, lazy loading, few files per store, counters and metadata included | Limited GIS support |
| **GeoTIFF** | GIS software | Universal support | One file per day, or one band per day |
| **NetCDF** | Scientific analysis | CF metadata kept, single file | float16 must become float32 |
| **CSV** | Spreadsheets, simple analysis | Human readable | No spatial info |
| **GeoPackage** | QGIS native | Single file | Less common |

# Visualization

Create maps, animations, and time series plots from SnowMapPy output.

---

## Overview

This guide covers various visualization techniques for snow cover data. The examples open the saved
store, `./output/study_area_NDSI.zarr`, and select by dimension name (`time`, `lat`, `lon`), so they work
the same on the dataset returned by `process_modis_ndsi_cloud`. With a projected `crs` the store names
the spatial dimensions `y` and `x`: replace `lat` and `lon` accordingly.

The values are NDSI snow cover from 0 to 100 (NDSI x 100, not a snow cover fraction), with NaN for
missing pixels and pixels outside the study area. The store keeps them as float16 by default; the
examples cast to float32 before computing means and other statistics.

matplotlib is needed for every example (`pip install matplotlib`); a few use other optional packages,
named in their section.

---

## Static Maps

### Basic Snow Cover Map

With cartopy (`pip install cartopy`), for output in the default `crs`, EPSG:4326:

```python
import xarray as xr
import matplotlib.pyplot as plt
import cartopy.crs as ccrs
import cartopy.feature as cfeature

ds = xr.open_zarr('./output/study_area_NDSI.zarr')

# Select a winter day
data = ds['NDSI_Snow_Cover'].sel(time='2020-02-15')

fig, ax = plt.subplots(
    figsize=(10, 8),
    subplot_kw={'projection': ccrs.PlateCarree()}
)

# Plot data
im = data.plot(
    ax=ax,
    x='lon', y='lat',
    transform=ccrs.PlateCarree(),
    cmap='Blues',
    vmin=0, vmax=100,
    add_colorbar=False
)

# Add features
ax.add_feature(cfeature.BORDERS, linestyle='-', alpha=0.5)
ax.add_feature(cfeature.COASTLINE)
ax.gridlines(draw_labels=True, alpha=0.3)

# Colorbar
cbar = plt.colorbar(im, ax=ax, shrink=0.7, pad=0.05)
cbar.set_label('NDSI snow cover (0-100)')

ax.set_title('Snow Cover - February 15, 2020', fontsize=14)
plt.tight_layout()
plt.savefig('snow_map.png', dpi=200, bbox_inches='tight')
plt.show()
```

### Multi-Panel Comparison

```python
import xarray as xr
import matplotlib.pyplot as plt

ds = xr.open_zarr('./output/study_area_NDSI.zarr')

# Select seasonal dates
dates = ['2020-01-15', '2020-04-15', '2020-07-15', '2020-10-15']
titles = ['Winter', 'Spring', 'Summer', 'Fall']

fig, axes = plt.subplots(2, 2, figsize=(12, 10))

for ax, date, title in zip(axes.flat, dates, titles):
    data = ds['NDSI_Snow_Cover'].sel(time=date)
    im = data.plot(
        ax=ax,
        x='lon', y='lat',
        cmap='Blues',
        vmin=0, vmax=100,
        add_colorbar=False
    )
    ax.set_title(f'{title} ({date})')

# Shared colorbar
fig.subplots_adjust(right=0.85)
cbar_ax = fig.add_axes([0.88, 0.15, 0.02, 0.7])
fig.colorbar(im, cax=cbar_ax, label='NDSI snow cover (0-100)')

plt.savefig('seasonal_comparison.png', dpi=150)
plt.show()
```

---

## Time Series Plots

### Regional Mean

```python
import xarray as xr
import matplotlib.pyplot as plt

ds = xr.open_zarr('./output/study_area_NDSI.zarr')

# Calculate regional mean (one value per day)
regional_mean = ds['NDSI_Snow_Cover'].astype('float32').mean(dim=['lat', 'lon']).compute()

# Plot
fig, ax = plt.subplots(figsize=(14, 5))
regional_mean.plot(ax=ax, linewidth=0.8, color='steelblue', label='Daily mean')

ax.set_xlabel('Date')
ax.set_ylabel('Mean NDSI snow cover (0-100)')
ax.set_title('Regional Snow Cover Time Series')
ax.grid(True, alpha=0.3)

# Add monthly smoothing
monthly = regional_mean.resample(time='MS').mean()
monthly.plot(ax=ax, linewidth=2, color='red', label='Monthly mean')
ax.legend()

plt.tight_layout()
plt.savefig('timeseries.png', dpi=150)
plt.show()
```

### Multiple Elevations

The elevation model is saved next to the result when the run is made with `save_original_data=True`
(`--save-original` on the command line): `./output/DEM.zarr` (name set by `dem_file_name`), variable
`elevation`, in metres, with the same rows and columns as the snow cover. The gap-filling pairs the two
pixel by pixel; the example does the same by giving the DEM the coordinates of the result.

```python
import xarray as xr
import matplotlib.pyplot as plt

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
snow = ds['NDSI_Snow_Cover'].astype('float32')
dem = xr.open_zarr('./output/DEM.zarr')['elevation'].transpose('lat', 'lon')
dem = dem.assign_coords(lat=snow['lat'], lon=snow['lon'])  # same grid, pixel by pixel

# Define elevation zones
zones = [
    (2000, 2500, 'Low (2000-2500m)'),
    (2500, 3000, 'Mid (2500-3000m)'),
    (3000, 4000, 'High (3000-4000m)')
]

fig, ax = plt.subplots(figsize=(14, 5))

for low, high, label in zones:
    mask = (dem >= low) & (dem < high)
    zone_data = snow.where(mask).mean(dim=['lat', 'lon'])
    zone_data.plot(ax=ax, label=label, linewidth=1.5)

ax.set_xlabel('Date')
ax.set_ylabel('Mean NDSI snow cover (0-100)')
ax.set_title('Snow Cover by Elevation Zone')
ax.legend()
ax.grid(True, alpha=0.3)

plt.tight_layout()
plt.savefig('elevation_timeseries.png', dpi=150)
plt.show()
```

---

## Animations

### Basic Animation

The period is loaded into memory first, so each frame is not read from disk again (float16: 2 bytes per
pixel and day).

```python
import xarray as xr
import matplotlib.pyplot as plt
from matplotlib.animation import FuncAnimation

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
snow = ds['NDSI_Snow_Cover'].sel(time=slice('2020-01-01', '2020-03-31')).load()

fig, ax = plt.subplots(figsize=(10, 8))

# Initialize (xarray places the image from the lat/lon coordinates)
im = snow.isel(time=0).plot.imshow(
    ax=ax,
    x='lon', y='lat',
    cmap='Blues',
    vmin=0, vmax=100,
    cbar_kwargs={'label': 'NDSI snow cover (0-100)'}
)
dates = snow.time.dt.strftime('%Y-%m-%d').values

def update(frame):
    im.set_data(snow.isel(time=frame).values)
    ax.set_title(f'Snow Cover - {dates[frame]}')
    return [im]

# Create animation
anim = FuncAnimation(
    fig, update,
    frames=snow.sizes['time'],
    interval=100
)

# Save as GIF (the Pillow writer comes with matplotlib)
anim.save('snow_animation.gif', writer='pillow', fps=10)
print("Saved: snow_animation.gif")
```

### HTML Animation (Interactive)

```python
import xarray as xr
import matplotlib.pyplot as plt
from matplotlib.animation import FuncAnimation
from IPython.display import HTML

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
snow = ds['NDSI_Snow_Cover'].sel(time=slice('2020-01-01', '2020-03-31')).load()
dates = snow.time.dt.strftime('%Y-%m-%d').values

fig, ax = plt.subplots(figsize=(10, 8))
im = snow.isel(time=0).plot.imshow(
    ax=ax, x='lon', y='lat',
    cmap='Blues', vmin=0, vmax=100,
    cbar_kwargs={'label': 'NDSI snow cover (0-100)'}
)

def update(frame):
    im.set_data(snow.isel(time=frame).values)
    ax.set_title(f'Snow Cover - {dates[frame]}')
    return [im]

anim = FuncAnimation(fig, update, frames=snow.sizes['time'], interval=100)

# Display in Jupyter
HTML(anim.to_jshtml())
```

---

## Statistical Visualizations

### Snow Cover Duration

```python
import xarray as xr
import matplotlib.pyplot as plt

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
snow = ds['NDSI_Snow_Cover']

# Count days with NDSI snow cover above 50; pixels outside the study area stay blank
snow_days = (snow > 50).sum(dim='time').where(snow.notnull().any(dim='time'))

fig, ax = plt.subplots(figsize=(10, 8))
snow_days.plot(
    ax=ax,
    x='lon', y='lat',
    cmap='YlGnBu',
    cbar_kwargs={'label': 'Days with NDSI snow cover > 50'}
)
first, last = snow.time.dt.strftime('%Y-%m-%d').values[[0, -1]]
ax.set_title(f'Snow Cover Duration ({first} to {last})')
plt.savefig('snow_duration.png', dpi=150)
plt.show()
```

### Snow Cover Variability

```python
import xarray as xr
import matplotlib.pyplot as plt

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
snow = ds['NDSI_Snow_Cover'].astype('float32')

# Calculate coefficient of variation
mean = snow.mean(dim='time')
std = snow.std(dim='time')
cv = (std / mean * 100).where(mean > 0)

fig, axes = plt.subplots(1, 2, figsize=(14, 6))

# Mean
mean.plot(ax=axes[0], x='lon', y='lat', cmap='Blues', cbar_kwargs={'label': 'NDSI snow cover (0-100)'})
axes[0].set_title('Mean Snow Cover')

# CV
cv.plot(ax=axes[1], x='lon', y='lat', cmap='Oranges', vmax=100, cbar_kwargs={'label': 'CV (%)'})
axes[1].set_title('Coefficient of Variation')

plt.tight_layout()
plt.savefig('snow_variability.png', dpi=150)
plt.show()
```

---

## Interactive Visualization

### With hvPlot

With hvplot (`pip install hvplot`). With `dynamic=False` every frame of the slider is written into the
HTML file, so the page works without Python running behind it; keep the period short:

```python
import xarray as xr
import hvplot.xarray

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
snow = ds['NDSI_Snow_Cover'].sel(time=slice('2020-02-01', '2020-02-29')).astype('float32')

# Interactive time slider, all frames included
plot = snow.hvplot(
    x='lon', y='lat',
    groupby='time',
    dynamic=False,
    cmap='Blues',
    clim=(0, 100),
    frame_width=600,
    frame_height=500
)

# Save to HTML
hvplot.save(plot, 'interactive_snow.html')
```

### With Folium (Web Map)

With folium (`pip install folium`). The map is coloured with a matplotlib colormap; missing pixels are
transparent:

```python
import numpy as np
import xarray as xr
import folium
import matplotlib.pyplot as plt

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
data = ds['NDSI_Snow_Cover'].sel(time='2020-02-15').astype('float32')

# RGBA image: Blues colormap, transparent where there is no value
values = data.values
rgba = plt.get_cmap('Blues')(np.nan_to_num(values) / 100)
rgba[..., 3] = np.where(np.isnan(values), 0, 1)

# Create folium map
center = [float(data.lat.mean()), float(data.lon.mean())]
m = folium.Map(location=center, zoom_start=7)

# Add raster overlay (rows run from north to south, as folium expects)
folium.raster_layers.ImageOverlay(
    image=(rgba * 255).astype('uint8'),
    bounds=[
        [float(data.lat.min()), float(data.lon.min())],
        [float(data.lat.max()), float(data.lon.max())]
    ],
    mercator_project=True,
    opacity=0.7
).add_to(m)

m.save('snow_webmap.html')
print("Saved: snow_webmap.html")
```

---

## Publication-Quality Figures

```python
import xarray as xr
import matplotlib.pyplot as plt
import matplotlib.ticker as mticker

# Set publication style
plt.rcParams.update({
    'font.family': 'sans-serif',
    'font.size': 10,
    'axes.linewidth': 0.8,
    'xtick.major.width': 0.8,
    'ytick.major.width': 0.8,
})

ds = xr.open_zarr('./output/study_area_NDSI.zarr')
data = ds['NDSI_Snow_Cover'].sel(time='2020-02-15')

fig, ax = plt.subplots(figsize=(3.5, 3))  # Single column width

im = data.plot.imshow(
    ax=ax,
    x='lon', y='lat',
    cmap='Blues',
    vmin=0, vmax=100,
    add_colorbar=False
)

ax.set_title('')
ax.set_xlabel('Longitude (°)')
ax.set_ylabel('Latitude (°)')
ax.xaxis.set_major_locator(mticker.MaxNLocator(5))
ax.yaxis.set_major_locator(mticker.MaxNLocator(5))

cbar = plt.colorbar(im, ax=ax, pad=0.02, shrink=0.9)
cbar.set_label('NDSI snow cover (0-100)', fontsize=9)

plt.tight_layout()
plt.savefig('figure_publication.pdf', dpi=300, bbox_inches='tight')
plt.savefig('figure_publication.png', dpi=300, bbox_inches='tight')
```

# Spatial Correction

DEM-based elevation correction fills cloud gaps in mountainous regions from the snow seen the same day.

---

## Overview

In mountainous areas, snow distribution is strongly controlled by elevation: where snow is seen at some elevation, higher pixels are likely snow-covered too. The spatial correction uses this to fill missing pixels of the current day before temporal interpolation, with the SRTM Digital Elevation Model (DEM).

!!! info "When to Use"

    Spatial correction is most valuable for:

    - High-relief regions (mountains, plateaus)
    - Areas with strong elevation gradients
    - Days when part of the snow-covered area is visible and part is under cloud

---

## How It Works

For each output day, the spatial correction:

1. works on the **current day only**, after quality control and the Terra/Aqua merge (the other five days of the window are not corrected);
2. only fills **missing** pixels, and only with the value **100**; it never changes a pixel that has a value;
3. runs **before** values above 100 are set to missing and before temporal interpolation (see [Algorithm](algorithm.md#gap-filling-process)).

The pixels it fills are counted per day (`n_filled_spatial` in the output, `spatial_filled_count` in the CSV).

Independently of the method chosen, every pixel below 1000 m is set to 0 at the end of each day (see [Algorithm](algorithm.md#step-6-final-rules)). The spatial correction does not do this; it happens with `"none"` too.

### Elevation Mean Method

The `elevation_mean` method (the default) estimates the elevation of the snow line of the day from the pixels that show full snow cover:

```text
high = pixels above 1000 m
if high is empty, or 60 % or more of high is missing:
    do nothing                      # too cloudy to trust the day
snow = pixels whose value is exactly 100
if snow has 10 pixels or fewer:
    do nothing
mean_snow_elevation = mean elevation of snow
for each missing pixel:
    if its elevation > mean_snow_elevation:
        set it to 100
```

---

## Available Methods

| Python `spatial_correction_method` | Command line `--spatial-correction` | Method |
|------------------------------------|-------------------------------------|--------|
| `"elevation_mean"` or `"old"` (default) | `elevation_mean` (default) | Mean elevation of snow pixels over the whole area |
| `"neighbor_based"` or `"new"` | `neighbor_based` | Mean elevation of snow pixels in a 5 x 5 px neighbourhood |
| `"none"` | `none` | No spatial correction |

### `"none"` - No Spatial Correction

Uses only temporal interpolation; `n_filled_spatial` is 0 every day.

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    spatial_correction_method="none",
)
```

!!! tip "When to Use"

    - Flat or low-relief study areas
    - Areas without significant elevation gradients
    - When every filled value should come from the same pixel on other days

### `"elevation_mean"` - Elevation Mean Correction

Fills missing pixels above the mean elevation of the day's fully snow-covered pixels, as described [above](#elevation-mean-method). This is the default.

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    spatial_correction_method="elevation_mean",  # the default method ("old" is the same)
)
```

!!! tip "When to Use"

    - Mountainous regions
    - Studies focused on snow line dynamics
    - Reproducing the default results of SnowMapPy 0.0.1

### `"neighbor_based"` - Neighbor-Based Correction

Looks at the snow around each missing pixel instead of over the whole area:

```text
for each missing pixel at 1000 m or higher (with a DEM value):
    neighbours = the other pixels of the 5 x 5 px square centred on it
                 (fewer at the edge of the grid)
    snowy = neighbours whose value is exactly 100 and that have a DEM value
    if snowy is not empty and the pixel is higher than the mean elevation of snowy:
        set the pixel to 100
```

The neighbours are read from the day as it was before the correction, so a pixel filled in this step does not help fill the next one.

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    spatial_correction_method="neighbor_based",
)
```

!!! tip "When to Use"

    - Large areas where the snow line differs from one valley or slope to another
    - When a fill should only follow snow seen nearby

---

## DEM Data Source

SnowMapPy uses the **SRTM Digital Elevation Model** from Google Earth Engine:

| Property | Value |
|----------|-------|
| Dataset | `USGS/SRTMGL1_003` |
| Band | `elevation` (metres) |
| Grid | Delivered by Earth Engine on the grid and CRS of the MODIS data of the run |
| Extent | Clipped to the study area |
| Coverage | The land between 56° S and 60° N; a pixel beyond has no elevation, and no value in the output |

The DEM has three roles:

- **Study area**: a pixel where the clipped DEM has no value is outside the study area and is missing (NaN) in the output.
- **Spatial correction**: the elevations used by `elevation_mean` and `neighbor_based`.
- **Low-elevation rule**: pixels below 1000 m are set to 0.

!!! note "Server-Side Processing"

    Reprojection and resampling of the DEM happen on Earth Engine servers, minimizing data transfer and local memory usage.

---

## Technical Details

### Algorithm Steps

1. **DEM loading**: the DEM is downloaded once per run, on the MODIS grid, and clipped to the study area.
2. **Missing pixel count**: for each day, the missing pixels inside the study area are counted (`n_missing_initial`).
3. **Correction**: the selected method fills missing pixels of the current day with 100, as described above. Its parameters are fixed:

    | Parameter | `elevation_mean` | `neighbor_based` |
    |-----------|------------------|------------------|
    | Elevation threshold | Pixels above 1000 m define the share of missing pixels | Only pixels at 1000 m or higher are filled |
    | Snow value | Exactly 100 | Exactly 100 |
    | Cloud limit | Skips the day when 60 % or more of the pixels above 1000 m are missing | None |
    | Minimum snow pixels | More than 10 over the whole area | At least 1 in the neighbourhood |
    | Neighbourhood | Whole area | 5 x 5 px |

4. **Values above 100**: after the correction, values above 100 are set to missing in the six days of the window. During the correction, such values count as present in the share of missing pixels.
5. **Counting**: the filled pixels are counted (`n_filled_spatial`).

The threshold is recorded in the output as `snowmappy_elevation_threshold_m` (1000.0) and the method as `snowmappy_spatial_correction_method`.

### Implementation

The correction runs in the compiled core of SnowMapPy 1.0.0 and gives the same values as 0.0.1 bit for bit. The sums behind the mean elevations are computed in float64, pixel by pixel in row order, as in 0.0.1.

The 0.0.1 functions remain available in Python and work on one 2-D day: `apply_elevation_snow_correction` (the `elevation_mean` rule) and `apply_spatial_snow_correction` (the `neighbor_based` rule):

```python
import numpy as np
from SnowMapPy import apply_spatial_snow_correction

ndsi = np.array([[100.0, 100.0, np.nan],
                 [100.0, np.nan, np.nan],
                 [40.0, 20.0, 10.0]])
dem = np.array([[1500.0, 1600.0, 2000.0],
                [1400.0, 1900.0, 2100.0],
                [1000.0, 1100.0, 1200.0]])

corrected, filled = apply_spatial_snow_correction(ndsi, dem, window_size=5, min_elevation=1000.0)
# filled == 3: the three missing pixels are higher than the mean
# elevation (1500 m) of the snowy pixels around them, so they become 100
```

`window_size=5` and `min_elevation=1000.0` are the values the gap-filling uses with `neighbor_based`; the function's own default window is 3.

---

## Performance Impact

| Correction Method | What it adds |
|-------------------|--------------|
| `none` | Nothing |
| `elevation_mean` | A few passes over the current day's pixels |
| `neighbor_based` | A look at up to 24 neighbours for each missing pixel at 1000 m or higher |

!!! info "No Download Saved"

    The DEM is downloaded with every method, `"none"` included, because it also defines the study area and the 1000 m rule. Choosing `"none"` does not shorten the download.

---

## Validation

Spatial correction is part of the method described and validated in the SnowMapPy publications; see the [Scientific Foundation](../index.md#scientific-foundation) section.

!!! info "Regional Applicability"

    The SnowMapPy paper applies the method in the Atlas Mountains of Morocco. The elevation-based rules rely on a general physical principle and can be used in other mountainous regions, but the 1000 m threshold is fixed: below it, every pixel is set to 0.

---

## Recommendation

```mermaid
graph TD
    A[Study Area Characteristics] --> B{Significant elevation variation above 1000 m?}
    B -->|No| D["Use: none"]
    B -->|Yes| C{Snow line similar across the area?}
    C -->|Yes| E["Use: elevation_mean"]
    C -->|No| F["Use: neighbor_based"]
```

**Default**: `"elevation_mean"` (the default of the functions and of the command line), `"none"` for flat areas.

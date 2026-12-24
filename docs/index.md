---
title: SnowMapPy - Precision Snow Cover Mapping
description: Gap-filled daily MODIS NDSI snow cover from Google Earth Engine, computed by a compiled core
---

<style>
  .md-typeset h1 {
    display: none;
  }
</style>

<div align="center" markdown>

# **SnowMapPy**

### Precision Snow Cover Mapping from MODIS Data

[![PyPI version](https://badge.fury.io/py/SnowMapPy.svg)](https://pypi.org/project/SnowMapPy/)
[![Python 3.11+](https://img.shields.io/badge/python-3.11+-blue.svg)](https://www.python.org/downloads/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Downloads](https://static.pepy.tech/badge/snowmappy)](https://pepy.tech/project/snowmappy)

*A Python package that turns daily MODIS NDSI snow cover from Google Earth Engine into a gap-filled daily time series, with the method published in SoftwareX and a compiled core.*

[Get Started :material-arrow-right:](installation.md){ .md-button .md-button--primary }
[View on GitHub :material-github:](https://github.com/haytamelyo/SnowMapPy){ .md-button }

</div>

---

## What is SnowMapPy?

**SnowMapPy** is a Python package for researchers and practitioners who work with snow cover data. It implements a **6-day moving window gap-filling algorithm** that combines MODIS Terra and Aqua observations into a daily snow cover time series in which cloudy and missing pixels are filled.

!!! success "Key Capabilities"

    - **Gap-filled time series**: cloudy and missing pixels are filled from neighbouring days and from elevation
    - **Sensor fusion**: Terra (morning pass) is used first, Aqua (afternoon pass) fills pixels where Terra has no valid observation
    - **Elevation-aware**: DEM-based snow correction for mountain regions, with a 1000 m elevation threshold
    - **Flat memory**: memory does not grow with the length of the time series
    - **Same numbers as published**: output values are identical, bit for bit, to SnowMapPy 0.0.1, the version described in the SoftwareX paper

!!! info "New in 1.0.0"

    - The gap-filling runs in a compiled core written in Rust, shipped inside the wheel. Numba is no longer used on the main path.
    - Each day is downloaded once and processed while the download goes on.
    - The Zarr output is smaller (45 to 76 % on three real outputs) and has 18 files where 0.0.1 wrote 126 to 369; `NDSI_Snow_Cover` is stored with dimensions `(time, lat, lon)`.
    - The metadata follow CF-1.13 and ACDD-1.3, and the pixel counters are stored inside the Zarr store.
    - New options: `output_dtype="uint8"` (opt-in, with `nearest` only) and `snowmappy mcp`, an MCP server for AI assistants.

    The Python functions keep their parameters and return types, and the `snowmappy` command keeps every flag of 0.0.1. Details in the [Changelog](changelog.md).

---

## The Science Behind It

Snow cover mapping from optical satellite imagery faces a fundamental challenge: **clouds**. Depending on the region and the season, a large share of daily MODIS observations is hidden, which makes continuous monitoring impossible without gap-filling.

SnowMapPy addresses this with a multi-step approach:

```mermaid
graph LR
    A[MODIS Terra] --> C[Quality Control]
    B[MODIS Aqua] --> C
    C --> D[Sensor Fusion]
    D --> E[6-Day Window]
    E --> F[Spatial Correction]
    F --> G[Temporal Interpolation]
    G --> H[Gap-Filled Output]
    I[SRTM DEM] --> F
```

The **6-day moving window** (3 days before + current + 2 days after) captures temporal snow dynamics while providing enough observations to fill most gaps. The exact order of the steps is described on the [Algorithm](user-guide/algorithm.md) page.

---

## Quick Example

```python
from SnowMapPy import process_modis_ndsi_cloud

# Process one year of snow cover data
result, counters = process_modis_ndsi_cloud(
    project_name="your-gee-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    interpolation_method="nearest",
    spatial_correction_method="elevation_mean"
)

print(f"{result.sizes['time']} days of gap-filled snow cover")
```

The same run from the command line:

```bash
snowmappy -p your-gee-project -s study_area.shp --start 2020-01-01 --end 2020-12-31 -o ./output
```

??? example "What you get"

    ```text
    output/
    └── study_area_NDSI.zarr/    # NDSI_Snow_Cover (time, lat, lon), float16, and the pixel counters
    ```

    `result` is this store opened lazily: an `xarray.Dataset` whose `NDSI_Snow_Cover` is presented as float64 with dimensions `(lat, lon, time)`, as in 0.0.1. See the [Quick Start](quickstart.md) for how to read and plot it.

---

## Key Features

<div class="grid cards" markdown>

-   :material-cloud-sync:{ .lg .middle } **Cloud Processing**

    ---

    Data come straight from Google Earth Engine, reprojected on the server to the coordinate system you choose. Each day is downloaded once and processed while the download goes on; the downloaded MODIS data are kept on disk only if you ask for them.

-   :material-satellite-variant:{ .lg .middle } **Sensor Fusion**

    ---

    Combines Terra (morning pass) and Aqua (afternoon pass) observations: Terra first, Aqua where Terra is missing. Before Aqua's first images (2002-07-04) the run uses Terra only, and after Terra's last ones (2026-12-01) Aqua only.

-   :material-speedometer:{ .lg .middle } **Compiled Core**

    ---

    The gap-filling runs in a compiled core written in Rust. Measured through the Python function on already downloaded synthetic inputs, a run is 5x (120 days) to 35x (1,920 days) faster than with 0.0.1 on a 256 x 256 px grid, and 27x faster on 1024 x 1024 px x 365 days. With a real Earth Engine download, most of the time is the download itself.

-   :material-memory:{ .lg .middle } **Flat Memory**

    ---

    Memory holds one batch of input days at a time (at most 64). Measured through the Python function on already downloaded synthetic inputs, 256 x 256 px: about 446 MB at 480 days and 431 MB at 1,920 days (0.0.1: 885 MB and 2,324 MB). Peak memory scales with the area of the grid, not the number of days.

-   :material-archive:{ .lg .middle } **Compact Storage**

    ---

    Zarr v3 with zstd compression: chunks of 32 days x 64 x 64 px in shard files, at most 19 files per store until it outgrows one shard (about 36 years of a 900 x 1,300 px region). On three real outputs the store is 45 to 76 % smaller than with 0.0.1. float16 by default.

-   :material-check-decagram:{ .lg .middle } **Same Results, Same API**

    ---

    Output values are identical, bit for bit, to 0.0.1 for every combination of interpolation method and spatial correction. `process_modis_ndsi_cloud`, `modis_time_series_cloud` and the `snowmappy` command (with its interactive wizard) work as before.

</div>

---

## Documentation Overview

| Section | Description |
|---------|-------------|
| [**Installation**](installation.md) | Install SnowMapPy with pip or from source |
| [**Quick Start**](quickstart.md) | Run a first analysis and read the result |
| [**Google Earth Engine Setup**](gee-setup.md) | Sign in and set up a Cloud project for Earth Engine |
| [**User Guide**](user-guide/index.md) | In-depth explanations of all features |
| [**API Reference**](api/index.md) | Complete API documentation with examples |
| [**Examples**](examples/index.md) | Worked workflows |
| [**CLI Reference**](cli.md) | Command-line interface and MCP server |
| [**Changelog**](changelog.md) | What changed in each release |

---

## Scientific Foundation

SnowMapPy implements algorithms validated in peer-reviewed research for snow cover mapping in mountainous regions:

!!! quote "Paper"
    
    Elyoussfi, H., Bechri, H., Bousbaa, M., Belaqziz, S., Sproles, E. A., Acharki, S., Chehbouni, A., & Boudhar, A. (2026). **SnowMapPy: An automated GEE Python tool for snow cover mapping and monitoring in the Moroccan Atlas Mountains.** *SoftwareX*, 35, 103006.
    
    [:material-link: View article](https://doi.org/10.1016/j.softx.2026.103006)

!!! quote "Conference abstract"
    
    Elyoussfi, H., Boudhar, A., Belaqziz, S., Bousbaa, M., Bechri, H., Sproles, E. A., & Benzhair, F. (2025). **SnowMapPy v1.0: A Python Package for Automated Snow Cover Mapping and Monitoring in Mountain Regions.** *EGU General Assembly 2025*, Vienna, Austria, 27 Apr–2 May 2025, EGU25-20632.
    
    [:material-link: View abstract](https://doi.org/10.5194/egusphere-egu25-20632)

!!! quote "Related Publication"
    
    Bousbaa, M., Boudhar, A., Kinnard, C., Elyoussfi, H., Karaoui, I., Eljabiri, Y., Bouamri, H., & Chehbouni, A. (2024). **An accurate snow cover product for the Moroccan Atlas Mountains: Optimization of the MODIS NDSI index threshold and development of snow fraction estimation models.** *International Journal of Applied Earth Observation and Geoinformation*, 129, 103851.
    
    [:material-link: Read the paper](https://doi.org/10.1016/j.jag.2024.103851)

The method is not tied to one region: it can be applied to any study area covered by the MODIS snow products and the SRTM elevation model, which means between 56° S and 60° N. It was made for mountains: every pixel below 1000 m is written as 0, snow-free, whatever the satellites saw.

---

## Authors

<div class="grid cards" markdown>

-   **Haytam Elyoussfi**

    ---

    Lead Developer
    
    :material-email: haytam.elyoussfi@um6p.ma

-   **Hatim Bechri**

    ---

    Co-Author
    
    :material-email: hatim.bechri@uqtr.ca

-   **Mostafa Bousbaa**

    ---

    Co-Author
    
    :material-email: Mostafa.bousbaa@um6p.ma

</div>

---

## Community and Support

- :material-github: [GitHub Issues](https://github.com/haytamelyo/SnowMapPy/issues) — Report bugs or request features
- :material-star: [Star the repo](https://github.com/haytamelyo/SnowMapPy) — Show your support
- :material-account-group: [Contributing](contributing.md) — Help improve SnowMapPy

---

<div align="center" markdown>

**Built for the snow hydrology research community**

</div>

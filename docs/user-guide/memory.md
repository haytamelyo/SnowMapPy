# Memory Optimization

How SnowMapPy keeps memory use flat, whatever the length of the time series.

---

## Overview

SnowMapPy 1.0.0 streams: each day is downloaded once and processed while the download goes on, and the output is written while the computation runs. Memory holds one batch of input days at a time (at most 64), never the whole time series, so it does not grow with the number of days. It scales with the area of the grid.

!!! success "Key Benefits"

    - Memory use does not grow with the length of the time series: one run can cover the whole period you need
    - Measured through the Python function on a 256 x 256 px grid: about **446 MB at 480 days** and **431 MB at 1,920 days** (SnowMapPy 0.0.1: 885 MB and 2,324 MB)
    - The dataset the functions return is read from the saved store on demand, not held in memory

---

## Memory Optimization Strategies

### 1. Server-Side Reprojection

Earth Engine reprojects and resamples the MODIS data and the DEM to the CRS of the run on its servers, and sends only the area around the study area. Nothing is reprojected on your machine.

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    crs="EPSG:32629",  # reprojected on the Earth Engine servers
)
```

!!! tip "Impact"

    - No local memory spike during reprojection
    - The data arrive on the grid used for processing

### 2. Streaming and Lazy Loading

The inputs are opened lazily (Dask), and the gap-filling reads them a batch of days at a time:

1. A batch of days is downloaded; each day is masked and merged into one map as soon as it arrives.
2. The merged days pass through a short queue that holds the 6 days an output day needs, plus the days being computed in parallel (one per processor core).
3. Output days are computed while the next days download, and written to the store in blocks of 32 days. Until the last one, the store is in a folder of its own beside its place (`<file_name>.part-` and eight characters), so a run that fails leaves an earlier result of the same name as it was.
4. At the end, the functions return the store opened lazily: reading it costs memory only for what you select.

!!! tip "Impact"

    - Memory does not depend on the number of days
    - Download and computation overlap
    - A machine with more processor cores keeps a few more days in memory

### 3. Float16 Output

Results are stored in `float16` by default:

| Data Type | Bytes per Value | Values 0-100 |
|-----------|-----------------|--------------|
| float64 | 8 | Exact: the computed values |
| float32 | 4 | Whole values exact; fractions from `linear` and `cubic` rounded to float32 precision |
| **float16** (default) | 2 | Whole values exact; fractions from `linear` and `cubic` rounded (by at most about 0.03) |
| uint8 (opt-in, `nearest` only) | 1 | Whole values only; 255 = missing |

!!! tip "Impact"

    - The computation always runs in float64; `output_dtype` sets the type stored on disk and the size of the block of output days held before it is written
    - Whole NDSI values (0 to 100) lose nothing in float16
    - `uint8` was 21 to 23 % smaller than float16 on the synthetic test sets

### 4. Compressed, Sharded Store

The store keeps chunks of 32 days x 64 x 64 px, compressed with zstd, in one shard file; chunks that are entirely missing are not written (see [Output Formats](output.md)).

!!! tip "Impact"

    - At most 19 files while the data fit in one shard file, about 36 years of a 900 x 1,300 px region (0.0.1 wrote one file per chunk)
    - 45 to 76 % smaller than 0.0.1 on three real outputs
    - Reading a day or a pixel's time series reads only the chunks it needs

---

## Memory Usage Estimates

### Per Study Area Size

Peak memory scales with the number of pixels of the grid. The grid covers the bounding box of the study area at the MODIS resolution (about 500 m), pixels outside the shapefile included.

| Grid | Days | Peak memory, 1.0.0 | Peak memory, 0.0.1 |
|------|------|--------------------|--------------------|
| 256 x 256 px | 480 | about 446 MB | 885 MB |
| 256 x 256 px | 1,920 | about 431 MB | 2,324 MB |

### Per Time Range

Memory does not grow with the number of days: in the table above, four times as many days take no more memory with 1.0.0, while 0.0.1 needed more than twice as much.

!!! warning "These Are Measurements on One Grid"

    The numbers above were measured through the Python function on a 256 x 256 px grid. Actual memory depends on the size of your grid, the number of processor cores and the other libraries loaded in your session.

---

## Best Practices

### 1. One Run for the Whole Period

You do not need to split a long period into years or seasons to save memory. If you want one store per year anyway, remember that each run uses the first 3 and the last 2 days of its own input series as window padding (see [Algorithm](algorithm.md#the-6-day-moving-window)).

### 2. Monitor Memory

During processing, monitor your system's memory:

=== "Windows"
    ```powershell
    # Task Manager or Resource Monitor
    taskmgr
    ```

=== "Linux"
    ```bash
    # Real-time monitoring
    htop
    # Or snapshot
    free -h
    ```

=== "Python"
    ```python
    import psutil  # not a SnowMapPy dependency; if missing: pip install psutil

    def print_memory():
        mem = psutil.virtual_memory()
        print(f"Used: {mem.used / 1e9:.1f} GB / {mem.total / 1e9:.1f} GB")
    ```

### 3. Load Only What You Need

The returned dataset is presented as float64 (8 bytes per value): calling `.values` or `.load()` on all of it loads the whole time series. Select the days and area first. Opening the store directly gives float16 (2 bytes per value); convert to float32 before sums and means, which overflow in float16.

```python
import xarray as xr

ds = xr.open_zarr("output/study_area_NDSI.zarr")
january = ds["NDSI_Snow_Cover"].sel(time=slice("2020-01-01", "2020-01-31"))
january_mean = january.astype("float32").mean("time").load()
```

---

## Configuration Options

### Output Data Type

Control the stored type (the computation is float64 in every case):

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    output_dtype="float16",     # Default: 2 bytes per value
    # output_dtype="float32"    # 4 bytes per value
    # output_dtype="float64"    # 8 bytes per value
    # output_dtype="uint8"      # 1 byte per value, with interpolation_method="nearest" only
)
```

Command line: `--output-dtype {float16,float32,float64,uint8}`.

### Saving the Downloaded Data

`save_original_data=True` (`--save-original`) streams the original Terra, Aqua and DEM data to Zarr stores in `output_path` as they are downloaded; the gap-filling then reads those saved copies, so nothing is downloaded twice. In this mode the download finishes before the gap-filling starts. It costs disk space, and lets you run the gap-filling again with other options without downloading (see [Slow Processing](#slow-processing)).

---

## Troubleshooting

### Out of Memory Errors

If you encounter `MemoryError`:

1. **Reduce the study area**: memory scales with the grid area. Splitting the area into tiles changes the results, though: `elevation_mean` computes its statistics over the whole grid of each day, and `neighbor_based` looks across tile edges.
2. **Do not shorten the time range**: it does not change peak memory.
3. **Increase available RAM**:
    - Close other applications
    - Add more physical RAM
    - Increase swap/pagefile
4. **When analysing the result**, select before loading (see [Load Only What You Need](#3-load-only-what-you-need)).

### Slow Processing

If processing is slower than expected:

1. **Check network connection**: with a real Earth Engine download, most of the time is the download itself, and it depends on the region and the connection.
2. **Do not download the same data twice**: run once with `save_original_data=True`, then run the gap-filling on the saved stores with other options:

```python
import os
import xarray as xr
from SnowMapPy import modis_time_series_cloud

folder = "./output"  # where save_original_data=True wrote MOD.zarr, MYD.zarr, ...

def saved(name):
    return xr.open_zarr(os.path.join(folder, f"{name}.zarr"))

result, counters = modis_time_series_cloud(
    saved("MOD"), saved("MYD"), saved("MOD_class"), saved("MYD_class"), saved("DEM"),
    output_zarr=folder,
    file_name="study_area_NDSI_cubic",
    interpolation_method="cubic",
)
```

Pass `None` for the two Aqua stores when the period has no Aqua data, and `target_crs` with the CRS of the run when it was not EPSG:4326.

---

## Architecture Diagram

```mermaid
graph TB
    subgraph "Google Earth Engine (Remote)"
        A[MODIS Terra, Aqua and SRTM DEM] --> B[Reprojection and resampling]
        B --> C[Transfer, a batch of days at a time]
    end

    subgraph "Local Machine"
        C --> D[Clip to the study area]
        D --> E[Mask and merge each day once]
        E --> F[Queue of 6-day windows]
        F --> G[Compiled core: days in parallel]
        G --> H[Blocks of 32 days in the output type]
        H --> I[Zarr store: zstd chunks in one shard]
    end

    style A fill:#e1f5fe
    style B fill:#e1f5fe
    style C fill:#e1f5fe
    style D fill:#e8f5e9
    style E fill:#e8f5e9
    style F fill:#e8f5e9
    style G fill:#e8f5e9
    style H fill:#e8f5e9
    style I fill:#e8f5e9
```

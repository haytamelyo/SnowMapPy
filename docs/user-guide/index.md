# User Guide

Welcome to the SnowMapPy User Guide. This section explains what SnowMapPy computes, how to choose its options, and how to use its output.

---

## What You'll Learn

This guide covers:

| Topic | Description |
|-------|-------------|
| [Algorithm Overview](algorithm.md) | The gap-filling method, step by step |
| [Interpolation Methods](interpolation.md) | Choosing the temporal interpolation: `nearest`, `linear` or `cubic` |
| [Spatial Correction](spatial-correction.md) | DEM-based snow correction: `elevation_mean`, `neighbor_based` or `none` |
| [Output Formats](output.md) | The Zarr store, its metadata and pixel counters, and exports |
| [Memory Optimization](memory.md) | Why memory stays flat with long time series, and what drives it |

---

## Processing Pipeline

SnowMapPy implements a multi-stage processing pipeline. Each output day is computed from a 6-day window: the 3 days before it, the day itself and the 2 days after it.

```mermaid
graph TB
    subgraph Input
        A[MODIS Terra MOD10A1]
        B[MODIS Aqua MYD10A1]
        C[SRTM DEM]
        D[Study Area Shapefile]
    end

    subgraph "Quality Control (each day, once)"
        E[Mask pixels outside the study area]
        F[Mask classes 200, 201, 211, 237, 239, 250, 254]
    end

    subgraph "Sensor Fusion"
        G[Combine Terra + Aqua]
        H[Terra first, Aqua fills the gaps of Terra]
    end

    subgraph "Gap Filling (each day, 6-day window)"
        I[Spatial correction of the day]
        J[Values above 100 set to missing]
        K[Temporal interpolation]
        L[Clip to 0-100, set pixels below 1000 m to 0]
    end

    subgraph Output
        M[Zarr store with pixel counters]
    end

    A --> E
    B --> E
    D --> E
    C --> E
    E --> F
    F --> G
    G --> H
    H --> I
    C --> I
    I --> J
    J --> K
    K --> L
    C --> L
    L --> M
```

---

## Quick Navigation

<div class="grid cards" markdown>

-   :material-chart-line:{ .lg .middle } **Algorithm**

    ---

    Understand the 6-day moving window, the quality control and the Terra/Aqua fusion.

    [:octicons-arrow-right-24: Read more](algorithm.md)

-   :material-function:{ .lg .middle } **Interpolation**

    ---

    Compare the nearest, linear and cubic interpolation methods.

    [:octicons-arrow-right-24: Read more](interpolation.md)

-   :material-terrain:{ .lg .middle } **Spatial Correction**

    ---

    Learn how the DEM and the snow seen on a day fill that day's cloud gaps.

    [:octicons-arrow-right-24: Read more](spatial-correction.md)

-   :material-memory:{ .lg .middle } **Memory Optimization**

    ---

    Memory does not grow with the length of the time series: see what it depends on.

    [:octicons-arrow-right-24: Read more](memory.md)

-   :material-file-export:{ .lg .middle } **Output Formats**

    ---

    Work with the Zarr output, its metadata and counters, and export to GeoTIFF, NetCDF or CSV.

    [:octicons-arrow-right-24: Read more](output.md)

</div>

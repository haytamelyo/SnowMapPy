# Interpolation Methods

SnowMapPy offers three temporal interpolation methods for gap-filling. This guide explains exactly what each one computes and helps you choose.

---

## Overview

| Method | How it fills a missing day | Values produced | Valid days needed |
|--------|----------------------------|-----------------|-------------------|
| **Nearest** (`"nearest"`, default) | The closest earlier valid day; if there is none, the closest later one | Observed values only | 1 |
| **Linear** (`"linear"`) | Straight line between the valid days just before and just after | Fractions between observations | 2 (1 gives that value) |
| **Cubic** (`"cubic"`) | Catmull-Rom curve through the valid days around it | Fractions, may overshoot (then clipped) | 4 (fewer: linear) |

### What the Interpolation Sees

Interpolation runs per pixel, on the 6 values of the window of the current day $t$: days $t-3$ to $t+2$ (see [Algorithm](algorithm.md#the-6-day-moving-window)).

- The values are the merged Terra/Aqua values after quality control.
- The value of day $t$ has already been through the spatial correction; the other five days have not.
- Values above 100 are treated as missing on all six days.
- Only the value of day $t$ is kept. A pixel that already has a valid value on day $t$ is not changed.

After interpolation, values are clipped to 0..100 and pixels below 1000 m are set to 0.

---

## Nearest Neighbor (`"nearest"`)

Takes an observed value from another day of the window: earlier days first, later days only if no earlier day is valid.

### How It Works

```text
Day:    -3   -2   -1    0   +1   +2
Value:  45   --   --    ?   60   --
                        ↓
                       45   (an earlier day is valid, so it wins over the closer day +1)
```

### Mathematical Definition

For target day $t$:

$$
\hat{v}_t =
\begin{cases}
v_{t-k}, & k = \min\{k \in \{1, 2, 3\} : v_{t-k} \text{ valid}\} \\
v_{t+k}, & \text{if no earlier day is valid, with } k = \min\{k \in \{1, 2\} : v_{t+k} \text{ valid}\}
\end{cases}
$$

If no day of the window is valid, the pixel stays missing.

### Characteristics

!!! success "Advantages"

    - **Preserves original values**: every filled value is a value MODIS observed (a whole number from 0 to 100)
    - **Works with any number of valid days**: needs only 1 observation
    - **Compact output**: the only method that allows `output_dtype="uint8"`
    - **Same returned values as 0.0.1**: with `nearest`, the dataset the functions return holds the same values as 0.0.1 returned (see [Output Formats](output.md#returned-dataset))

!!! warning "Limitations"

    - **Prefers the past**: an earlier day is used even when a later day is closer
    - **Discontinuous**: can create abrupt changes from one day to the next
    - **No trend estimation**: ignores how snow cover changes across the window

### Recommended For

- Snow/no-snow classification of the gap-filled maps
- When every value must be an observed value
- Compact `uint8` output

### Usage

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    interpolation_method="nearest",  # the default
)
```

Command line: `-i nearest` (the default).

---

## Linear Interpolation (`"linear"`)

Draws a straight line between the valid day just before and the valid day just after the missing day.

### How It Works

```text
Day:    -3   -2   -1    0   +1   +2
Value:  40   --   --    ?   --   60
                        ↓
                       52   (3/5 of the way from 40 to 60)
```

### Mathematical Definition

Given the last valid day before $t$, $t_a$ (value $v_a$), and the first valid day after $t$, $t_b$ (value $v_b$):

$$
\hat{v}_t = v_a + \frac{t - t_a}{t_b - t_a} (v_b - v_a)
$$

At the edges of the window:

- valid days only before $t$: the value of the last of them;
- valid days only after $t$: the value of the first of them;
- one valid day in the window: its value.

### Characteristics

!!! success "Advantages"

    - **Continuous**: gradual transitions between observations
    - **Uses both sides**: weights the days before and after by their distance to the missing day

!!! warning "Limitations"

    - **Assumes linear change**: may not capture nonlinear melt or accumulation
    - **Fractional values**: they are rounded when stored as float16 (by at most about 0.03), and `uint8` output is refused

### Recommended For

- Continuous NDSI time series
- When the change between the days before and after a gap matters

### Usage

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    interpolation_method="linear",
)
```

Command line: `-i linear`.

---

## Cubic Interpolation (`"cubic"`)

Fits a Catmull-Rom cubic curve through the valid days around the missing day.

### How It Works

```text
Day:    -3   -2   -1    0   +1   +2
Value:  10   30   40    ?   70   100
                        ↓
                      53.75   (linear would give 55)
```

### Mathematical Definition

Let the valid days of the window, in order, have values $q_0, q_1, \dots, q_{n-1}$. The missing day $t$ lies between two consecutive valid days $t_k$ and $t_{k+1}$. With

$$
p_0 = q_{\max(0,\,k-1)}, \quad p_1 = q_k, \quad p_2 = q_{k+1}, \quad p_3 = q_{\min(n-1,\,k+2)}, \qquad u = \frac{t - t_k}{t_{k+1} - t_k}
$$

the value is

$$
\hat{v}_t = \tfrac{1}{2}\left(2p_1 + (-p_0 + p_2)\,u + (2p_0 - 5p_1 + 4p_2 - p_3)\,u^2 + (-p_0 + 3p_1 - 3p_2 + p_3)\,u^3\right)
$$

The control points $p_0$ and $p_3$ are the next valid values on each side, whatever the number of days between them. If $t$ is before the first or after the last valid day, the value of that nearest valid day is used, as with linear.

### Characteristics

!!! success "Advantages"

    - **Smoothest**: follows the curvature of the series through four observations
    - **Captures curvature**: suited to nonlinear melt and accumulation

!!! warning "Limitations"

    - **Requires 4 valid days**: with 2 or 3 valid days in the window it gives the linear result, with 1 that day's value
    - **Can overshoot**: may produce values outside the range of the observations; they are then clipped to 0..100
    - **Fractional values**: rounded when stored as float16 (by at most about 0.03); `uint8` output is refused

### Recommended For

- Continuous NDSI time series with smooth transitions
- Series where the window often holds 4 or more valid days

### Usage

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project",
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output",
    interpolation_method="cubic",
)
```

Command line: `-i cubic`.

---

## Visual Comparison

The same windows (day 0 missing) filled by each method:

| Window (days -3 to +2) | `nearest` | `linear` | `cubic` |
|------------------------|-----------|----------|---------|
| `45  --  --  ?  60  --` | 45 | 56.25 | 56.25 (2 valid days: linear) |
| `40  --  --  ?  --  60` | 40 | 52 | 52 (2 valid days: linear) |
| `30  45  --  ?  --  60` | 45 | 52.5 | 52.5 (3 valid days: linear) |
| `10  30  40  ?  70  100` | 40 | 55 | 53.75 |
| `--  --  --  ?  60  80` | 60 | 60 | 60 |
| `--  --  --  ?  --  --` | missing | missing | missing |

These are the values before the final rules: a pixel below 1000 m becomes 0 in every case.

---

## Performance Benchmarks

All three methods run in the compiled core, on the six values of each pixel. For the measured speed of SnowMapPy 1.0.0 against 0.0.1, see [Algorithm: Performance Considerations](algorithm.md#performance-considerations). With a real Earth Engine download, most of the run time is the download itself, whichever method you choose.

---

## Fallback Behavior

When the window holds few valid days:

1. **Cubic** → gives the **linear** result with 2 or 3 valid days
2. **Linear** and **cubic** → use the single value with 1 valid day, and the nearest valid day's value when all valid days are on one side
3. **Nearest** → uses the closest earlier valid day, else the closest later one
4. **No valid day** → the pixel stays missing (NaN), unless it is below 1000 m (then 0)

---

## Recommendation Summary

```mermaid
graph TD
    A[Choose Interpolation Method] --> B{Only observed values, or uint8 output?}
    B -->|Yes| C[nearest]
    B -->|No| D{Follow the curvature of the series?}
    D -->|Yes| E[cubic]
    D -->|No| F[linear]
```

**Default**: `"nearest"`, the default of the functions and of the command line since 0.0.1.

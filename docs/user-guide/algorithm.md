# Algorithm Overview

This page explains how SnowMapPy turns daily MODIS snow cover into a gap-filled time series. The method is the one published with SnowMapPy 0.0.1 (the version described in the SoftwareX paper). Version 1.0.0 runs it in a compiled core and gives the same values, bit for bit.

---

## The Cloud Problem

MODIS (Moderate Resolution Imaging Spectroradiometer) observes snow cover every day at about 500 m resolution, from two satellites, Terra and Aqua. Their daily products, MOD10A1 (Terra) and MYD10A1 (Aqua), give each pixel an NDSI snow cover value from 0 to 100, or a class code when no value could be retrieved: cloud, night, water, missing data and others.

!!! warning "Challenge"

    Clouds hide the ground on many days, most of all in mountains and in winter, so a daily MODIS map has gaps. A continuous snow cover series needs a value for those pixels.

---

## Gap-Filling Strategy

SnowMapPy fills the gaps with:

1. **Quality control**: class codes that carry no snow cover value are set to missing (see [Quality Assurance](#quality-assurance)).
2. **Sensor fusion**: Terra and Aqua are merged into one map per day.
3. **Spatial correction**: missing pixels of the day are filled from the elevation and the snow seen that day (see [Spatial Correction](spatial-correction.md)).
4. **Temporal interpolation**: pixels still missing are filled from the same pixel on nearby days (see [Interpolation Methods](interpolation.md)).

Then the values are clipped to 0..100 and every pixel below 1000 m is set to 0.

### The 6-Day Moving Window

Each output day is computed from a window of 6 days:

```text
Window: [-3, -2, -1, 0, +1, +2]
        └ 3 days before ┘  │  └ 2 days after ┘
                      current day
```

For each pixel on day `t`:

1. Take the merged Terra/Aqua values of days `t-3` to `t+2`.
2. If the value of day `t` is missing, try the spatial correction (it works on day `t` only).
3. Set values above 100 to missing, on all six days.
4. If the value of day `t` is still missing, interpolate it from the other days of the window.
5. Clip it to 0..100, and set it to 0 if the pixel is below 1000 m.

!!! info "Why 6 Days?"

    The window is fixed by the published method: 3 days before and 2 days after the current day. The output records it in the attributes `snowmappy_window_days_before` (3) and `snowmappy_window_days_after` (2).

!!! note "Output days"

    The window needs 3 days before and 2 days after each output day, so the first 3 and the last 2 days of the input series are used only as padding: the output starts on the 4th day of the input series and ends 2 days before its last day. No extra days are downloaded for this padding.

    The input series runs from the first to the last Terra image, and after Terra's last day (2026-12-01) to the last Aqua image. With `process_modis_ndsi_cloud` and the `snowmappy` command, those are the images from `start_date` to the day before `end_date` (the Earth Engine date filter excludes the end date). For example, `start_date="2020-01-01"` and `end_date="2020-12-31"` give maps from 2020-01-04 to 2020-12-28 (when Terra has images on 2020-01-01 and 2020-12-30). To get maps from day A to day B, set `start_date` to A minus 3 days and `end_date` to B plus 3 days.

---

## Sensor Fusion

MODIS flies on two satellites:

| Satellite | Overpass | Product | Earth Engine collection | Data |
|-----------|----------|---------|-------------------------|------|
| **Terra** | Morning | MOD10A1 | `MODIS/061/MOD10A1` | 2000-02-24 to 2026-12-01 |
| **Aqua** | Afternoon | MYD10A1 | `MODIS/061/MYD10A1` | From 2002-07-04 |

SnowMapPy merges them into one map per day, matching the two products by calendar date:

```text
for each pixel and day:
    terra_ok = the Terra value is present and its class is not masked
    aqua_ok  = the Aqua value is present and its class is not masked
    if terra_ok:   use the Terra value
    elif aqua_ok:  use the Aqua value
    else:          missing (filled later if possible)
```

!!! success "Terra First"

    Terra is the primary source, as in the published method: Aqua never replaces a valid Terra value, it only fills Terra's gaps. The output records the rule as `snowmappy_merge_rule = "terra_first_aqua_fills_gaps"`.

    Before 2002-07-04 there are no Aqua images. A run over that period uses Terra alone, and the output says so (`snowmappy_aqua_available = false`, and the `summary` and `platform` attributes name Terra only).

!!! note "After Terra"

    NASA [ended Terra's data collection](https://science.nasa.gov/blogs/science-news/2026/11/17/nasas-terra-mission-to-end/) on 2026-12-01, and Aqua goes on. The days after it are made from Aqua alone, in the way every day without a Terra image always was: Aqua fills what Terra misses. The version of the published paper (0.0.1) stops with Terra: these days are new in 1.0.0, and all earlier days keep its values, bit for bit.

    One satellite sees less through the clouds than two, so more of these days is filled than observed: compare `n_missing_initial` before and after. The `summary` of the output says from which day on Aqua is alone, and `platform` names Aqua only when Terra has no day in the run.

---

## Gap-Filling Process

### Step 1: Prepare Each Input Day

Each day of the input series is prepared once, as soon as it is downloaded:

- the values are converted to float64; all later computation is in float64;
- pixels outside the study area (where the clipped DEM has no value) are set to missing;
- pixels whose class is masked (see [Quality Assurance](#quality-assurance)) are set to missing, for Terra and Aqua separately;
- Terra and Aqua are merged as described above.

### Step 2: Extract Window Values

For target pixel $(x, y)$ on day $t$:

$$
W_{t} = \{v_{t-3}, v_{t-2}, v_{t-1}, v_{t}, v_{t+1}, v_{t+2}\}
$$

where $v_i$ is the merged value of the pixel on day $i$.

### Step 3: Apply Spatial Correction

The missing pixels inside the study area are counted (counter `n_missing_initial`). Then the selected spatial correction (`elevation_mean` by default, `neighbor_based` or `none`) fills missing pixels of day $t$ only; the other five days of the window are not corrected. The pixels it fills are counted (`n_filled_spatial`).

### Step 4: Remove Values Above 100

In all six days of the window, values above 100 are set to missing. This happens after the spatial correction, so the correction counts such values as present when it computes its share of missing pixels. The order is part of the method.

### Step 5: Interpolate

If $v_t$ is still missing, it is interpolated with the selected method (`nearest` by default, `linear` or `cubic`) from the valid values of the window:

$$
V_{t} = \{v_i \in W_t : v_i \text{ is not missing}\}
$$

A pixel with no valid value in the whole window stays missing. The pixels filled here are counted (`n_filled_temporal`).

### Step 6: Final Rules

- Values are clipped to $[0, 100]$.
- Every pixel below 1000 m is set to 0 (no snow), whatever its value, including a missing one. The method was made for mountains: a 0 below 1000 m does not mean that no snow was seen.
- Pixels outside the study area stay missing (NaN).
- The day is converted to the output type (float16 by default) only when it is written.

---

## Quality Assurance

SnowMapPy reads the `NDSI_Snow_Cover` band (the value) and the `NDSI_Snow_Cover_Class` band (why there is no value) of both products. Pixels whose class is one of the following are set to missing:

| `NDSI_Snow_Cover_Class` | Meaning | Action |
|-------------------------|---------|--------|
| 200 | Missing data | Set to missing |
| 201 | No decision | Set to missing |
| 211 | Night | Set to missing |
| 237 | Inland water | Set to missing |
| 239 | Ocean | Set to missing |
| 250 | Cloud | Set to missing |
| 254 | Detector saturated | Set to missing |

`NDSI_Snow_Cover` values from 0 to 100 are kept. Any value above 100 that remains after this masking is set to missing in Step 4, and a pixel without a value is missing from the start.

Water pixels (237, 239) are masked like clouds and go through the same filling steps.

The masked classes are recorded in the output (`snowmappy_invalid_class_values` and `snowmappy_invalid_class_meanings`) and are available in Python as `SnowMapPy.INVALID_CLASSES`.

---

## Performance Considerations

The gap-filling runs in a compiled core written in Rust, shipped inside the wheel as `SnowMapPy._core`. Numba is no longer used on this path; it stays installed for the 0.0.1 helper functions.

- Each input day is masked and merged once, as soon as it arrives, while the download goes on.
- Output days are independent, so the core computes several days in parallel, one per processor core.
- Memory holds one batch of input days at a time (at most 64), so it does not grow with the length of the time series (see [Memory Optimization](memory.md)).
- The arithmetic is done in float64 in the same order as in 0.0.1, which is what keeps the values identical.

!!! tip "Performance"

    On already downloaded (cached) synthetic inputs, through the Python function, 1.0.0 is 5x faster than 0.0.1 on 120 days of a 256 x 256 px grid and 35x faster on 1,920 days of the same grid; on 1024 x 1024 px x 365 days it takes 22 s instead of 587 s (27x). With a real Earth Engine download, most of the time is the download itself, so the gain depends on the region and the connection.

---

## Validation

SnowMapPy 1.0.0 gives the same output values as 0.0.1, bit for bit: the same float16 numbers, missing pixels in the same places and the same pixel counters, for every combination of the three interpolation methods and the three spatial corrections. This was checked on synthetic test sets and on real basins downloaded from Earth Engine.

See the [Scientific Foundation](../index.md#scientific-foundation) section for the publications that describe and validate the method.

---

## Next Steps

- [Interpolation Methods](interpolation.md) - Choose the right interpolation
- [Spatial Correction](spatial-correction.md) - DEM-based adjustments
- [Output Formats](output.md) - What the output store contains

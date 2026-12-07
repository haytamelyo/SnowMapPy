//! Per-day kernels: term-by-term ports of the reference `_numba_kernels.py`
//! (haytamelyo/SnowMapPy @ 5e13e83), arranged as `run_fast` in `bench/oracle_equivalence.py`.
//!
//! Exactness rules, all load-bearing for bit parity: f64 only, never `mul_add`, the
//! spatial-correction sums are serial and row-major, formulas keep the reference's term order.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    Nearest,
    Linear,
    Cubic,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Spatial {
    /// "old" / "elevation_mean"
    ElevationMean,
    /// "new" / "neighbor_based"
    NeighborBased,
    None,
}

pub const ELEVATION_THRESHOLD_M: f64 = 1000.0;
/// missing data, no decision, night, inland water, ocean, cloud, detector saturated
pub const INVALID_CLASSES: [f64; 7] = [200.0, 201.0, 211.0, 237.0, 239.0, 250.0, 254.0];

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Counts {
    pub missing_initial: i32,
    pub filled_spatial: i32,
    pub filled_temporal: i32,
}

/// Ingest, once per sensor pixel: NaN outside the ROI (DEM is NaN) and where the class is invalid.
#[inline]
pub fn masked(value: f64, class: f64, outside_roi: bool) -> f64 {
    if outside_roi || INVALID_CLASSES.contains(&class) { f64::NAN } else { value }
}

/// Ingest merge: Aqua only where Terra is NaN and Aqua is not.
#[inline]
pub fn merge(terra: f64, aqua: f64) -> f64 {
    if terra.is_nan() && !aqua.is_nan() { aqua } else { terra }
}

/// One output day from merged days t-3..=t+2 (`win[3]` is day t; frames are row-major `ny * nx`).
/// `out` receives the gap-filled day as f64; the caller casts to the stored dtype.
pub fn process_day(
    win: [&[f64]; 6],
    dem: &[f64],
    (ny, nx): (usize, usize),
    method: Method,
    spatial: Spatial,
    out: &mut [f64],
) -> Counts {
    let cur = win[3];
    out.copy_from_slice(cur);
    let missing_initial = cur.iter().zip(dem).filter(|(v, z)| v.is_nan() && !z.is_nan()).count();
    // Spatial correction sees the current frame before `> 100 -> NaN`: its gap ratio counts
    // values above 100 as present.
    let filled_spatial = match spatial {
        Spatial::ElevationMean => elevation_mean(out, dem),
        Spatial::NeighborBased => neighbor_based(cur, out, dem, ny, nx),
        Spatial::None => 0,
    };
    let valid = |v: f64| if v > 100.0 { f64::NAN } else { v };
    let (mut before, mut after) = (0, 0);
    for (i, o) in out.iter_mut().enumerate() {
        let z = dem[i];
        let mut v = valid(*o);
        if v.is_nan() && !z.is_nan() {
            before += 1;
            let s = [valid(win[0][i]), valid(win[1][i]), valid(win[2][i]), v, valid(win[4][i]), valid(win[5][i])];
            v = interpolate(&s, method);
            after += v.is_nan() as usize;
        }
        if v < 0.0 {
            v = 0.0;
        } else if v > 100.0 {
            v = 100.0;
        }
        *o = if z < ELEVATION_THRESHOLD_M { 0.0 } else { v };
    }
    Counts {
        missing_initial: missing_initial as i32,
        filled_spatial: filled_spatial as i32,
        filled_temporal: (before - after) as i32,
    }
}

/// `apply_old_spatial_snow_correction`: fill gaps above the mean elevation of pixels at 100.
fn elevation_mean(cur: &mut [f64], dem: &[f64]) -> usize {
    let (mut high, mut gaps) = (0usize, 0usize);
    for (v, &z) in cur.iter().zip(dem) {
        if z > ELEVATION_THRESHOLD_M {
            high += 1;
            gaps += v.is_nan() as usize;
        }
    }
    if high == 0 || gaps as f64 / high as f64 >= 0.60 {
        return 0;
    }
    let (mut sum, mut n) = (0.0f64, 0usize);
    for (v, &z) in cur.iter().zip(dem) {
        if *v == 100.0 {
            sum += z; // serial row-major sum: the order is part of the result
            n += 1;
        }
    }
    if n <= 10 {
        return 0;
    }
    let mean = sum / n as f64;
    let mut filled = 0;
    for (v, &z) in cur.iter_mut().zip(dem) {
        if v.is_nan() && z > mean {
            *v = 100.0;
            filled += 1;
        }
    }
    filled
}

/// `apply_spatial_snow_correction(window_size=5, min_elevation=1000)`: a gap at or above 1000 m
/// becomes 100 when it lies above the mean elevation of the 100-valued pixels in its 5x5
/// neighbourhood. Neighbours are read from `src` (the frame before any fill).
fn neighbor_based(src: &[f64], out: &mut [f64], dem: &[f64], ny: usize, nx: usize) -> usize {
    let mut filled = 0;
    for i in 0..ny {
        for j in 0..nx {
            let p = i * nx + j;
            let z = dem[p];
            if !src[p].is_nan() || z.is_nan() || z < ELEVATION_THRESHOLD_M {
                continue;
            }
            let (mut n, mut sum) = (0usize, 0.0f64);
            for ni in i.saturating_sub(2)..=(i + 2).min(ny - 1) {
                for nj in j.saturating_sub(2)..=(j + 2).min(nx - 1) {
                    let q = ni * nx + nj;
                    if q != p && src[q] == 100.0 && !dem[q].is_nan() {
                        n += 1;
                        sum += dem[q];
                    }
                }
            }
            if n > 0 && z > sum / n as f64 {
                out[p] = 100.0;
                filled += 1;
            }
        }
    }
    filled
}

/// The value the reference kernels give day 3 of a 6-day series whose day 3 is NaN.
#[inline]
fn interpolate(s: &[f64; 6], method: Method) -> f64 {
    if method == Method::Nearest {
        // past days first (nearest first), then future days
        return [2, 1, 0, 4, 5].into_iter().map(|k| s[k]).find(|v| !v.is_nan()).unwrap_or(f64::NAN);
    }
    let prev = (0..3).rev().find(|&k| !s[k].is_nan());
    let next = (4..6).find(|&k| !s[k].is_nan());
    let (a, b) = match (prev, next) {
        (Some(a), Some(b)) => (a, b),
        (Some(k), None) | (None, Some(k)) => return s[k], // edges take the nearest valid value
        (None, None) => return f64::NAN,
    };
    let u = (3 - a) as f64 / (b - a) as f64;
    let n_valid = s.iter().filter(|v| !v.is_nan()).count();
    if method == Method::Linear || n_valid < 4 {
        return s[a] + u * (s[b] - s[a]);
    }
    // Catmull-Rom on the valid points; control points clamp at the ends of the valid list.
    let before = |k: usize| (0..k).rev().find(|&q| !s[q].is_nan());
    let after = |k: usize| (k + 1..6).find(|&q| !s[q].is_nan());
    let (p0, p1, p2, p3) = (s[before(a).unwrap_or(a)], s[a], s[b], s[after(b).unwrap_or(b)]);
    let (u2, u3) = (u * u, u * u * u);
    0.5 * (2.0 * p1
        + (-p0 + p2) * u
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * u2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * u3)
}

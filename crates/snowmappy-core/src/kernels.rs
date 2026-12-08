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
    // every invalid class is >= 200: one comparison settles the common cases (NaN, valid classes)
    if outside_roi || (class >= 200.0 && INVALID_CLASSES.contains(&class)) { f64::NAN } else { value }
}

/// Ingest merge: Aqua only where Terra is NaN and Aqua is not.
#[inline]
pub fn merge(terra: f64, aqua: f64) -> f64 {
    if terra.is_nan() && !aqua.is_nan() { aqua } else { terra }
}

/// float64 to float16 bits, rounded to nearest-even in one step from all 52 mantissa bits, as
/// numpy's `astype(float16)` (`npy_doublebits_to_halfbits`). `half::f16::from_f64` must not be
/// used: on x86 it converts through f32 and so rounds twice, which moves values that lie just
/// off a float16 tie.
pub fn f16_bits(v: f64) -> u16 {
    let d = v.to_bits();
    let sign = ((d >> 48) & 0x8000) as u16;
    let (exp, man) = (d & 0x7ff0_0000_0000_0000, d & 0x000f_ffff_ffff_ffff);
    if exp >= 0x40f0_0000_0000_0000 {
        // too large for float16, infinite or NaN (a NaN keeps its top payload bits and stays NaN)
        if exp == 0x7ff0_0000_0000_0000 && man != 0 {
            return sign + (0x7c00 + (man >> 42) as u16).max(0x7c01);
        }
        return sign + 0x7c00;
    }
    if exp <= 0x3f00_0000_0000_0000 {
        // subnormal float16 or signed zero
        if exp < 0x3e60_0000_0000_0000 {
            return sign;
        }
        let mut sig = (0x0010_0000_0000_0000 + man) << ((exp >> 52) - 998);
        if sig & 0x003f_ffff_ffff_ffff != 0x0010_0000_0000_0000 {
            sig += 0x0010_0000_0000_0000; // half a unit, except on an exact tie whose kept bit is even
        }
        return sign + (sig >> 53) as u16;
    }
    let mut sig = man;
    if sig & 0x0000_07ff_ffff_ffff != 0x0000_0200_0000_0000 {
        sig += 0x0000_0200_0000_0000;
    }
    // a carry out of the mantissa increments the exponent, up to infinity
    sign + ((exp - 0x3f00_0000_0000_0000) >> 42) as u16 + (sig >> 42) as u16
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

#[cfg(test)]
mod tests {
    use super::*;

    /// (float64 bits, float16 bits) from numpy 2.3.5 `astype(float16)`: values just off and
    /// exactly on float16 ties, signed zeros, NaN, subnormals, underflow and overflow.
    const NUMPY: [(u64, u16); 24] = [
        (0x40518200000112e1, 0x5461), (0x4051820000000000, 0x5460), (0x4051860000000000, 0x5462),
        (0x405181fffffeed1f, 0x5460), (0x4059000000000000, 0x5640), (0x0000000000000000, 0x0000),
        (0x8000000000000000, 0x8000), (0x7ff8000000000000, 0x7e00), (0x3e45798ee2308c3a, 0x0000),
        (0x40effe0000000000, 0x7c00), (0x40effdffae147ae1, 0x7bff), (0x3e70000000000000, 0x0001),
        (0x3e60000000000000, 0x0000), (0x3e60000000000001, 0x0001), (0x3fd5555555555555, 0x3555),
        (0x4040aaaaaaaaaaab, 0x502b), (0x4058fe0000000000, 0x5640), (0x4058ff0000000000, 0x5640),
        (0x3e88000000000000, 0x0003), (0x3f10000000000000, 0x0400), (0x3f0ff80000000000, 0x03ff),
        (0xc004000000000000, 0xc100), (0x7e37e43c8800759c, 0x7c00), (0x7ff0000000000000, 0x7c00),
    ];

    #[test]
    fn float16_rounding_matches_numpy() {
        for (d, h) in NUMPY {
            assert_eq!(f16_bits(f64::from_bits(d)), h, "{d:#018x}");
        }
        // Optional bulk check: SNOWMAPPY_F16_VECTORS=<dir> holding f16_in.bin (float64) and
        // f16_expected.bin (uint16), both little-endian, written from numpy.
        let Ok(dir) = std::env::var("SNOWMAPPY_F16_VECTORS") else { return };
        let read = |name: &str| std::fs::read(std::path::Path::new(&dir).join(name)).unwrap();
        let (input, expected) = (read("f16_in.bin"), read("f16_expected.bin"));
        assert_eq!(input.len() / 8, expected.len() / 2);
        for (d, h) in input.chunks_exact(8).zip(expected.chunks_exact(2)) {
            let (d, h) = (f64::from_le_bytes(d.try_into().unwrap()), u16::from_le_bytes(h.try_into().unwrap()));
            assert_eq!(f16_bits(d), h, "{:#018x}", d.to_bits());
        }
    }
}

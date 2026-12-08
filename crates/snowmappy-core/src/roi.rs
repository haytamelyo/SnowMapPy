//! Region-of-interest mask, bit for bit what the reference pipeline gets from
//! `ds.rio.clip([geom], crs, drop=False)` (rioxarray 0.21.0 -> rasterio 1.5.0 ->
//! GDAL 3.12.1 `GDALRasterizeGeometries`, `all_touched=False`, x86-64).
//!
//! std only. Every f64 expression keeps the operand order of the C/Python source it
//! mirrors; no `mul_add`, no reassociation. Do not "simplify" the arithmetic.
//!
//! Not covered (the reference raises or the input cannot come out of shapely):
//! non-finite coordinates, `lon[0] == lon[last]` or `lat[0] == lat[last]` on a grid with
//! more than one row and column (GDAL cannot invert the geotransform, rasterio raises;
//! this function returns an empty mask), geometry types other than Polygon / MultiPolygon.
//! GDAL works in one swath while the raster fits in GDAL_CACHEMAX (5 % of RAM by default);
//! beyond that it shifts line coordinates per swath, which this port does not imitate.

/// `lat`, `lon`: 1-D pixel-centre coordinates exactly as the dataset holds them at clip
/// time (lat may be ascending or descending, and the order matters). `polygons`: the first
/// feature's polygons (one for a Polygon, several for a MultiPolygon), each a list of
/// rings, exterior first, vertices `[x, y]` as in `__geo_interface__` (closed or not).
/// Returns the mask row-major, `lat.len()` rows by `lon.len()` columns, `true` = kept.
pub fn mask(lat: &[f64], lon: &[f64], polygons: &[Vec<Vec<[f64; 2]>>]) -> Vec<bool> {
    let (h, w) = (lat.len(), lon.len());
    let mut out = vec![false; h * w];
    if h == 0 || w == 0 {
        return out;
    }

    // rasterio.features.is_valid_geom: only the first ring of the first polygon is looked
    // at; fewer than 4 points there and the whole geometry is skipped with a warning.
    match polygons.first().and_then(|p| p.first()) {
        Some(ring) if ring.len() >= 4 => {}
        _ => return out,
    }

    // GDALInvGeoTransform, the "no rotation" branch.
    let gt = geotransform(lat, lon);
    if gt[1] == 0.0 || gt[5] == 0.0 {
        return out; // GDAL: "Cannot invert geotransform"; the reference raises.
    }
    let inv = [-gt[0] / gt[1], 1.0 / gt[1], 0.0, -gt[3] / gt[5], 0.0, 1.0 / gt[5]];

    // rasterio hands each polygon of a MultiPolygon to GDAL as its own shape, all burnt
    // with the same value: the result is their union. Inside one polygon all rings go
    // through one even-odd scanline fill.
    let mut px: Vec<f64> = Vec::new();
    let mut py: Vec<f64> = Vec::new();
    let mut parts: Vec<usize> = Vec::new();
    let mut ring: Vec<[f64; 2]> = Vec::new();
    for polygon in polygons {
        px.clear();
        py.clear();
        parts.clear();
        for r in polygon {
            // rasterio OGRGeomBuilder._buildLinearRing + OGRLinearRing::closeRings.
            ring.clear();
            ring.extend_from_slice(r);
            let n = ring.len();
            if n >= 2 && (ring[0][0] != ring[n - 1][0] || ring[0][1] != ring[n - 1][1]) {
                ring.push(ring[0]);
            }
            // GDALCollectRingsFromGeometry: empty rings are skipped, the others are stored
            // clockwise (orientation judged on the untransformed coordinates).
            let n = ring.len();
            if n == 0 {
                continue;
            }
            let clockwise = is_clockwise(&ring);
            for k in 0..n {
                let p = if clockwise { ring[k] } else { ring[n - 1 - k] };
                // GDALGenImgProjTransform: no source dataset (identity), then the inverse
                // geotransform of the destination. Points at +inf are left untouched.
                let (mut x, mut y) = (p[0], p[1]);
                if x != f64::INFINITY && y != f64::INFINITY {
                    let sx = 0.0 + x * 1.0 + y * 0.0;
                    let sy = 0.0 + x * 0.0 + y * 1.0;
                    x = inv[0] + sx * inv[1] + sy * inv[2];
                    y = inv[3] + sx * inv[4] + sy * inv[5];
                }
                px.push(x);
                py.push(y);
            }
            parts.push(n);
        }
        fill_polygon(w, h, &parts, &px, &py, &mut out);
    }
    out
}

/// rioxarray `XRasterBase.transform(recalc=True)`, in GDAL order
/// `[left, x_res, 0, top, 0, y_res]`: resolution from the first and last coordinate only,
/// origin half a cell before the first one. A raster with a single row or column makes
/// `resolution()` raise `OneDimensionalRaster`, which `transform()` swallows and answers
/// with the identity transform.
pub fn geotransform(lat: &[f64], lon: &[f64]) -> [f64; 6] {
    let (h, w) = (lat.len(), lon.len());
    if h == 1 || w == 1 {
        return [0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    }
    let rx = (lon[w - 1] - lon[0]) / (w - 1) as f64;
    let ry = (lat[h - 1] - lat[0]) / (h - 1) as f64;
    [lon[0] - rx / 2.0, rx, 0.0, lat[0] - ry / 2.0, 0.0, ry]
}

/// `OGRLineString::isClockwise` (ogr/ogrlinestring.cpp), on a closed ring.
fn is_clockwise(p: &[[f64; 2]]) -> bool {
    let n = p.len();
    if n < 2 {
        return true;
    }
    let mut fallback = false;

    // Lowest rightmost vertex, the closing point left out.
    let mut v = 0;
    for i in 1..n - 1 {
        if p[i][1] < p[v][1] || (p[i][1] == p[v][1] && p[i][0] > p[v][0]) {
            v = i;
            fallback = false;
        } else if p[i][1] == p[v][1] && p[i][0] == p[v][0] {
            fallback = true;
        }
    }

    const EPSILON: f64 = 1.0e-5;
    let near = |a: f64, b: f64| (a - b).abs() < EPSILON;

    let prev = if v == 0 { n - 2 } else { v - 1 };
    if near(p[prev][0], p[v][0]) && near(p[prev][1], p[v][1]) {
        fallback = true;
    }
    let dx0 = p[prev][0] - p[v][0];
    let dy0 = p[prev][1] - p[v][1];

    let next = if v + 1 >= n - 1 { 0 } else { v + 1 };
    if near(p[next][0], p[v][0]) && near(p[next][1], p[v][1]) {
        fallback = true;
    }
    let dx1 = p[next][0] - p[v][0];
    let dy1 = p[next][1] - p[v][1];

    let cross = dx1 * dy0 - dx0 * dy1;
    if !fallback {
        if cross > 0.0 {
            return false;
        } else if cross < 0.0 {
            return true;
        }
    }

    // Degenerate pivot: signed area by Green's formula, summed in this exact order.
    let mut sum = p[0][0] * (p[1][1] - p[n - 1][1]);
    for i in 1..n - 1 {
        sum += p[i][0] * (p[i + 1][1] - p[i - 1][1]);
    }
    sum += p[n - 1][0] * (p[0][1] - p[n - 2][1]);
    sum < 0.0
}

/// `GDALdllImageFilledPolygon` (alg/llrasterize.cpp) with `gvBurnScanline`
/// (alg/gdalrasterize.cpp), one swath covering the whole raster, burn value replace.
/// `px`, `py`: all rings of one polygon in pixel/line space; `parts`: points per ring.
fn fill_polygon(w: usize, h: usize, parts: &[usize], px: &[f64], py: &[f64], out: &mut [bool]) {
    if parts.is_empty() {
        return;
    }
    let n = px.len();
    let (xsize, ysize) = (w as i32, h as i32);

    let mut dminy = py[0];
    let mut dmaxy = py[0];
    for &y in &py[1..] {
        if y < dminy {
            dminy = y;
        } else if y > dmaxy {
            dmaxy = y;
        }
    }
    // static_cast<int>(std::max(0.0, dminy)), static_cast<int>(std::min<double>(dmaxy, ysize - 1)).
    // Rust's saturating cast and C's out-of-range cast differ only where no row is filled.
    let miny = (if 0.0 < dminy { dminy } else { 0.0 }) as i32;
    let last = (ysize - 1) as f64;
    let maxy = (if last < dmaxy { last } else { dmaxy }) as i32;
    let maxx = xsize - 1;

    let mut burn = |y: i32, mut x0: i32, mut x1: i32| {
        if x0 > x1 {
            return;
        }
        if x0 < 0 {
            x0 = 0;
        }
        if x1 >= xsize {
            x1 = xsize - 1;
        }
        let row = y as usize * w;
        for x in x0..=x1 {
            out[row + x as usize] = true;
        }
    };

    let mut ints: Vec<i32> = Vec::with_capacity(n);
    for y in miny..=maxy {
        let dy = y as f64 + 0.5; // centre height of the line
        let mut partoffset = 0;
        let mut part = 0;
        ints.clear();

        for i in 0..n {
            if i == partoffset + parts[part] {
                partoffset += parts[part];
                part += 1;
            }
            let (ind1, ind2) = if i == partoffset { (partoffset + parts[part] - 1, partoffset) } else { (i - 1, i) };

            let mut dy1 = py[ind1];
            let mut dy2 = py[ind2];
            if (dy1 < dy && dy2 < dy) || (dy1 > dy && dy2 > dy) {
                continue;
            }

            let (dx1, dx2);
            if dy1 < dy2 {
                dx1 = px[ind1];
                dx2 = px[ind2];
            } else if dy1 > dy2 {
                std::mem::swap(&mut dy1, &mut dy2);
                dx2 = px[ind1];
                dx1 = px[ind2];
            } else {
                // Horizontal edge exactly on the scanline: filled on its own, and only when
                // it runs towards smaller x in the (clockwise) ring order.
                if px[ind1] > px[ind2] {
                    let hx1 = (px[ind2] + 0.5).floor();
                    let hx2 = (px[ind1] + 0.5).floor();
                    if hx1 > maxx as f64 || hx2 <= 0.0 {
                        continue;
                    }
                    let x1 = (if hx1 < 0.0 { 0.0 } else { hx1 }) as i32;
                    let x2 = (if (xsize as f64) < hx2 { xsize as f64 } else { hx2 }) as i32;
                    burn(y, x1, x2 - 1);
                }
                continue;
            }

            if dy < dy2 && dy >= dy1 {
                let x = (dy - dy1) * (dx2 - dx1) / (dy2 - dy1) + dx1;
                // std::clamp(x, INT_MIN, INT_MAX)
                let x = if x < -2147483648.0 {
                    -2147483648.0
                } else if 2147483647.0 < x {
                    2147483647.0
                } else {
                    x
                };
                ints.push((x + 0.5).floor() as i32);
            }
        }

        ints.sort_unstable();
        let mut i = 0;
        while i + 1 < ints.len() {
            if ints[i] <= maxx && ints[i + 1] > 0 {
                burn(y, ints[i], ints[i + 1] - 1);
            }
            i += 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mask;

    fn take<'a>(rest: &mut &'a [u8], n: usize) -> &'a [u8] {
        let (head, tail) = rest.split_at(n);
        *rest = tail;
        head
    }

    fn count(rest: &mut &[u8]) -> usize {
        u32::from_le_bytes(take(rest, 4).try_into().unwrap()) as usize
    }

    fn floats(rest: &mut &[u8], n: usize) -> Vec<f64> {
        take(rest, 8 * n).chunks_exact(8).map(|b| f64::from_le_bytes(b.try_into().unwrap())).collect()
    }

    #[test]
    fn square_on_a_unit_grid() {
        let centres = [0.5, 1.5, 2.5, 3.5];
        let square = vec![vec![vec![[1.0, 1.0], [3.0, 1.0], [3.0, 3.0], [1.0, 3.0], [1.0, 1.0]]]];
        let kept: Vec<usize> = mask(&centres, &centres, &square).iter().enumerate().filter(|(_, k)| **k).map(|(i, _)| i).collect();
        assert_eq!(kept, [5, 6, 9, 10]);
    }

    /// Every case of `bench/roi_vectors.py` (masks made by the reference stack: rioxarray,
    /// rasterio, GDAL), pixel for pixel. Runs when SNOWMAPPY_ROI_VECTORS names the file.
    #[test]
    fn same_mask_as_the_reference() {
        let Ok(path) = std::env::var("SNOWMAPPY_ROI_VECTORS") else {
            eprintln!("skipped: set SNOWMAPPY_ROI_VECTORS to the file made by bench/roi_vectors.py");
            return;
        };
        let bytes = std::fs::read(&path).expect("the vectors file");
        let (mut rest, mut cases, mut pixels, mut kept) = (&bytes[..], 0, 0, 0);
        while !rest.is_empty() {
            let (h, w) = (count(&mut rest), count(&mut rest));
            let (lat, lon) = (floats(&mut rest, h), floats(&mut rest, w));
            let mut polygons = Vec::new();
            for _ in 0..count(&mut rest) {
                let mut rings = Vec::new();
                for _ in 0..count(&mut rest) {
                    let points = count(&mut rest);
                    rings.push(floats(&mut rest, 2 * points).chunks_exact(2).map(|p| [p[0], p[1]]).collect::<Vec<_>>());
                }
                polygons.push(rings);
            }
            let want = take(&mut rest, h * w);
            let got = mask(&lat, &lon, &polygons);
            let wrong = got.iter().zip(want).filter(|(g, e)| **g != (**e == 1)).count();
            assert_eq!(wrong, 0, "case {cases} ({h} x {w}): {wrong} pixels differ");
            cases += 1;
            pixels += h * w;
            kept += got.iter().filter(|k| **k).count();
        }
        eprintln!("{cases} cases, {pixels} pixels ({kept} kept), all equal");
    }
}

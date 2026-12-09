//! The GeoTIFF answers of `image:computePixels` for MODIS. Earth Engine compresses them
//! (deflate), which makes a tile of snow cover some 100 times smaller than the same tile as NPY:
//! downloads stop waiting on the connection. This reads what Earth Engine writes: one image of
//! 16-bit unsigned samples, the bands of a pixel together, in tiles or strips, deflate or
//! uncompressed, in either byte order.
use std::collections::HashMap;
use std::io::Read;

use snowmappy_core::Res;

pub struct Tiff {
    pub width: usize,
    pub height: usize,
    pub bands: usize,
    values: Vec<u16>, // rows in the order of the grid asked for, the bands of a pixel together
}

const CUT: &str = "Earth Engine's answer is cut short or damaged";

fn int(b: &[u8], big: bool, at: usize, n: usize) -> Res<u64> {
    let s = b.get(at..at + n).ok_or(CUT)?;
    Ok(s.iter().enumerate().fold(0, |v, (i, &x)| v | (x as u64) << (8 * if big { n - 1 - i } else { i })))
}

impl Tiff {
    pub fn parse(b: &[u8]) -> Res<Tiff> {
        let big = match b.get(..4) {
            Some(b"MM\0*") => true,
            Some(b"II*\0") => false,
            _ => return Err("Earth Engine's answer is not the image asked for".into()),
        };
        let ifd = int(b, big, 4, 4)? as usize;
        let mut tags: HashMap<u16, Vec<u64>> = HashMap::new();
        for k in 0..int(b, big, ifd, 2)? as usize {
            let e = ifd + 2 + 12 * k;
            let (tag, count) = (int(b, big, e, 2)? as u16, int(b, big, e + 4, 4)? as usize);
            let size = match int(b, big, e + 2, 2)? {
                3 => 2,
                4 => 4,
                _ => continue, // text, bytes and reals: none is read here
            };
            let at = if size * count <= 4 { e + 8 } else { int(b, big, e + 8, 4)? as usize };
            tags.insert(tag, (0..count).map(|i| int(b, big, at + size * i, size)).collect::<Res<_>>()?);
        }
        let one = |tag: u16, default: Option<u64>| -> Res<u64> {
            tags.get(&tag).and_then(|v| v.first().copied()).or(default).ok_or_else(|| format!("Earth Engine's image lacks TIFF tag {tag}").into())
        };
        let (width, height, bands) = (one(256, None)? as usize, one(257, None)? as usize, one(277, Some(1))? as usize);
        let all = |tag: u16, want: u64| tags.get(&tag).is_none_or(|v| v.iter().all(|&x| x == want));
        let compression = one(259, Some(1))?;
        if !all(258, 16) || !all(339, 1) || !all(284, 1) || !all(317, 1) || ![1, 8, 32946].contains(&compression) {
            return Err("Earth Engine answered with an image of another kind than the one asked for".into());
        }
        let tiled = tags.contains_key(&322);
        let (tw, th) = if tiled { (one(322, None)? as usize, one(323, None)? as usize) } else { (width, one(278, Some(height as u64))?.min(height as u64) as usize) };
        let (offsets, counts) = if tiled { (324, 325) } else { (273, 279) };
        let (offsets, counts) = (tags.get(&offsets).ok_or(CUT)?, tags.get(&counts).ok_or(CUT)?);
        let across = width.div_ceil(tw.max(1));
        if tw == 0 || th == 0 || offsets.len() != counts.len() || offsets.len() != across * height.div_ceil(th) {
            return Err(CUT.into());
        }
        let mut values = vec![0u16; width * height * bands];
        let mut chunk = Vec::new();
        for (k, (&o, &n)) in offsets.iter().zip(counts).enumerate() {
            let (y0, x0) = (k / across * th, k % across * tw);
            let rows = if tiled { th } else { th.min(height - y0) };
            let raw = b.get(o as usize..(o + n) as usize).ok_or(CUT)?;
            let need = tw * rows * bands * 2;
            chunk.clear();
            if compression == 1 {
                chunk.extend_from_slice(raw);
            } else {
                flate2::read::ZlibDecoder::new(raw).take(need as u64).read_to_end(&mut chunk).map_err(|_| CUT)?;
            }
            if chunk.len() < need {
                return Err(CUT.into());
            }
            for r in 0..rows.min(height - y0) {
                for c in 0..tw.min(width - x0) {
                    for band in 0..bands {
                        let at = 2 * ((r * tw + c) * bands + band);
                        let v = [chunk[at], chunk[at + 1]];
                        values[((y0 + r) * width + x0 + c) * bands + band] = if big { u16::from_be_bytes(v) } else { u16::from_le_bytes(v) };
                    }
                }
            }
        }
        Ok(Tiff { width, height, bands, values })
    }

    /// The value of `band` at pixel `i`, counted row after row.
    pub fn get(&self, band: usize, i: usize) -> u16 {
        self.values[i * self.bands + band]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real answer: 8 packed MODIS images over 437 x 256 pixels (2024-01-01 to 08), and the
    /// size, sum and FNV-style hash of the same request answered as NPY.
    #[test]
    fn reads_earth_engines_geotiff() {
        let t = Tiff::parse(include_bytes!("../tests/ee_tile.tif")).unwrap();
        assert_eq!((t.width, t.height, t.bands), (437, 256, 8));
        let (mut sum, mut hash) = (0u64, 0u64);
        for &v in &t.values {
            sum += v as u64;
            hash = hash.wrapping_mul(1099511628211) ^ v as u64;
        }
        assert_eq!((t.values.len(), sum, hash), (894976, 166835643, 9995771946076607337));
        assert!(Tiff::parse(&include_bytes!("../tests/ee_tile.tif")[..9000]).is_err());
        assert!(Tiff::parse(b"\x93NUMPY").is_err());
    }
}

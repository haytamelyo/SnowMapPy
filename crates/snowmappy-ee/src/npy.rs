//! The `NUMPY_NDARRAY` answer of `computePixels`: a `.npy` file holding a 2-D structured
//! array, one field per band, rows of the grid first (row 0 at the grid's origin).
use snowmappy_core::Res;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    I(usize),
    U(usize),
    F(usize),
}

pub struct Npy {
    pub height: usize,
    pub width: usize,
    fields: Vec<(Kind, usize)>, // type and offset inside a record
    record: usize,
    data: Vec<u8>,
}

impl Npy {
    pub fn parse(bytes: Vec<u8>) -> Res<Npy> {
        if bytes.len() < 10 || &bytes[..6] != b"\x93NUMPY" {
            return Err("Earth Engine did not answer with pixels (no .npy header)".into());
        }
        let (len, start) = match bytes[6] {
            1 => (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, 10),
            _ => (u32::from_le_bytes(bytes[8..12].try_into()?) as usize, 12),
        };
        let header = std::str::from_utf8(bytes.get(start..start + len).ok_or("truncated .npy header")?)?.to_owned();
        if header.contains("'fortran_order': True") {
            return Err("unexpected column-major pixels".into());
        }
        let after = |key: &str| header.split_once(key).map(|(_, rest)| rest.trim_start()).ok_or(format!("no {key} in the .npy header"));
        // shape: (h, w)
        let shape = after("'shape':")?;
        let dims: Vec<usize> = shape[1..shape.find(')').ok_or("bad shape")?].split(',').filter_map(|s| s.trim().parse().ok()).collect();
        let [height, width] = dims[..] else { return Err(format!("expected 2 dimensions, got {dims:?}").into()) };
        // descr: [('name', '<i4'), ...] or a single type
        let descr = after("'descr':")?;
        let types: Vec<&str> = if descr.starts_with('[') {
            descr[..descr.find(']').ok_or("bad descr")?].split('(').skip(1).map(|t| t.split(',').nth(1).unwrap_or("").trim().trim_matches(|c| c == '\'' || c == ')' || c == ' ')).collect()
        } else {
            vec![descr[1..].split('\'').next().unwrap_or("")]
        };
        let mut fields = Vec::new();
        let mut record = 0;
        for t in types {
            let size: usize = t[2..].parse().map_err(|_| format!("unsupported pixel type {t}"))?;
            if t.starts_with('>') {
                return Err(format!("big-endian pixel type {t}").into());
            }
            let kind = match &t[1..2] {
                "i" => Kind::I(size),
                "u" => Kind::U(size),
                "f" => Kind::F(size),
                _ => return Err(format!("unsupported pixel type {t}").into()),
            };
            fields.push((kind, record));
            record += size;
        }
        let data = bytes[start + len..].to_vec();
        if data.len() != record * height * width {
            return Err(format!("{} bytes of pixels for a {height} x {width} grid of {record}-byte records", data.len()).into());
        }
        Ok(Npy { height, width, fields, record, data })
    }

    pub fn bands(&self) -> usize {
        self.fields.len()
    }

    /// Band `band` of pixel `i` (row-major), converted as numpy's `astype(float32)`.
    pub fn f32(&self, band: usize, i: usize) -> f32 {
        self.at(band, i, |v| v as f32, |v| v as f32, |v| v as f32)
    }

    /// Band `band` of pixel `i`, converted as numpy's `astype(float64)`.
    pub fn f64(&self, band: usize, i: usize) -> f64 {
        self.at(band, i, |v| v as f64, |v| v as f64, |v| v)
    }

    fn at<T>(&self, band: usize, i: usize, int: impl Fn(i64) -> T, uint: impl Fn(u64) -> T, float: impl Fn(f64) -> T) -> T {
        let (kind, off) = self.fields[band];
        let b = &self.data[i * self.record + off..];
        match kind {
            Kind::I(1) => int(b[0] as i8 as i64),
            Kind::I(2) => int(i16::from_le_bytes([b[0], b[1]]) as i64),
            Kind::I(4) => int(i32::from_le_bytes(b[..4].try_into().unwrap()) as i64),
            Kind::I(_) => int(i64::from_le_bytes(b[..8].try_into().unwrap())),
            Kind::U(1) => uint(b[0] as u64),
            Kind::U(2) => uint(u16::from_le_bytes([b[0], b[1]]) as u64),
            Kind::U(4) => uint(u32::from_le_bytes(b[..4].try_into().unwrap()) as u64),
            Kind::U(_) => uint(u64::from_le_bytes(b[..8].try_into().unwrap())),
            // float32 to float32 is exact; to float64 too
            Kind::F(4) => float(f32::from_le_bytes(b[..4].try_into().unwrap()) as f64),
            Kind::F(_) => float(f64::from_le_bytes(b[..8].try_into().unwrap())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn npy(descr: &str, h: usize, w: usize, data: &[u8]) -> Vec<u8> {
        let mut header = format!("{{'descr': {descr}, 'fortran_order': False, 'shape': ({h}, {w}), }}");
        while (10 + header.len() + 1) % 64 != 0 {
            header.push(' ');
        }
        header.push('\n');
        let mut out = b"\x93NUMPY\x01\x00".to_vec();
        out.extend((header.len() as u16).to_le_bytes());
        out.extend(header.as_bytes());
        out.extend(data);
        out
    }

    #[test]
    fn structured_and_plain() {
        let mut data = Vec::new();
        for (v, c) in [(5i32, 200i32), (2147483647, 1)] {
            data.extend(v.to_le_bytes());
            data.extend(c.to_le_bytes());
        }
        let n = Npy::parse(npy("[('0_v', '<i4'), ('0_c', '<i4')]", 1, 2, &data)).unwrap();
        assert_eq!((n.height, n.width, n.bands()), (1, 2, 2));
        assert_eq!((n.f32(0, 0), n.f32(1, 0)), (5.0, 200.0));
        // the reference's mask test: float32(2147483647) == 2147483648
        assert_eq!(n.f32(0, 1), 2147483648.0);
        let n = Npy::parse(npy("[('x', '<f8')]", 1, 1, &1.5f64.to_le_bytes())).unwrap();
        assert_eq!(n.f64(0, 0), 1.5);
        assert!(Npy::parse(npy("[('x', '<f8')]", 2, 1, &1.5f64.to_le_bytes())).is_err());
    }
}

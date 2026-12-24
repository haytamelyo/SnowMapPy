//! The region of a run, read from a shapefile in any coordinate system and brought to WGS 84
//! longitude and latitude as the reference does (`proj.rs`).
//!
//! The reference reads the file with geopandas (GDAL) and uses it twice: every feature, written
//! as GeoJSON by GDAL, is sent to Earth Engine, whose bounds of them make the grid; the first
//! feature alone masks the pixels (`rio.clip`). Both are reproduced here.
use std::path::Path;

use serde_json::{Value, json};
use snowmappy_core::Res;

/// A polygon: rings, the outer one first, vertices `[lon, lat]`.
pub type Polygon = Vec<Vec<[f64; 2]>>;

pub struct Region {
    /// One entry per feature (shapefile record); a feature is one or more polygons.
    pub features: Vec<Vec<Polygon>>,
    pub name: String,
}

impl Region {
    pub fn read(path: &Path) -> Res<Region> {
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("shp")) {
            return Err(format!("{} is not a shapefile (.shp)", path.display()).into());
        }
        let bytes = std::fs::read(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("{} does not exist: it may have been moved or renamed", path.display()),
            _ => format!("{} cannot be read: {e}", path.display()),
        })?;
        let be = |at: usize| i32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        if bytes.len() < 100 || be(0) != 9994 {
            return Err(format!("{} is not a shapefile, or is damaged", path.display()).into());
        }
        let prj = std::fs::read(path.with_extension("prj")).map_err(|_| {
            format!("{} has no .prj file next to it, so its coordinate system is unknown: in QGIS, set the layer's CRS and export it again", path.display())
        })?;
        // a .prj is plain text, often in the system's code page; a byte order mark is dropped, as GDAL does
        let prj = String::from_utf8_lossy(prj.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&prj)).into_owned();
        // a coordinate system may name a grid file: one on another computer is not asked for (two
        // slashes of either kind lead there, or what Windows writes as \??\; JSON may write a slash
        // as \u002f or \u005c, which no file of a GIS does)
        let places = prj.replace('\\', "/").replace("://", "").to_lowercase();
        if ["//", "/?", "/u002f", "/u005c"].iter().any(|way| places.contains(way)) {
            return Err("the .prj file of the region names a file on another computer: in QGIS, set the CRS of the layer and export it again".into());
        }
        let mut features = Vec::new();
        let mut heights = Vec::new();
        let mut at = 100;
        while at + 8 <= bytes.len() {
            let len = be(at + 4) as usize * 2;
            let content = bytes.get(at + 8..at + 8 + len).ok_or("the shapefile is cut short: copy it again with its .shx and .dbf")?;
            at += 8 + len;
            let (polygons, z) = record(content, features.len() + 1)?;
            features.push(polygons);
            heights.extend(z);
        }
        if features.is_empty() {
            return Err("the shapefile holds no shape".into());
        }
        // to longitude and latitude, after the rings were sorted in the file's own system (as GDAL reads, then geopandas converts)
        let (mut x, mut y): (Vec<f64>, Vec<f64>) = features.iter().flatten().flatten().flatten().map(|p| (p[0], p[1])).unzip();
        let z = (heights.len() == x.len()).then_some(&mut heights[..]);
        if crate::proj::to_lon_lat(&prj, &mut x, &mut y, z)? {
            for (p, (x, y)) in features.iter_mut().flatten().flatten().flatten().zip(x.into_iter().zip(y)) {
                *p = [x, y];
            }
        }
        let within = |lon: f64| features.iter().flatten().flatten().flatten().all(|p| p[0].abs() <= lon && p[1].abs() <= 90.0);
        if !within(180.0) && within(360.0) {
            return Err("the region goes past the 180° line: longitudes run from -180 to 180. Make one region for each side of the line".into());
        }
        if !within(180.0) {
            return Err("the region's coordinates are not on the globe: its .prj file does not match its coordinates (in QGIS, check the layer's CRS)".into());
        }
        let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(Region { features, name })
    }

    /// What the mask is made from: the first feature's polygons.
    pub fn first(&self) -> &[Polygon] {
        &self.features[0]
    }

    /// The features as Earth Engine geometries, with the coordinates GDAL's GeoJSON writer
    /// gives them (15 digits after the point) and geodesic edges, as geemap sends them.
    pub fn ee_geometries(&self) -> Vec<Value> {
        let round = |v: f64| format!("{v:.15}").parse::<f64>().unwrap_or(v);
        let rings = |p: &Polygon| -> Value { json!(p.iter().map(|r| r.iter().map(|[x, y]| json!([round(*x), round(*y)])).collect::<Vec<_>>()).collect::<Vec<_>>()) };
        self.features
            .iter()
            .map(|f| match &f[..] {
                [one] => json!({"type": "Polygon", "coordinates": rings(one)}),
                many => json!({"type": "MultiPolygon", "coordinates": many.iter().map(rings).collect::<Vec<_>>()}),
            })
            .collect()
    }
}

/// One record: its polygons, and the heights of its points in a 3-D file (in the order of the
/// polygons' rings as returned).
fn record(c: &[u8], n: usize) -> Res<(Vec<Polygon>, Vec<f64>)> {
    let le_i = |at: usize| i32::from_le_bytes(c[at..at + 4].try_into().unwrap());
    let le_f = |at: usize| f64::from_le_bytes(c[at..at + 8].try_into().unwrap());
    if c.len() < 4 {
        return Err("a shape of the shapefile is cut short".into());
    }
    let (kind, empty) = (le_i(0), format!("shape {n} of the shapefile is empty: delete the empty features in QGIS and save it again"));
    match kind {
        5 | 15 | 25 => {}
        0 => return Err(empty.into()),
        1 | 11 | 21 | 8 | 18 | 28 => return Err("the shapefile holds points, not an area: choose the outline of the region (a polygon shapefile)".into()),
        3 | 13 | 23 => return Err("the shapefile holds lines, not an area: choose the outline of the region (a polygon shapefile)".into()),
        t => return Err(format!("the shapefile holds shapes of type {t}, not polygons").into()),
    }
    if c.len() < 44 {
        return Err("a shape of the shapefile is cut short".into());
    }
    let damaged = || format!("shape {n} of the shapefile is damaged");
    let count = |at: usize| usize::try_from(le_i(at)).map_err(|_| damaged());
    let (parts, points) = (count(36)?, count(40)?);
    if parts == 0 || points == 0 {
        return Err(empty.into());
    }
    let p0 = 44 + 4 * parts;
    let z0 = p0 + 16 * points + 16;
    if c.len() < p0 + 16 * points || (kind == 15 && c.len() < z0 + 8 * points) {
        return Err("a shape of the shapefile is cut short".into());
    }
    let z: Vec<f64> = if kind == 15 { (0..points).map(|i| le_f(z0 + 8 * i)).collect() } else { Vec::new() };
    let starts: Vec<usize> = (0..parts).map(|i| le_i(44 + 4 * i) as usize).chain([points]).collect();
    if starts.windows(2).any(|w| w[0] >= w[1]) {
        return Err(damaged().into());
    }
    let rings: Vec<Vec<[f64; 2]>> = starts.windows(2).map(|w| (w[0]..w[1]).map(|i| [le_f(p0 + 16 * i), le_f(p0 + 16 * i + 8)]).collect()).collect();
    // the heights follow the points; rings are regrouped below, so each ring carries its own
    let mut zs = z.into_iter();
    let ring_z: Vec<Vec<f64>> = rings.iter().map(|r| zs.by_ref().take(r.len()).collect()).collect();
    // GDAL's reading of a shapefile: clockwise rings are outer rings, the others holes of the
    // outer ring that holds them
    let clockwise = |r: &[[f64; 2]]| r.windows(2).map(|w| (w[1][0] - w[0][0]) * (w[1][1] + w[0][1])).sum::<f64>() > 0.0;
    let (outer, holes): (Vec<_>, Vec<_>) = rings.into_iter().zip(ring_z).partition(|(r, _)| clockwise(r));
    let (polygons, heights): (Vec<Polygon>, Vec<Vec<Vec<f64>>>) = if outer.is_empty() {
        holes.into_iter().map(|(r, z)| (vec![r], vec![z])).unzip()
    } else {
        let (mut polygons, mut heights): (Vec<Polygon>, Vec<Vec<Vec<f64>>>) = outer.into_iter().map(|(r, z)| (vec![r], vec![z])).unzip();
        for (hole, z) in holes {
            let k = polygons.iter().position(|p| inside(hole[0], &p[0])).unwrap_or(0);
            polygons[k].push(hole);
            heights[k].push(z);
        }
        (polygons, heights)
    };
    Ok((polygons, heights.into_iter().flatten().flatten().collect()))
}

fn inside([x, y]: [f64; 2], ring: &[[f64; 2]]) -> bool {
    let mut odd = false;
    for w in ring.windows(2) {
        let ([x1, y1], [x2, y2]) = (w[0], w[1]);
        if (y1 > y) != (y2 > y) && x < x1 + (y - y1) * (x2 - x1) / (y2 - y1) {
            odd = !odd;
        }
    }
    odd
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows offers the person's sign-in to a computer that is asked for a file.
    #[test]
    fn a_prj_never_asks_another_computer() {
        let dir = std::env::temp_dir().join(format!("snowprj-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut header = [0u8; 100];
        header[..4].copy_from_slice(&9994i32.to_be_bytes());
        std::fs::write(dir.join("a.shp"), header).unwrap();
        let grid = |place: &str| format!("+proj=longlat +ellps=intl +nadgrids={place} +type=crs");
        let extension = r#"GEOGCS["a",EXTENSION["PROJ4_GRIDS","//server/share/g.gsb"]]"#.to_owned();
        let json = |slashes: &str| format!(r#"{{"$schema": "https://proj.org/schemas/v0.7/projjson.schema.json", "value": "{slashes}server/share/g.gsb"}}"#);
        for prj in [json(r"\u002F\u002f"), json(r"\u005C\u005c"), grid(r"\\server\share\g.gsb"), grid(r"\??\UNC\server\share\g.gsb"), grid("@//server/share/g.gsb"), grid("a.gsb,//server/share/g.gsb"), grid(r"/\server/share/g.gsb"), extension] {
            std::fs::write(dir.join("a.prj"), &prj).unwrap();
            let said = Region::read(&dir.join("a.shp")).err().unwrap().to_string();
            assert!(said.contains("another computer"), "{prj}: {said}");
        }
        std::fs::write(dir.join("a.prj"), json("")).unwrap(); // an address that no file is read from
        let said = Region::read(&dir.join("a.shp")).err().unwrap().to_string();
        assert!(said.contains("holds no shape"), "{said}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

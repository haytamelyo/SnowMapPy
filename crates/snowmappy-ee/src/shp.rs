//! The region of a run, read from a shapefile in WGS 84 longitude and latitude.
//!
//! The reference reads the file with geopandas (GDAL) and uses it twice: every feature, written
//! as GeoJSON by GDAL, is sent to Earth Engine, whose bounds of them make the grid; the first
//! feature alone masks the pixels (`rio.clip`). Both are reproduced here. Other coordinate
//! systems would need PROJ, which this crate does not carry.
use std::path::Path;

use serde_json::{Value, json};
use snowmappy_core::Res;

/// A polygon: rings, the outer one first, vertices `[lon, lat]` as stored in the file.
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
        let prj = std::fs::read_to_string(path.with_extension("prj"))
            .map_err(|_| format!("{} has no .prj file next to it, so its coordinate system is unknown", path.display()))?;
        let wkt = prj.trim_start().to_ascii_uppercase();
        let wgs84 = wkt.starts_with("GEOGCS") && (wkt.contains("WGS_1984") || wkt.contains("WGS 84") || wkt.contains("WGS84"));
        if !wgs84 {
            return Err("the shapefile is not in WGS 84 longitude and latitude (EPSG:4326). This version of the app reads only those: \
                        save the region in EPSG:4326 (in QGIS: Export, Save Features As, CRS EPSG:4326) and choose that file."
                .into());
        }
        let bytes = std::fs::read(path)?;
        let be = |at: usize| i32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        if bytes.len() < 100 || be(0) != 9994 {
            return Err(format!("{} is not a readable shapefile", path.display()).into());
        }
        let mut features = Vec::new();
        let mut at = 100;
        while at + 8 <= bytes.len() {
            let len = be(at + 4) as usize * 2;
            let content = bytes.get(at + 8..at + 8 + len).ok_or("the shapefile is cut short")?;
            at += 8 + len;
            features.push(record(content)?);
        }
        if features.is_empty() {
            return Err("the shapefile holds no shape".into());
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

fn record(c: &[u8]) -> Res<Vec<Polygon>> {
    let le_i = |at: usize| i32::from_le_bytes(c[at..at + 4].try_into().unwrap());
    let le_f = |at: usize| f64::from_le_bytes(c[at..at + 8].try_into().unwrap());
    match le_i(0) {
        5 | 15 | 25 => {}
        0 => return Err("the shapefile has an empty shape".into()),
        t => return Err(format!("the shapefile holds shapes of type {t}, not polygons").into()),
    }
    let (parts, points) = (le_i(36) as usize, le_i(40) as usize);
    let p0 = 44 + 4 * parts;
    if c.len() < p0 + 16 * points {
        return Err("a shape of the shapefile is cut short".into());
    }
    let starts: Vec<usize> = (0..parts).map(|i| le_i(44 + 4 * i) as usize).chain([points]).collect();
    let rings: Vec<Vec<[f64; 2]>> = starts.windows(2).map(|w| (w[0]..w[1]).map(|i| [le_f(p0 + 16 * i), le_f(p0 + 16 * i + 8)]).collect()).collect();
    // GDAL's reading of a shapefile: clockwise rings are outer rings, the others holes of the
    // outer ring that holds them
    let clockwise = |r: &[[f64; 2]]| r.windows(2).map(|w| (w[1][0] - w[0][0]) * (w[1][1] + w[0][1])).sum::<f64>() > 0.0;
    let (outer, holes): (Vec<_>, Vec<_>) = rings.into_iter().partition(|r| clockwise(r));
    if outer.is_empty() {
        return Ok(holes.into_iter().map(|r| vec![r]).collect());
    }
    let mut polygons: Vec<Polygon> = outer.into_iter().map(|r| vec![r]).collect();
    for hole in holes {
        let k = polygons.iter().position(|p| inside(hole[0], &p[0])).unwrap_or(0);
        polygons[k].push(hole);
    }
    Ok(polygons)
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

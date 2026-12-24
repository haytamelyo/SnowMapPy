//! Output metadata: CF-1.13 and ACDD-1.3 attributes, checked by bench/check_metadata.py.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::kernels::{ELEVATION_THRESHOLD_M, INVALID_CLASSES, Method, Spatial};
use crate::store::Layout;
use crate::time;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const URL: &str = "https://github.com/haytamelyo/SnowMapPy";

// Attribution and data licence: the package's authors (pyproject.toml).
// The paper's full author list is in CITATION.cff and the `references` attribute.
const CREATOR_NAME: &str = "Haytam Elyoussfi, Hatim Bechri, Mostafa Bousbaa";
const CREATOR_EMAIL: &str = "haytam.elyoussfi@um6p.ma, hatim.bechri@uqtr.ca, mostafa.bousbaa@um6p.ma";
const INSTITUTION: &str = "Mohammed VI Polytechnic University (UM6P); Université du Québec à Trois-Rivières (UQTR)";
const DATA_LICENSE: &str = "CC-BY-4.0";

const WGS84_WKT: &str = r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST],AUTHORITY["EPSG","4326"]]"#;

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Method::Nearest => "nearest",
            Method::Linear => "linear",
            Method::Cubic => "cubic",
        }
    }
}

impl Spatial {
    pub fn name(self) -> &'static str {
        match self {
            Spatial::ElevationMean => "elevation_mean",
            Spatial::NeighborBased => "neighbor_based",
            Spatial::None => "none",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Run<'a> {
    pub method: Method,
    pub spatial: Spatial,
    pub aqua: bool,
    pub crs: &'a str,
    /// The description of a CRS other than EPSG:4326 (see `pipeline::Options::projection`).
    pub projection: Option<&'a Value>,
    pub roi_name: &'a str,
    /// The identity of the dataset, unless a new one is to be made up.
    pub id: Option<&'a str>,
    pub dtype: &'a str,
    pub layout: Layout,
    pub lat: &'a [f64],
    pub lon: &'a [f64],
    /// Pixels outside the ROI, row-major.
    pub outside: &'a [bool],
    /// Output days, epoch seconds.
    pub times: &'a [i64],
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

/// Cell size and outer edges (min, max) of the rows and of the columns of a grid. A single row or
/// column has the size of the other axis, for pixels are square; a single pixel of a grid in degrees
/// has the size Earth Engine gives a MODIS pixel (463.3 m, at 0.00001 degree a metre).
fn extents(lat: &[f64], lon: &[f64], projection: Option<&Value>) -> [(f64, f64, f64); 2] {
    let size = |c: &[f64]| (c.len() > 1).then(|| (c[c.len() - 1] - c[0]) / (c.len() - 1) as f64);
    let one = if projection.is_none() { 0.004633127165279167 } else { 0.0 };
    let square = size(lon).or(size(lat)).unwrap_or(one).abs();
    [(lat, -square), (lon, square)].map(|(c, alone)| {
        let step = size(c).unwrap_or(alone);
        let (a, b) = (c[0] - step / 2.0, c[c.len() - 1] + step / 2.0);
        (step, a.min(b), a.max(b))
    })
}

/// A new dataset identifier: a random UUID.
pub fn uuid4() -> String {
    use std::hash::{BuildHasher, Hasher};
    // RandomState is seeded from the OS; enough for a dataset identifier without an RNG crate.
    let r = || std::collections::hash_map::RandomState::new().build_hasher().finish();
    let (a, b) = (r(), r());
    format!("{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}", a >> 32, a >> 16 & 0xffff, a & 0xfff, b >> 48 & 0x3fff | 0x8000, b & 0xffff_ffff_ffff)
}

pub fn variable() -> Map<String, Value> {
    obj(json!({
        "long_name": "Gap-filled MODIS NDSI snow cover",
        "units": "1",
        "valid_range": [0.0, 100.0],
        "grid_mapping": "spatial_ref",
        "coordinates": "spatial_ref",
        "coverage_content_type": "physicalMeasurement",
        "comment": "NDSI x 100, MOD10A1/MYD10A1 NDSI_Snow_Cover convention: 0-100. Not a snow cover fraction.",
    }))
}

pub fn counter(long_name: &str) -> Map<String, Value> {
    obj(json!({"long_name": long_name, "units": "1", "coverage_content_type": "auxiliaryInformation"}))
}

/// Names of the two spatial dimensions: `y`, `x` in a projected CRS, else `lat`, `lon`.
pub fn yx(projection: Option<&Value>) -> [&'static str; 2] {
    match projection {
        Some(p) if p["y"]["standard_name"] == "projection_y_coordinate" => ["y", "x"],
        _ => ["lat", "lon"],
    }
}

/// Attributes of the y, x, time and grid-mapping variables.
pub fn coords(crs: &str, projection: Option<&Value>, lat: &[f64], lon: &[f64]) -> crate::Res<[Map<String, Value>; 4]> {
    let [(dy, y0, y1), (dx, x0, _)] = extents(lat, lon, projection);
    let top = if dy < 0.0 { y1 } else { y0 };
    let (y, x, mut grid) = match projection {
        Some(p) => {
            let part = |key: &str| p[key].as_object().cloned().ok_or(format!("projection of {crs}: {key} is missing"));
            if !(0..4).all(|i| p["bounds"][i].is_number()) {
                return Err(format!("projection of {crs}: bounds must be [west, south, east, north] in degrees").into());
            }
            (part("y")?, part("x")?, part("grid_mapping")?)
        }
        None if crs == "EPSG:4326" => (
            obj(json!({"standard_name": "latitude", "long_name": "latitude", "units": "degrees_north", "axis": "Y"})),
            obj(json!({"standard_name": "longitude", "long_name": "longitude", "units": "degrees_east", "axis": "X"})),
            obj(json!({
                "grid_mapping_name": "latitude_longitude", "crs_wkt": WGS84_WKT,
                "semi_major_axis": 6378137.0, "semi_minor_axis": 6356752.314245179, "inverse_flattening": 298.257223563,
                "reference_ellipsoid_name": "WGS 84", "longitude_of_prime_meridian": 0.0, "prime_meridian_name": "Greenwich",
                "geographic_crs_name": "WGS 84", "horizontal_datum_name": "World Geodetic System 1984",
            })),
        ),
        None => return Err(format!("CRS {crs}: the core describes EPSG:4326 by itself; for another CRS the caller passes its description (the Python package does)").into()),
    };
    // rioxarray style: the WKT under both names, and the pixel grid
    if let Some(wkt) = grid.get("crs_wkt").cloned() {
        grid.insert("spatial_ref".into(), wkt);
    }
    grid.insert("GeoTransform".into(), json!(format!("{x0} {dx} 0.0 {top} 0.0 {dy}")));
    Ok([y, x, obj(json!({"standard_name": "time", "long_name": "time", "axis": "T"})), grid])
}

pub fn global(r: &Run) -> Map<String, Value> {
    let [(dy, lat0, lat1), (dx, lon0, lon1)] = extents(r.lat, r.lon, r.projection);
    // bounds in degrees: the edges of the grid, or for another CRS what the caller transformed
    let [lon0, lat0, lon1, lat1] = match r.projection {
        Some(p) => std::array::from_fn(|i| p["bounds"][i].as_f64().unwrap_or(f64::NAN)),
        None => [lon0, lat0, lon1, lat1],
    };
    let [y_name, x_name] = yx(r.projection);
    let now = time::iso_datetime(time::now());
    let (first, last) = (r.times[0], r.times[r.times.len() - 1]);
    let mut roi = Sha256::new();
    roi.update((r.lat.len() as u64).to_le_bytes());
    roi.update((r.lon.len() as u64).to_le_bytes());
    roi.update(r.outside.iter().map(|&o| !o as u8).collect::<Vec<_>>());
    let roi_sha256: String = roi.finalize().iter().map(|b| format!("{b:02x}")).collect();
    // the input days: 3 before the first output day to 2 after the last. Terra ended among or before them?
    let ended = |day: i64| day.div_euclid(time::DAY) > time::TERRA_LAST;
    let both = "MODIS/061/MOD10A1, MODIS/061/MYD10A1 and USGS/SRTMGL1_003 via Google Earth Engine";
    let (sensors, source, platform) = match r.aqua {
        false => ("MODIS Terra (MOD10A1) only (no Aqua data for this period)", "MODIS/061/MOD10A1 and USGS/SRTMGL1_003 via Google Earth Engine", "Terra"),
        true if ended(first - 3 * time::DAY) => ("MODIS Aqua (MYD10A1) only (Terra ended on 2026-12-01)", "MODIS/061/MYD10A1 and USGS/SRTMGL1_003 via Google Earth Engine", "Aqua"),
        true if ended(last + 2 * time::DAY) => ("MODIS Terra (MOD10A1) and Aqua (MYD10A1), after 2026-12-01 from Aqua alone (Terra ended)", both, "Terra, Aqua"),
        true => ("MODIS Terra (MOD10A1) and Aqua (MYD10A1)", both, "Terra, Aqua"),
    };
    let config = json!({
        "interpolation_method": r.method.name(), "spatial_correction_method": r.spatial.name(),
        "output_dtype": r.dtype, "crs": r.crs, "roi_name": r.roi_name,
        "start_date": time::iso_date(first - 3 * time::DAY), "end_date": time::iso_date(last + 2 * time::DAY),
        "chunk_shape": r.layout.chunk, "zstd_level": r.layout.zstd_level,
    });
    // cell size in the units of the grid: degrees, or the units of a projected CRS
    let mut resolution = Map::new();
    resolution.insert(format!("geospatial_{y_name}_resolution"), json!(dy.abs()));
    resolution.insert(format!("geospatial_{x_name}_resolution"), json!(dx.abs()));
    if let (Some(p), "y") = (r.projection, y_name) {
        resolution.insert("geospatial_y_units".into(), p["y"]["units"].clone());
        resolution.insert("geospatial_x_units".into(), p["x"]["units"].clone());
    }
    let mut global = obj(json!({
        "Conventions": "CF-1.13, ACDD-1.3",
        "title": format!("SnowMapPy gap-filled daily MODIS NDSI snow cover: {}", r.roi_name),
        "summary": format!("Daily gap-filled NDSI snow cover (NDSI x 100) from {sensors}, produced by SnowMapPy: \
            Terra/Aqua merge, elevation-based spatial snow correction and temporal interpolation in a 6-day moving \
            window (3 days before, the current day, 2 days after)."),
        "keywords": "EARTH SCIENCE > CRYOSPHERE > SNOW/ICE > SNOW COVER, EARTH SCIENCE > TERRESTRIAL HYDROSPHERE > SNOW/ICE > SNOW COVER, MODIS, NDSI, gap-filling",
        "keywords_vocabulary": "GCMD Science Keywords",
        "id": r.id.map_or_else(uuid4, str::to_owned),
        "product_version": VERSION,
        "processing_level": "L3 gap-filled",
        "source": source,
        "platform": platform,
        "platform_vocabulary": "GCMD Platform Keywords",
        "instrument": "MODIS",
        "instrument_vocabulary": "GCMD Instrument Keywords",
        // Written from the run parameters, never from the command line or call arguments: those
        // can carry an Earth Engine project id and local paths.
        "history": format!(
            "{now} SnowMapPy {VERSION}: gap-fill interpolation_method={} spatial_correction_method={} output_dtype={} crs={}",
            r.method.name(), r.spatial.name(), r.dtype, r.crs
        ),
        "date_created": now,
        "creator_name": CREATOR_NAME,
        "creator_email": CREATOR_EMAIL,
        "creator_url": URL,
        "creator_type": "group",
        "institution": INSTITUTION,
        "acknowledgment": "MODIS snow cover data (MOD10A1, MYD10A1, Collection 6.1) are distributed by the NASA National Snow and Ice Data Center Distributed Active Archive Center (NSIDC DAAC); SRTM elevation by NASA/USGS. Data were accessed through Google Earth Engine.",
        "references": format!("SnowMapPy, SoftwareX 35, 103006 (2026), https://doi.org/10.1016/j.softx.2026.103006; EGU25-20632, https://doi.org/10.5194/egusphere-egu25-20632; MOD10A1 C6.1, https://doi.org/10.5067/MODIS/MOD10A1.061; MYD10A1 C6.1, https://doi.org/10.5067/MODIS/MYD10A1.061; SRTMGL1, https://doi.org/10.5067/MEaSUREs/SRTM/SRTMGL1.003; software, {URL}"),
        "license": DATA_LICENSE,
        "geospatial_bounds": format!("POLYGON (({lat0} {lon0}, {lat0} {lon1}, {lat1} {lon1}, {lat1} {lon0}, {lat0} {lon0}))"),
        "geospatial_bounds_crs": "EPSG:4326",
        "geospatial_lat_min": lat0, "geospatial_lat_max": lat1, "geospatial_lat_units": "degrees_north",
        "geospatial_lon_min": lon0, "geospatial_lon_max": lon1, "geospatial_lon_units": "degrees_east",
        "time_coverage_start": time::iso_datetime(first),
        "time_coverage_end": time::iso_datetime(last),
        "time_coverage_duration": format!("P{}D", r.times.len()),
        "time_coverage_resolution": "P1D",
        "snowmappy_version": VERSION,
        "snowmappy_interpolation_method": r.method.name(),
        "snowmappy_spatial_correction_method": r.spatial.name(),
        "snowmappy_window_days_before": 3,
        "snowmappy_window_days_after": 2,
        "snowmappy_elevation_threshold_m": ELEVATION_THRESHOLD_M,
        "snowmappy_invalid_class_values": INVALID_CLASSES.map(|c| c as i64),
        "snowmappy_invalid_class_meanings": "missing_data no_decision night inland_water ocean cloud detector_saturated",
        "snowmappy_merge_rule": "terra_first_aqua_fills_gaps",
        "snowmappy_aqua_available": r.aqua,
        "snowmappy_roi_name": r.roi_name,
        "snowmappy_roi_sha256": roi_sha256,
        "snowmappy_config": config.to_string(),
    }));
    global.append(&mut resolution);
    global
}

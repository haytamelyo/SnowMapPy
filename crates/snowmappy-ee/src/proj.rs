//! A region file in another coordinate system, converted to longitude and latitude the way the
//! reference does it: GDAL reads the `.prj` (pyogrio),
//! pyproj converts (geopandas `to_crs("EPSG:4326")`). Both are done here with PROJ itself, the
//! build the reference's pyproj ships (PROJ 9.5.1 from the pyproj 3.7.2 wheel, put in place by
//! `fetch_proj.py`), called in the same order with the same options, so the coordinates come out
//! with the same bits. Checked on every vertex of 20 different `.prj` files (210 000 vertices).
//!
//! PROJ is loaded when a file needs it, from `SNOWMAPPY_PROJ_DIR`, or a `proj` folder next to the
//! program or up to two folders above it (`target/proj` when developing).
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use libloading::Library;
use snowmappy_core::Res;

type Ctx = *mut c_void;
type Pj = *mut c_void;

const PJ_FWD: c_int = 1;
const PJ_WKT2_2019: c_int = 2;
const PJ_WKT1_GDAL: c_int = 4;
const PJ_COMP_EQUIVALENT: c_int = 1;
/// Said of a region file whose system PROJ has no way out of: pyproj refuses it as well.
const NO_WAY: &str = "the region file's coordinate system cannot be converted to longitude and latitude, as a local one without a place on Earth: in QGIS, set the CRS of the layer and export it again";
/// pyproj's `radians(1.)` and `degrees(1.)` (base.pxi).
const DG2RAD: f64 = std::f64::consts::PI / 180.0;
const RAD2DG: f64 = 180.0 / std::f64::consts::PI;

struct Api {
    _lib: Library,
    context_create: unsafe extern "C" fn() -> Ctx,
    context_destroy: unsafe extern "C" fn(Ctx) -> Ctx,
    set_search_paths: unsafe extern "C" fn(Ctx, c_int, *const *const c_char),
    set_enable_network: unsafe extern "C" fn(Ctx, c_int) -> c_int,
    create: unsafe extern "C" fn(Ctx, *const c_char) -> Pj,
    destroy: unsafe extern "C" fn(Pj) -> Pj,
    identify: unsafe extern "C" fn(Ctx, Pj, *const c_char, *const *const c_char, *mut *mut c_int) -> *mut c_void,
    list_count: unsafe extern "C" fn(*const c_void) -> c_int,
    list_get: unsafe extern "C" fn(Ctx, *const c_void, c_int) -> Pj,
    list_destroy: unsafe extern "C" fn(*mut c_void),
    int_list_destroy: unsafe extern "C" fn(*mut c_int),
    id_auth: unsafe extern "C" fn(Pj, c_int) -> *const c_char,
    id_code: unsafe extern "C" fn(Pj, c_int) -> *const c_char,
    as_wkt: unsafe extern "C" fn(Ctx, Pj, c_int, *const *const c_char) -> *const c_char,
    equivalent: unsafe extern "C" fn(Ctx, Pj, Pj, c_int) -> c_int,
    crs_to_crs: unsafe extern "C" fn(Ctx, Pj, Pj, *mut c_void, *const *const c_char) -> Pj,
    normalize: unsafe extern "C" fn(Ctx, Pj) -> Pj,
    angular_input: unsafe extern "C" fn(Pj, c_int) -> c_int,
    angular_output: unsafe extern "C" fn(Pj, c_int) -> c_int,
    #[allow(clippy::type_complexity)]
    trans_generic: unsafe extern "C" fn(Pj, c_int, *mut f64, usize, usize, *mut f64, usize, usize, *mut f64, usize, usize, *mut f64, usize, usize) -> usize,
    errno: unsafe extern "C" fn(Pj) -> c_int,
    errno_reset: unsafe extern "C" fn(Pj) -> c_int,
    context_errno: unsafe extern "C" fn(Ctx) -> c_int,
    errno_string: unsafe extern "C" fn(Ctx, c_int) -> *const c_char,
}

/// Where PROJ's libraries and data (proj.db and grids) are: `proj/bin` and `proj/share` next to
/// the program, for a program that ships them; or, for the Python package, those its pyproj uses,
/// found from the site-packages folder SNOWMAPPY_PROJ_DIR `named`: a wheel's own (`pyproj.libs`,
/// `pyproj/proj_dir/share/proj`), or the conda environment's.
fn folder(named: Option<PathBuf>) -> Option<(PathBuf, PathBuf)> {
    let exe = std::env::current_exe().ok()?;
    let own = |d: &Path| (d.join("bin"), d.join("share"));
    let named = named.iter().flat_map(|d| {
        let wheel = d.join("pyproj").join("proj_dir").join("share").join("proj");
        // conda: ENV/Lib/site-packages on Windows, ENV/lib/python3.x/site-packages elsewhere
        let up = |n| d.ancestors().nth(n).unwrap_or(d);
        let library = up(2).join("Library");
        [
            own(d),
            (d.join("pyproj.libs"), wheel.clone()),
            (d.join("pyproj").join(".dylibs"), wheel),
            (library.join("bin"), library.join("share").join("proj")),
            (up(2).to_path_buf(), up(3).join("share").join("proj")),
        ]
    });
    named.chain(exe.ancestors().skip(1).take(3).map(|d| own(&d.join("proj")))).find(|(libs, share)| libs.is_dir() && share.join("proj.db").is_file())
}

/// pyproj's Linux wheel does not say that the libraries PROJ needs sit next to it. One that is
/// loaded already is found by its name: load them first, each once those it needs are.
#[cfg(target_os = "linux")]
fn neighbours(bin: &Path, proj: &Path) -> Vec<Library> {
    let mut left: Vec<PathBuf> = std::fs::read_dir(bin).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p != proj).collect();
    let mut loaded = Vec::new();
    loop {
        let before = left.len();
        left.retain(|p| unsafe { Library::new(p) }.map(|lib| loaded.push(lib)).is_err());
        if left.len() == before {
            return loaded;
        }
    }
}

fn load(bin: &Path) -> Res<Api> {
    let dll = std::fs::read_dir(bin)?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            let n = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            (n.starts_with("proj_9") && n.ends_with(".dll")) || ((n.starts_with("libproj.") || n.starts_with("libproj-")) && (n.contains(".so") || n.ends_with(".dylib")))
        })
        .ok_or("the PROJ library is missing from the program's folder")?;
    // its own dependencies sit next to it
    #[cfg(target_os = "linux")]
    let _needed = if bin.ends_with("pyproj.libs") { neighbours(bin, &dll) } else { Vec::new() };
    #[cfg(windows)]
    let lib: Library = unsafe { libloading::os::windows::Library::load_with_flags(&dll, libloading::os::windows::LOAD_WITH_ALTERED_SEARCH_PATH)?.into() };
    #[cfg(not(windows))]
    let lib = unsafe { Library::new(&dll)? };
    macro_rules! f {
        ($name:literal) => {
            unsafe { *lib.get(concat!($name, "\0").as_bytes())? }
        };
    }
    Ok(Api {
        context_create: f!("proj_context_create"),
        context_destroy: f!("proj_context_destroy"),
        set_search_paths: f!("proj_context_set_search_paths"),
        set_enable_network: f!("proj_context_set_enable_network"),
        create: f!("proj_create"),
        destroy: f!("proj_destroy"),
        identify: f!("proj_identify"),
        list_count: f!("proj_list_get_count"),
        list_get: f!("proj_list_get"),
        list_destroy: f!("proj_list_destroy"),
        int_list_destroy: f!("proj_int_list_destroy"),
        id_auth: f!("proj_get_id_auth_name"),
        id_code: f!("proj_get_id_code"),
        as_wkt: f!("proj_as_wkt"),
        equivalent: f!("proj_is_equivalent_to_with_ctx"),
        crs_to_crs: f!("proj_create_crs_to_crs_from_pj"),
        normalize: f!("proj_normalize_for_visualization"),
        angular_input: f!("proj_angular_input"),
        angular_output: f!("proj_angular_output"),
        trans_generic: f!("proj_trans_generic"),
        errno: f!("proj_errno"),
        errno_reset: f!("proj_errno_reset"),
        context_errno: f!("proj_context_errno"),
        errno_string: f!("proj_context_errno_string"),
        _lib: lib,
    })
}

/// One PROJ context and the objects made in it, all released at the end.
struct Session<'a> {
    api: &'a Api,
    ctx: Ctx,
    made: Vec<Pj>,
}

impl<'a> Session<'a> {
    fn new(api: &'a Api, data: &Path) -> Res<Self> {
        let ctx = unsafe { (api.context_create)() };
        if ctx.is_null() {
            return Err("PROJ could not start".into());
        }
        let path = CString::new(data.to_string_lossy().as_bytes())?;
        unsafe { (api.set_search_paths)(ctx, 1, [path.as_ptr()].as_ptr()) };
        // PROJ_NETWORK=ON, as conda sets it, would let PROJ fetch the grids a region file names, from
        // any address. Without: nobody is asked, and a region has the same pixels on every computer
        unsafe { (api.set_enable_network)(ctx, 0) };
        Ok(Session { api, ctx, made: Vec::new() })
    }
    fn keep(&mut self, pj: Pj, what: &str) -> Res<Pj> {
        if pj.is_null() {
            // null when PROJ gives no reason, as for a local system
            let why = unsafe { (self.api.errno_string)(self.ctx, (self.api.context_errno)(self.ctx)) };
            let why = (!why.is_null()).then(|| unsafe { CStr::from_ptr(why) }.to_string_lossy());
            return Err(why.map_or(what.to_owned(), |why| format!("{what} ({why})")).into());
        }
        self.made.push(pj);
        Ok(pj)
    }
    fn create(&mut self, definition: &str) -> Res<Pj> {
        let text = CString::new(definition)?;
        let pj = unsafe { (self.api.create)(self.ctx, text.as_ptr()) };
        self.keep(pj, "PROJ cannot make a coordinate system")
    }
    fn wkt(&self, pj: Pj, version: c_int) -> Option<String> {
        let options = [c"MULTILINE=NO".as_ptr(), c"OUTPUT_AXIS=AUTO".as_ptr(), null()];
        let text = unsafe { (self.api.as_wkt)(self.ctx, pj, version, options.as_ptr()) };
        (!text.is_null()).then(|| unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned())
    }

    /// The CRS string pyogrio gives geopandas for this `.prj`: GDAL's shapefile driver imports
    /// it, keeps the one match of 90 % or more (or the one EPSG match of 90 % or more), and
    /// pyogrio answers `EPSG:code`, or else the WKT 1 (WKT 2 when WKT 1 cannot hold it).
    fn as_gdal_reads(&mut self, prj: &str) -> Res<String> {
        let crs = self.create(prj.trim()).map_err(|e| format!("the coordinate system of the region file cannot be read, its .prj file is empty or damaged: in QGIS, set the CRS of the layer and export it again. {e}"))?;
        let mut matches = Vec::new(); // (authority, code, confidence)
        unsafe {
            let mut confidence: *mut c_int = null_mut();
            let list = (self.api.identify)(self.ctx, crs, null(), null(), &mut confidence);
            if !list.is_null() {
                for i in 0..(self.api.list_count)(list) {
                    let pj = (self.api.list_get)(self.ctx, list, i);
                    let (auth, code) = ((self.api.id_auth)(pj, 0), (self.api.id_code)(pj, 0));
                    if !auth.is_null() && !code.is_null() && !confidence.is_null() {
                        matches.push((CStr::from_ptr(auth).to_string_lossy().into_owned(), CStr::from_ptr(code).to_string_lossy().into_owned(), *confidence.add(i as usize)));
                    }
                    (self.api.destroy)(pj);
                }
                (self.api.list_destroy)(list);
            }
            if !confidence.is_null() {
                (self.api.int_list_destroy)(confidence);
            }
        }
        let epsg: Vec<_> = matches.iter().filter(|m| m.2 >= 90 && m.0 == "EPSG").collect();
        let best = if matches.len() == 1 && matches[0].2 >= 90 { Some(&matches[0]) } else if epsg.len() == 1 { Some(epsg[0]) } else { None };
        let crs = match best {
            Some((auth, code, _)) if auth == "EPSG" => return Ok(format!("EPSG:{code}")),
            Some((auth, code, _)) => self.create(&format!("{auth}:{code}"))?,
            None => crs,
        };
        self.wkt(crs, PJ_WKT1_GDAL).or_else(|| self.wkt(crs, PJ_WKT2_2019)).ok_or_else(|| "the coordinate system of the region file cannot be written out".into())
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        unsafe {
            for pj in self.made.drain(..) {
                (self.api.destroy)(pj);
            }
            (self.api.context_destroy)(self.ctx);
        }
    }
}

/// Converts the points of a region file to longitude and latitude in place, as the reference
/// does: nothing when its system is already equivalent to EPSG:4326. `z` holds the heights of a
/// 3-D file (they take part in datum shifts, as in geopandas); it is changed too. Returns
/// whether anything was converted.
pub fn to_lon_lat(prj: &str, x: &mut [f64], y: &mut [f64], z: Option<&mut [f64]>) -> Res<bool> {
    // the WGS 84 that ArcGIS and QGIS write, by far the most common: GDAL reads it as EPSG:4326,
    // so the reference converts nothing, and PROJ is not needed
    const ESRI_WGS84: &str = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]"#;
    if prj.trim() == ESRI_WGS84 {
        return Ok(false);
    }
    static API: std::sync::OnceLock<Result<(Api, PathBuf), String>> = std::sync::OnceLock::new();
    let loaded = API.get_or_init(|| {
        let (bin, share) = folder(std::env::var_os("SNOWMAPPY_PROJ_DIR").map(PathBuf::from)).ok_or("PROJ (proj.db) was found neither next to the program nor in SNOWMAPPY_PROJ_DIR: reinstall SnowMapPy (the Python package takes PROJ from pyproj, installed with pip or conda)")?;
        load(&bin).map(|api| (api, share)).map_err(|e| format!("PROJ cannot be loaded: {e}"))
    });
    let (api, share) = loaded.as_ref().map_err(|e| e.clone())?;
    let mut s = Session::new(api, share)?;
    let source_text = s.as_gdal_reads(prj)?;
    let source = s.create(&source_text)?;
    let target = s.create("EPSG:4326")?;
    if unsafe { (api.equivalent)(s.ctx, source, target, PJ_COMP_EQUIVALENT) } == 1 {
        return Ok(false);
    }
    let empty: [*const c_char; 6] = [null(); 6];
    let op = unsafe { (api.crs_to_crs)(s.ctx, source, target, null_mut(), empty.as_ptr()) };
    let op = s.keep(op, NO_WAY)?;
    let op = unsafe { (api.normalize)(s.ctx, op) };
    let op = s.keep(op, NO_WAY)?;
    let n = x.len();
    let (zp, zn) = match z {
        Some(z) => (z.as_mut_ptr(), n),
        None => (null_mut(), 0),
    };
    let d = std::mem::size_of::<f64>();
    unsafe {
        if (api.angular_input)(op, PJ_FWD) != 0 {
            x.iter_mut().chain(y.iter_mut()).for_each(|v| *v *= DG2RAD);
        }
        (api.errno_reset)(op);
        (api.trans_generic)(op, PJ_FWD, x.as_mut_ptr(), d, n, y.as_mut_ptr(), d, n, zp, d, zn, null_mut(), d, 0);
        let _ = (api.errno)(op); // as geopandas: points that cannot be converted become inf
        if (api.angular_output)(op, PJ_FWD) != 0 {
            x.iter_mut().chain(y.iter_mut()).for_each(|v| *v *= RAD2DG);
        }
    }
    if x.iter().chain(y.iter()).any(|v| !v.is_finite()) {
        return Err("some points of the region file cannot be placed on the globe: check that its .prj file matches its coordinates".into());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From its site-packages folder, however pyproj was installed.
    #[test]
    fn finds_the_proj_of_pyproj() {
        let top = std::env::temp_dir().join(format!("snowproj-{}", std::process::id()));
        for (how, site, libs, share) in [
            ("wheel", "Lib/site-packages", "Lib/site-packages/pyproj.libs", "Lib/site-packages/pyproj/proj_dir/share/proj"),
            ("wheel-mac", "lib/python3.12/site-packages", "lib/python3.12/site-packages/pyproj/.dylibs", "lib/python3.12/site-packages/pyproj/proj_dir/share/proj"),
            ("conda-windows", "Lib/site-packages", "Library/bin", "Library/share/proj"),
            ("conda", "lib/python3.12/site-packages", "lib", "share/proj"),
        ] {
            let env = top.join(how);
            for d in [site, libs, share] {
                std::fs::create_dir_all(env.join(d)).unwrap();
            }
            std::fs::write(env.join(share).join("proj.db"), "").unwrap();
            assert_eq!(folder(Some(env.join(site))), Some((env.join(libs), env.join(share))), "{how}");
        }
        std::fs::remove_dir_all(top).unwrap();
    }
}

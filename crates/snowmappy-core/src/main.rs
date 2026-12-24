//! Development CLI of the core: runs the pipeline on cached raw stores (no network).
//!   snowmappy-core run --from-fixture <dir> --out <dir> [--method nearest|linear|cubic]
//!       [--spatial old|new|none] [--threads N] [--dtype float16|float32|float64]
//!       [--chunk T,Y,X] [--zstd LEVEL] [--time-last] [--name out] [--timings]
//!       [--resume] [--stop-after DAYS]   (stop once DAYS output days are stored: for tests)
//!       [--checkpoint-seconds S]         (force the output state to disk at most every S seconds; default 1)

use std::path::PathBuf;

use snowmappy_core::kernels::{Method, Spatial};
use snowmappy_core::pipeline::{Options, Progress, run_cached};
use snowmappy_core::store::Layout;

fn triple(s: &str) -> Result<[usize; 3], String> {
    let v: Vec<usize> = s.split(',').map(|p| p.parse().map_err(|_| format!("bad triple {s:?}"))).collect::<Result<_, _>>()?;
    v.try_into().map_err(|_| format!("bad triple {s:?}"))
}

fn main() -> snowmappy_core::Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let get = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str);
    if args.first().map(String::as_str) != Some("run") {
        return Err("usage: snowmappy-core run --from-fixture <dir> --out <dir> [options]".into());
    }
    let input = PathBuf::from(get("--from-fixture").ok_or("--from-fixture is required")?);
    let out = PathBuf::from(get("--out").ok_or("--out is required")?);
    let method = match get("--method").unwrap_or("nearest") {
        "nearest" => Method::Nearest,
        "linear" => Method::Linear,
        "cubic" => Method::Cubic,
        m => return Err(format!("unknown method {m:?}").into()),
    };
    let spatial = match get("--spatial").unwrap_or("old") {
        "old" | "elevation_mean" => Spatial::ElevationMean,
        "new" | "neighbor_based" => Spatial::NeighborBased,
        "none" => Spatial::None,
        s => return Err(format!("unknown spatial correction {s:?}").into()),
    };
    let fixture: serde_json::Value = std::fs::read_to_string(input.join("fixture.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let roi_name = input.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stop_after: Option<usize> = get("--stop-after").map(str::parse).transpose()?;
    let go_on = |p: Progress| stop_after.is_none_or(|days| p.written < days);
    let opt = Options {
        method,
        spatial,
        threads: get("--threads").map(str::parse).transpose()?.unwrap_or(0),
        layout: Layout {
            chunk: triple(get("--chunk").unwrap_or("32,64,64"))?,
            zstd_level: get("--zstd").map(str::parse).transpose()?.unwrap_or(15),
            time_last: args.iter().any(|a| a == "--time-last"),
            grow: false,
        },
        crs: fixture["crs"].as_str().unwrap_or("EPSG:4326"),
        projection: None,
        roi_name: &roi_name,
        id: None,
        var_name: snowmappy_core::store::VAR,
        counters_csv: true,
        resume: args.iter().any(|a| a == "--resume"),
        checkpoint: std::time::Duration::from_secs_f64(get("--checkpoint-seconds").map(str::parse).transpose()?.unwrap_or(1.0)),
        progress: Some(&go_on),
    };
    let name = get("--name").unwrap_or("out");
    let spent = match get("--dtype").unwrap_or("float16") {
        "float16" => run_cached::<half::f16>(&input, &out, name, &opt),
        "float32" => run_cached::<f32>(&input, &out, name, &opt),
        "float64" => run_cached::<f64>(&input, &out, name, &opt),
        "uint8" => run_cached::<u8>(&input, &out, name, &opt),
        d => Err(format!("output dtype must be float16, float32, float64 or uint8, got {d:?}").into()),
    }?;
    if args.iter().any(|a| a == "--timings") {
        eprintln!("{spent:.3?}");
    }
    Ok(())
}

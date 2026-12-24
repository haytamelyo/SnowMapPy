//! Development tool for the reprojection gate (`bench/region_gate.py`): reads JSON lines
//! `{"prj": ..., "x": [...], "y": [...], "z": [...]?}` and writes back `{"x", "y", "z", "converted"}`
//! after `proj::to_lon_lat`, or `{"error": ...}`. Numbers travel as their 64-bit patterns.
use std::io::BufRead;

use serde_json::{Value, json};

fn bits(v: &Value) -> Vec<f64> {
    v.as_array().map(|a| a.iter().map(|b| f64::from_bits(b.as_u64().unwrap())).collect()).unwrap_or_default()
}

fn main() {
    for line in std::io::stdin().lock().lines() {
        let job: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let (mut x, mut y, mut z) = (bits(&job["x"]), bits(&job["y"]), bits(&job["z"]));
        let has_z = !z.is_empty();
        let answer = match snowmappy_ee::proj::to_lon_lat(job["prj"].as_str().unwrap(), &mut x, &mut y, has_z.then_some(&mut z[..])) {
            Ok(converted) => {
                let out = |v: &[f64]| v.iter().map(|f| f.to_bits()).collect::<Vec<u64>>();
                json!({"converted": converted, "x": out(&x), "y": out(&y), "z": out(&z)})
            }
            Err(e) => json!({"error": e.to_string()}),
        };
        println!("{answer}");
    }
}

//! Development tool: times a real download (no compute): opening (region, dates, grid,
//! coordinates, DEM), then each window of days. `probe SHAPEFILE START END`
use std::time::Instant;

use snowmappy_core::pipeline::Source;
use snowmappy_ee::source::{Ask, Earth};

fn main() -> snowmappy_core::Res<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let t = Instant::now();
    let ask = Ask { shapefile: std::path::Path::new(&a[0]), start: &a[1], end: &a[2] };
    let earth = Earth::open(&ask, snowmappy_ee::connect()?)?;
    let (nx, ny) = (earth.lon().len(), earth.lat().len());
    println!("open {:.1} s: {nx} x {ny} pixels, {} Terra images, window {}", t.elapsed().as_secs_f64(), earth.terra_times().len(), earth.window());
    let pool = rayon::ThreadPoolBuilder::new().build()?;
    let outside = vec![false; nx * ny];
    let (first, last) = earth.days();
    let mut day = first;
    while day <= last {
        let t1 = Instant::now();
        let n = earth.window().min((last - day + 1) as usize);
        let mut frames = vec![vec![f64::NAN; nx * ny]; n];
        earth.fill(day, &mut frames, &outside, &pool)?;
        println!("window from day {day}: {n} days in {:.1} s (total {:.1} s)", t1.elapsed().as_secs_f64(), t.elapsed().as_secs_f64());
        day += n as i64;
    }
    Ok(())
}

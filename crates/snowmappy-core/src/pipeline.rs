//! The streaming pipeline: ingest (mask + merge, once per day) -> ring of merged days ->
//! one compute task per output day -> block writer. Memory holds the ring, the frames in
//! flight and one output block, whatever the length of the series.

use std::{collections::VecDeque, io::Write, path::Path, sync::mpsc};

use rayon::prelude::*;
use zarrs::array::data_type;

use crate::kernels::{self, Counts, Method, Spatial};
use crate::store::{Layout, Out, Sensor, Writer, read_dem};
use crate::time::{self, DAY};
use crate::{Res, meta};

pub struct Options<'a> {
    pub method: Method,
    pub spatial: Spatial,
    /// Compute threads; 0 = all cores.
    pub threads: usize,
    pub layout: Layout,
    pub crs: &'a str,
    pub roi_name: &'a str,
    pub command: &'a str,
    pub counters_csv: bool,
}

/// Run from cached raw stores (`MOD.zarr`, `MOD_class.zarr`, optional `MYD.zarr` and
/// `MYD_class.zarr`, `DEM.zarr` in `input`) into `<out_dir>/<name>.zarr`.
pub fn run_cached<T: Out>(input: &Path, out_dir: &Path, name: &str, opt: &Options) -> Res<()> {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(opt.threads).build()?;
    let threads = pool.current_num_threads();
    let mut terra = Sensor::open(&input.join("MOD.zarr"), &input.join("MOD_class.zarr"))?;
    let mut aqua = match input.join("MYD.zarr").exists() {
        true => Some(Sensor::open(&input.join("MYD.zarr"), &input.join("MYD_class.zarr"))?),
        false => None,
    };
    let (lat, lon) = (terra.lat.clone(), terra.lon.clone());
    let (ny, nx) = (lat.len(), lon.len());
    let npx = ny * nx;
    let dem = read_dem(&input.join("DEM.zarr"))?;
    if dem.len() != npx || aqua.as_ref().is_some_and(|a| (a.lat.len(), a.lon.len()) != (ny, nx)) {
        return Err("Terra, Aqua and the DEM are on different grids".into());
    }
    let outside: Vec<bool> = dem.iter().map(|z| z.is_nan()).collect();

    // The daily series of the reference runs from the first to the last Terra image; the first
    // 3 and last 2 days are window padding. Days are matched by calendar date.
    let (t0, day0) = (terra.secs[0], terra.secs[0].div_euclid(DAY));
    let n_in = ((terra.secs[terra.secs.len() - 1] - t0) / DAY + 1) as usize;
    if n_in < 6 {
        return Err(format!("need at least 6 days of input, got {n_in}").into());
    }
    let n_out = n_in - 5;
    let times: Vec<i64> = (0..n_out as i64).map(|o| t0 + (o + 3) * DAY).collect();

    std::fs::create_dir_all(out_dir)?;
    let run = meta::Run {
        method: opt.method,
        spatial: opt.spatial,
        aqua: aqua.is_some(),
        crs: opt.crs,
        roi_name: opt.roi_name,
        command: opt.command,
        dtype: T::NAME,
        layout: opt.layout,
        lat: &lat,
        lon: &lon,
        outside: &outside,
        times: &times,
    };
    let writer = Writer::create::<T>(
        &out_dir.join(format!("{name}.zarr")),
        ["lat", "lon"],
        (&lat, &lon),
        &times,
        opt.layout,
        meta::variable(),
        meta::coords(opt.crs, &lat, &lon)?,
    )?;

    let block_days = (opt.layout.chunk[0] * opt.layout.shard[0]).clamp(1, n_out);
    let mut block = vec![T::NAN; block_days * npx];
    let mut counts = vec![Counts::default(); n_out];
    let (tx, rx) = mpsc::sync_channel::<Res<Vec<f64>>>(threads);
    std::thread::scope(|s| -> Res<()> {
        // Ingest: merged days in date order. Only the bursts of parallel work enter the pool, so
        // a blocked channel never holds a pool thread.
        let (pool, outside) = (&pool, &outside);
        s.spawn(move || {
            for day in day0..day0 + n_in as i64 {
                let frame = pool.install(|| -> Res<Vec<f64>> {
                    let mut frame = terra.take(day, outside)?.unwrap_or_else(|| vec![f64::NAN; npx]);
                    if let Some(a) = aqua.as_mut().map(|a| a.take(day, outside)).transpose()?.flatten() {
                        frame.iter_mut().zip(a).for_each(|(t, a)| *t = kernels::merge(*t, a));
                    }
                    Ok(frame)
                });
                let failed = frame.is_err();
                if tx.send(frame).is_err() || failed {
                    break;
                }
            }
        });

        // Output day o needs merged days o..=o+5 (its own day is o+3). Compute starts with the
        // sixth frame and takes whatever else has arrived, up to one task per thread.
        let mut ring: VecDeque<Vec<f64>> = VecDeque::new();
        let mut o = 0;
        while o < n_out {
            while ring.len() < 6 {
                ring.push_back(rx.recv().map_err(|_| "ingest stopped")??);
            }
            let limit = (block_days - o % block_days).min(n_out - o).min(threads);
            while ring.len() < 5 + limit {
                let Ok(frame) = rx.try_recv() else { break };
                ring.push_back(frame?);
            }
            let (k, slot) = (ring.len() - 5, o % block_days);
            pool.install(|| {
                block[slot * npx..(slot + k) * npx]
                    .par_chunks_mut(npx)
                    .zip(&mut counts[o..o + k])
                    .enumerate()
                    .for_each_init(
                        || vec![0.0; npx],
                        |day, (j, (dst, count))| {
                            let win = std::array::from_fn(|q| &ring[j + q][..]);
                            *count = kernels::process_day(win, &dem, (ny, nx), opt.method, opt.spatial, day);
                            dst.iter_mut().zip(day.iter()).for_each(|(d, v)| *d = T::from_f64(*v));
                        },
                    );
            });
            o += k;
            ring.drain(..k);
            if o % block_days == 0 || o == n_out {
                let first = (o - 1) / block_days * block_days;
                pool.install(|| writer.write_days(first, &block[..(o - first) * npx]))?;
            }
        }
        Ok(())
    })?;

    let column = |f: fn(&Counts) -> i32| counts.iter().map(f).collect::<Vec<i32>>();
    let n_roi = outside.iter().filter(|o| !**o).count() as i32;
    writer.put("n_pixels_roi", &[], vec![n_roi], data_type::int32(), 0i32, meta::counter("Pixels inside the region of interest"))?;
    let counters: [(&str, &str, fn(&Counts) -> i32); 3] = [
        ("n_missing_initial", "Missing pixels in the ROI before gap-filling", |c| c.missing_initial),
        ("n_filled_spatial", "Pixels filled by the spatial snow correction", |c| c.filled_spatial),
        ("n_filled_temporal", "Pixels filled by temporal interpolation", |c| c.filled_temporal),
    ];
    for (name, long_name, f) in counters {
        writer.put(name, &["time"], column(f), data_type::int32(), 0i32, meta::counter(long_name))?;
    }
    if opt.counters_csv {
        let mut csv = std::io::BufWriter::new(std::fs::File::create(out_dir.join(format!("{name}_pixel_counters.csv")))?);
        writeln!(csv, "date,original_nan_count,spatial_filled_count,temporal_filled_count")?;
        for (t, c) in times.iter().zip(&counts) {
            writeln!(csv, "{},{},{},{}", time::iso_date(*t), c.missing_initial, c.filled_spatial, c.filled_temporal)?;
        }
    }
    writer.finish(meta::global(&run))
}

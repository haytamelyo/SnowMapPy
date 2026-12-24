//! The streaming pipeline: source (mask + merge, once per day) -> ring of merged days ->
//! one compute task per output day -> block writer. Memory holds the ring, the frames in
//! flight and one output block, whatever the length of the series.

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::{collections::VecDeque, io::Write, path::{Component, Path}, sync::mpsc, time::{Duration, Instant}};

use rayon::prelude::*;
use zarrs::array::data_type;

use crate::kernels::{self, Counts, Method, Spatial};
use crate::store::{Cached, Layout, Out, Writer};
use crate::time::{self, DAY};
use crate::{Res, meta};

/// Where the input days come from: cached stores, a Python caller, or Earth Engine (snowmappy-ee).
pub trait Source: Sync {
    fn lat(&self) -> &[f64];
    fn lon(&self) -> &[f64];
    /// Elevation in metres, row-major (lat, lon); NaN outside the region of interest.
    fn dem(&self) -> Res<Vec<f64>>;
    /// Start of every Terra image in epoch seconds, ascending. The daily series runs from the
    /// first to the last; days are matched by calendar date. After Terra's last day
    /// (`time::TERRA_LAST`) a source may go on with the days of Aqua's images.
    fn terra_times(&self) -> &[i64];
    fn has_aqua(&self) -> bool;
    /// Terra images to ask for per call of `fill`.
    fn window(&self) -> usize;
    /// Put the masked values of calendar days `first..first + frames.len()` (days since
    /// 1970-01-01) into `frames`, row-major (lat, lon): Terra (`kernels::masked`), then Aqua
    /// where Terra is NaN (`kernels::merge`). Every pixel of a day of `terra_times` must be
    /// written; frames of the other days arrive filled with NaN. `outside[p]` marks pixels
    /// outside the region of interest. Parallel work goes to `pool`; waiting must not.
    fn fill(&self, first: i64, frames: &mut [Vec<f64>], outside: &[bool], pool: &rayon::ThreadPool) -> Res<()>;
}

pub struct Options<'a> {
    pub method: Method,
    pub spatial: Spatial,
    /// Compute threads; 0 = all cores.
    pub threads: usize,
    pub layout: Layout,
    pub crs: &'a str,
    /// Needed for a CRS other than EPSG:4326, which the core cannot describe by itself (it has
    /// no projection library): `grid_mapping` (the CF attributes of the CRS, with `crs_wkt`),
    /// `y` and `x` (the CF attributes of the two axes) and `bounds` ([west, south, east, north]
    /// of the grid in degrees). The Python package fills it with pyproj.
    pub projection: Option<&'a serde_json::Value>,
    pub roi_name: &'a str,
    /// The `id` a new result gets, for a caller that must know its own again; by default a random one.
    pub id: Option<&'a str>,
    /// Name of the data variable in the output (`store::VAR` unless the caller's data say otherwise).
    pub var_name: &'a str,
    pub counters_csv: bool,
    /// Go on from the last complete block of a store that an earlier run of the same job left
    /// unfinished (same inputs, options and layout), or make it if there is none; with a layout
    /// that grows, a finished store goes on to the new end of the series. The store of another
    /// job is an error (`store::Writer::create`). Without it, a store at the output path is replaced
    /// once the new one has its first days on disk.
    pub resume: bool,
    /// The state of the output (data, counters, days written) is forced to disk when a block
    /// is finished and this much time has passed since the last time: what a crash can cost
    /// besides the block in work. Zero: after every block.
    pub checkpoint: Duration,
    /// Called after every burst of work, and every 250 ms while the next input day is on its way
    /// (a download). Returning `false` stops the run; its output can be resumed.
    pub progress: Option<&'a (dyn Fn(Progress) -> bool + Sync)>,
}

/// Days done so far: input days masked and merged, output days computed and stored.
#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub ingested: usize,
    pub computed: usize,
    pub written: usize,
    pub days_in: usize,
    pub days_out: usize,
}

/// The per-day counters stored next to the data: name, long name, field.
const COUNTERS: [(&str, &str, fn(&mut Counts) -> &mut i32); 3] = [
    ("n_missing_initial", "Missing pixels in the ROI before gap-filling", |c| &mut c.missing_initial),
    ("n_filled_spatial", "Pixels filled by the spatial snow correction", |c| &mut c.filled_spatial),
    ("n_filled_temporal", "Pixels filled by temporal interpolation", |c| &mut c.filled_temporal),
];

/// Seconds spent per stage. Stages overlap in time, so the parts can add up to more than `total`.
#[derive(Clone, Copy, Default, Debug)]
pub struct Timings {
    /// Reading, masking and merging the input days.
    pub ingest: f64,
    pub compute: f64,
    pub write: f64,
    pub total: f64,
}

/// Make the output days `from..to`, written since the last call, safe against a crash: the
/// data, then the counters, then the root that says how many days are there. With the first ones
/// the store takes the place of the result it replaces.
fn save(writer: &mut Writer, counts: &[Counts], from: usize, to: usize) -> Res<()> {
    writer.sync_days(from, to)?;
    for (name, _, field) in COUNTERS {
        writer.set_i32(name, &counts.iter().map(|c| *field(&mut c.clone())).collect::<Vec<_>>())?;
    }
    writer.checkpoint(Some(to))?;
    writer.settle()
}

/// Run from cached raw stores (`MOD.zarr`, `MOD_class.zarr`, optional `MYD.zarr` and
/// `MYD_class.zarr`, `DEM.zarr` in `input`) into `<out_dir>/<name>.zarr`.
pub fn run_cached<T: Out>(input: &Path, out_dir: &Path, name: &str, opt: &Options) -> Res<Timings> {
    run::<T>(&Cached::in_dir(input, None)?, out_dir, name, opt)
}

/// Gap-fill the days of `source` into `<out_dir>/<name>.zarr`.
pub fn run<T: Out>(source: &dyn Source, out_dir: &Path, name: &str, opt: &Options) -> Res<Timings> {
    let start = Instant::now();
    let mut spent = Timings::default();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(opt.threads).build()?;
    let threads = pool.current_num_threads();
    let (lat, lon) = (source.lat(), source.lon());
    let (ny, nx) = (lat.len(), lon.len());
    let npx = ny * nx;
    let dem = source.dem()?;
    if dem.len() != npx {
        return Err("the DEM and the snow cover are on different grids".into());
    }
    let outside: Vec<bool> = dem.iter().map(|z| z.is_nan()).collect();

    // The daily series of the reference runs from the first to the last Terra image; the first
    // 3 and last 2 days are window padding. Days are matched by calendar date.
    let secs = source.terra_times();
    let days: Vec<i64> = secs.iter().map(|s| s.div_euclid(DAY)).collect();
    let (t0, day0) = (*secs.first().ok_or("no Terra image")?, days[0]);
    let n_in = ((secs[secs.len() - 1] - t0) / DAY + 1) as usize;
    if n_in < 6 {
        return Err(format!("need at least 6 days of input, got {n_in}").into());
    }
    let n_out = n_in - 5;
    let times: Vec<i64> = (0..n_out as i64).map(|o| t0 + (o + 3) * DAY).collect();

    if !matches!(Path::new(name).components().collect::<Vec<_>>()[..], [Component::Normal(_)]) {
        return Err(format!("the output name must be a plain file name, got {name:?}").into());
    }
    std::fs::create_dir_all(out_dir)?;
    let run = meta::Run {
        method: opt.method,
        spatial: opt.spatial,
        aqua: source.has_aqua(),
        crs: opt.crs,
        projection: opt.projection,
        roi_name: opt.roi_name,
        id: opt.id,
        dtype: T::NAME,
        layout: opt.layout,
        lat,
        lon,
        outside: &outside,
        times: &times,
    };
    if T::fill().is_number() && opt.method != Method::Nearest {
        return Err(format!("{} output is for the nearest method only: the other methods give fractions", T::NAME).into());
    }
    let attrs = |run: &meta::Run| {
        let mut variable = meta::variable();
        if T::fill().is_number() {
            // an integer has no NaN: readers mask the fill value through this attribute
            variable.insert("_FillValue".into(), T::fill());
            // and the valid range of integer data is written in integers
            variable.insert("valid_range".into(), serde_json::json!([0, 100]));
        }
        Ok::<_, crate::Error>((variable, meta::coords(opt.crs, opt.projection, lat, lon)?, meta::global(run)))
    };
    let (var, yx) = (opt.var_name, meta::yx(opt.projection));
    // `done` output days are already in the store (0 unless resuming)
    let path = out_dir.join(format!("{name}.zarr"));
    let (mut writer, done) = Writer::create::<T>((&path, var, yx, (lat, lon), &times, opt.layout, attrs(&run)?, opt.resume))?;
    let mut counts = vec![Counts::default(); n_out];
    if done == 0 {
        let n_roi = outside.iter().filter(|o| !**o).count() as i32;
        writer.put("n_pixels_roi", &[], vec![n_roi], data_type::int32(), 0i32, meta::counter("Pixels inside the region of interest"))?;
        for (name, long_name, _) in COUNTERS {
            writer.put(name, &["time"], vec![0i32; n_out], data_type::int32(), 0i32, meta::counter(long_name))?;
        }
        writer.checkpoint(Some(0))?;
    } else {
        for (name, _, field) in COUNTERS {
            let mut stored = writer.get_i32(name)?;
            counts.iter_mut().zip(&stored).for_each(|(c, v)| *field(c) = *v);
            // a store that grows: its counters take the new length
            if stored.len() != n_out {
                stored.resize(n_out, 0);
                writer.set_i32(name, &stored)?;
            }
        }
        // the root's copy of the arrays' metadata, at their new lengths
        writer.checkpoint(Some(done))?;
    }

    let block_days = writer.block_days();
    let mut block = vec![T::NAN; block_days * npx];
    let ingested = AtomicUsize::new(done);
    let mut scratch: Vec<Vec<f64>> = (0..threads).map(|_| vec![0.0; npx]).collect();
    let (tx, rx) = mpsc::sync_channel::<Res<Vec<f64>>>(threads);
    let (used_tx, used) = mpsc::channel::<Vec<f64>>(); // frames that left the ring, to be reused
    std::thread::scope(|s| -> Res<()> {
        let rx = rx; // dropped on an early return, which unblocks and ends the ingest thread
        // Ingest: merged days in date order, one window of Terra time steps at a time (a stored
        // time chunk, so each chunk is decoded once). Only the bursts of parallel work enter
        // the pool, so a blocked channel never holds a pool thread.
        let (pool, outside, days, ingested) = (&pool, &outside, &days, &ingested);
        let ingest = s.spawn(move || {
            let (mut secs, steps, n) = (0.0, source.window().max(1), days.len());
            // output day `done` needs the input days from `skip` on: start at the window holding it
            let skip = day0 + done as i64;
            let start = (days.partition_point(|d| *d <= skip) - 1) / steps * steps;
            for i in (start..n).step_by(steps) {
                // a window also takes the missing days up to the first image of the next one
                let (first, end) = (days[i], if i + steps < n { days[i + steps] } else { day0 + n_in as i64 });
                let t = Instant::now();
                let mut frames: Vec<Vec<f64>> = (first..end).map(|_| used.try_recv().unwrap_or_else(|_| vec![0.0; npx])).collect();
                for (day, frame) in (first..).zip(&mut frames) {
                    if days.binary_search(&day).is_err() {
                        frame.fill(f64::NAN); // a day without a Terra image
                    }
                }
                let filled = source.fill(first, &mut frames, outside, pool);
                secs += t.elapsed().as_secs_f64();
                if let Err(e) = filled {
                    let _ = tx.send(Err(e));
                    break;
                }
                ingested.fetch_add((end - first.max(skip)) as usize, Relaxed);
                if frames.into_iter().zip(first..).any(|(frame, day)| day >= skip && tx.send(Ok(frame)).is_err()) {
                    break;
                }
            }
            secs
        });

        // Asks the caller whether to go on, with output days 0..o computed; a stop first saves
        // what is written since `saved`. With every day saved there is nothing left to stop.
        let go_on = |writer: &mut Writer, o: usize, saved: usize, counts: &[Counts]| -> Res<()> {
            let written = if o == n_out { o } else { o / block_days * block_days };
            let now = Progress { ingested: ingested.load(Relaxed), computed: o, written, days_in: n_in, days_out: n_out };
            if opt.progress.is_none_or(|go_on| go_on(now)) || o == n_out {
                return Ok(());
            }
            if written > saved {
                save(writer, counts, saved, written)?;
            }
            Err("stopped on request; the output can be resumed".into())
        };

        // Output day o needs merged days o..=o+5 (its own day is o+3). Compute starts with the
        // sixth frame and takes whatever else has arrived, up to one task per thread.
        let mut ring: VecDeque<Vec<f64>> = VecDeque::new();
        let (mut o, mut saved) = (done, (done, Instant::now())); // `saved`: days safe on disk, and since when
        while o < n_out {
            while ring.len() < 6 {
                // while the next day is on its way (a download), the caller can still stop the run
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(frame) => ring.push_back(frame?),
                    Err(mpsc::RecvTimeoutError::Timeout) => go_on(&mut writer, o, saved.0, &counts)?,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err("ingest stopped".into()),
                }
            }
            let limit = (block_days - o % block_days).min(n_out - o).min(threads);
            while ring.len() < 5 + limit {
                let Ok(frame) = rx.try_recv() else { break };
                ring.push_back(frame?);
            }
            let (k, slot) = (ring.len() - 5, o % block_days);
            let t = Instant::now();
            pool.install(|| {
                block[slot * npx..(slot + k) * npx]
                    .par_chunks_mut(npx)
                    .zip(&mut counts[o..o + k])
                    .zip(&mut scratch[..k])
                    .enumerate()
                    .for_each(|(j, ((dst, count), day))| {
                        let win = std::array::from_fn(|q| &ring[j + q][..]);
                        *count = kernels::process_day(win, &dem, (ny, nx), opt.method, opt.spatial, day);
                        dst.iter_mut().zip(day.iter()).for_each(|(d, v)| *d = T::from_f64(*v));
                    });
            });
            spent.compute += t.elapsed().as_secs_f64();
            o += k;
            ring.drain(..k).for_each(|frame| drop(used_tx.send(frame)));
            if o % block_days == 0 || o == n_out {
                let (first, t) = ((o - 1) / block_days * block_days, Instant::now());
                pool.install(|| writer.write_days(first, &block[..(o - first) * npx]))?;
                if o == n_out || writer.unsettled() || saved.1.elapsed() >= opt.checkpoint {
                    save(&mut writer, &counts, saved.0, o)?;
                    saved = (o, Instant::now());
                }
                spent.write += t.elapsed().as_secs_f64();
            }
            go_on(&mut writer, o, saved.0, &counts)?;
        }
        drop(rx); // nothing more is needed: lets the ingest end if it still holds frames
        spent.ingest = ingest.join().map_err(|_| "ingest thread panicked")?;
        Ok(())
    })?;

    if opt.counters_csv {
        let mut csv = std::io::BufWriter::new(std::fs::File::create(out_dir.join(format!("{name}_pixel_counters.csv")))?);
        writeln!(csv, "date,original_nan_count,spatial_filled_count,temporal_filled_count")?;
        for (t, c) in times.iter().zip(&counts) {
            writeln!(csv, "{},{},{},{}", time::iso_date(*t), c.missing_initial, c.filled_spatial, c.filled_temporal)?;
        }
    }
    writer.checkpoint(None)?;
    spent.total = start.elapsed().as_secs_f64();
    Ok(spent)
}

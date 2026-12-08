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

/// Where the input days come from: cached stores, a Python caller, later Earth Engine.
pub trait Source: Sync {
    fn lat(&self) -> &[f64];
    fn lon(&self) -> &[f64];
    /// Elevation in metres, row-major (lat, lon); NaN outside the region of interest.
    fn dem(&self) -> Res<Vec<f64>>;
    /// Start of every Terra image in epoch seconds, ascending. The daily series runs from the
    /// first to the last; days are matched by calendar date.
    fn terra_times(&self) -> &[i64];
    fn has_aqua(&self) -> bool;
    /// Terra images to ask for per call of `fill`.
    fn window(&self) -> usize;
    /// Put the masked values of calendar days `first..first + frames.len()` (days since
    /// 1970-01-01) into `frames`, row-major (lat, lon): Terra (`kernels::masked`), then Aqua
    /// where Terra is NaN (`kernels::merge`). Every pixel of a day that has a Terra image must be
    /// written; frames of days without one arrive filled with NaN. `outside[p]` marks pixels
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
    pub roi_name: &'a str,
    /// Name of the data variable in the output (`store::VAR` unless the caller's data say otherwise).
    pub var_name: &'a str,
    pub counters_csv: bool,
    /// Also store the same days as float64 in this `.zarr` folder, without rounding to the
    /// output type: what the reference's functions return in memory. Not with `resume`.
    pub float64_copy: Option<&'a Path>,
    /// Go on from the last complete block of a store that an earlier run of the same job left
    /// unfinished (same inputs, options and layout); anything else at the output path is replaced.
    pub resume: bool,
    /// The state of the output (data, counters, days written) is forced to disk when a block
    /// is finished and this much time has passed since the last time: what a crash can cost
    /// besides the block in work. Zero: after every block.
    pub checkpoint: Duration,
    /// Called after every burst of work. Returning `false` stops the run; its output can be resumed.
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
/// data, then the counters, then the root that says how many days are there.
fn save(writer: &Writer, counts: &[Counts], from: usize, to: usize) -> Res<()> {
    writer.sync_days(from, to)?;
    for (name, _, field) in COUNTERS {
        writer.set_i32(name, &counts.iter().map(|c| *field(&mut c.clone())).collect::<Vec<_>>())?;
    }
    writer.checkpoint(Some(to))
}

/// Run from cached raw stores (`MOD.zarr`, `MOD_class.zarr`, optional `MYD.zarr` and
/// `MYD_class.zarr`, `DEM.zarr` in `input`) into `<out_dir>/<name>.zarr`.
pub fn run_cached<T: Out>(input: &Path, out_dir: &Path, name: &str, opt: &Options) -> Res<Timings> {
    run::<T>(&Cached::in_dir(input)?, out_dir, name, opt)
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
        roi_name: opt.roi_name,
        dtype: T::NAME,
        layout: opt.layout,
        lat,
        lon,
        outside: &outside,
        times: &times,
    };
    let attrs = |run: &meta::Run| Ok::<_, crate::Error>((meta::variable(), meta::coords(opt.crs, lat, lon)?, meta::global(run)));
    let (var, yx) = (opt.var_name, ["lat", "lon"]);
    // `done` output days are already in the store (0 unless resuming)
    let path = out_dir.join(format!("{name}.zarr"));
    let (writer, done) = Writer::create::<T>((&path, var, yx, (lat, lon), &times, opt.layout, attrs(&run)?, opt.resume))?;
    let copy = match opt.float64_copy {
        Some(_) if opt.resume => return Err("a float64 copy cannot be resumed".into()),
        Some(path) => {
            let attrs = attrs(&meta::Run { dtype: "float64", ..run })?;
            Some(Writer::create::<f64>((path, var, yx, (lat, lon), &times, opt.layout, attrs, false))?.0)
        }
        None => None,
    };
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
            counts.iter_mut().zip(writer.get_i32(name)?).for_each(|(c, v)| *field(c) = v);
        }
    }

    let block_days = writer.block_days();
    let mut block = vec![T::NAN; block_days * npx];
    let mut block64 = vec![f64::NAN; if copy.is_some() { block_days * npx } else { 0 }];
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

        // Output day o needs merged days o..=o+5 (its own day is o+3). Compute starts with the
        // sixth frame and takes whatever else has arrived, up to one task per thread.
        let mut ring: VecDeque<Vec<f64>> = VecDeque::new();
        let (mut o, mut saved) = (done, (done, Instant::now())); // `saved`: days safe on disk, and since when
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
            if copy.is_some() {
                // the days just computed are still in `scratch`, before any rounding
                block64[slot * npx..(slot + k) * npx].chunks_exact_mut(npx).zip(&scratch).for_each(|(dst, day)| dst.copy_from_slice(day));
            }
            spent.compute += t.elapsed().as_secs_f64();
            o += k;
            ring.drain(..k).for_each(|frame| drop(used_tx.send(frame)));
            if o % block_days == 0 || o == n_out {
                let (first, t) = ((o - 1) / block_days * block_days, Instant::now());
                pool.install(|| writer.write_days(first, &block[..(o - first) * npx]))?;
                if let Some(copy) = &copy {
                    pool.install(|| copy.write_days(first, &block64[..(o - first) * npx]))?;
                }
                if o == n_out || saved.1.elapsed() >= opt.checkpoint {
                    save(&writer, &counts, saved.0, o)?;
                    saved = (o, Instant::now());
                }
                spent.write += t.elapsed().as_secs_f64();
            }
            let written = if o == n_out { o } else { o / block_days * block_days };
            let now = Progress { ingested: ingested.load(Relaxed), computed: o, written, days_in: n_in, days_out: n_out };
            if opt.progress.is_some_and(|go_on| !go_on(now)) {
                if written > saved.0 {
                    save(&writer, &counts, saved.0, written)?;
                }
                return Err("stopped on request; the output can be resumed".into());
            }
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
    if let Some(copy) = copy {
        copy.checkpoint(None)?;
    }
    writer.checkpoint(None)?;
    spent.total = start.elapsed().as_secs_f64();
    Ok(spent)
}

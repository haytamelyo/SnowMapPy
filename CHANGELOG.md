# Changelog

All notable changes to SnowMapPy are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.0] - Unreleased

The output values are identical, bit for bit, to those of 0.0.1: the same float16 numbers,
missing pixels in the same places and the same pixel counters, for every combination of the
three interpolation methods and the three spatial corrections, over the same days: from
`start_date` + 3 to `end_date` - 3, since the first 3 and the last 2 downloaded days are window
padding and Earth Engine leaves out the end date itself. What changed is how fast they are
computed, how much memory that takes, and how they are stored and described.

### Changed

- The gap-filling runs in a compiled core written in Rust, shipped inside the wheel. On
  already-downloaded synthetic inputs of 256 x 256 pixels, `modis_time_series_cloud` is 5 times
  (120 days) to 35 times (1,920 days) faster than in 0.0.1, and the core alone 56 to 115 times
  (about 40 times on two real regions). With a download, most of the time goes to Earth Engine.
- Each day is downloaded once and processed while the download continues. Memory holds one
  batch of input days at a time (at most 64), so it no longer grows with the length of the time
  series (about 430 MB for 1,920 synthetic days of 256 x 256 pixels, where 0.0.1 needed 2.3 GB).
- The output store is Zarr v3. `NDSI_Snow_Cover` is stored with dimensions `(time, lat, lon)`, or
  `(time, y, x)` for a projected CRS (0.0.1 stored `(lat, lon, time)` and named projected axes
  `lat`/`lon`). Code that selects by dimension name is unaffected; code that relies on the axis
  position must use names or transpose. Chunks of 32 days x 64 x 64 pixels are stored in one
  shard file with zstd compression and crc32c checksums, and chunks that are entirely missing are
  not written: a store is at most 19 files while its data fit in one shard file (about 36 years of
  a 900 x 1,300 pixel region), plus one file per further shard (0.0.1 wrote one file per chunk).
  Every chunk carries its checksums, so that a damaged file gives an error instead of wrong values.
  On three real outputs the store is 45 to 76 % smaller than 0.0.1's and holds 18 files instead
  of 126 to 369. `time` is stored as int32 days since 1970-01-01.
- The output metadata follows CF-1.13 and ACDD-1.3 and records the processing parameters as
  typed attributes, a `history`, a unique `id`, the software version and the references of the
  paper and the datasets.
- The returned dataset is the saved store, opened lazily and presented as float64 with dimensions
  `(lat, lon, time)`, as before. Its values are read when they are used: if another run has
  replaced the store by then, or it was written again, reading them raises an error (give each run
  its own `file_name`). **`.load()` gives the in-memory dataset of 0.0.1**, a copy of its own: call
  it before you change values in place, save the dataset over its own store, or use what does not
  take dask arrays (`.item()`, `interpolate_na`). With `nearest` the values are the same as 0.0.1
  returned. With `linear` and `cubic`, 0.0.1 returned float64 values before the float16 rounding of
  the saved file; 1.0.0 returns the saved values (a difference of at most about 0.03).
- The output is written while it is computed, in a folder beside its place
  (`<file_name>.part-` and eight characters), and takes that place once it is complete. As in
  0.0.1, a run that fails leaves an earlier result of the same name as it was.
- `save_original_data=True` streams the original data to Zarr and the gap-filling reads those
  copies, so nothing is downloaded twice.
- `import SnowMapPy` no longer loads Numba, rasterio or geopandas; the helpers of 0.0.1 load on
  first use and keep their names and behaviour.
- The Earth Engine project name is no longer printed, also not in error messages (neither is
  the project number some of Google's messages give).
- `xee` is held below 0.1, which removed arguments the loader uses.
- `earthengine-api` 0.1.400 or newer is required (its sign-in can be forced, and it says which
  Cloud project was chosen).

### Added

- Pixel counters inside the store: `n_pixels_roi`, `n_missing_initial`, `n_filled_spatial` and
  `n_filled_temporal`. The CSV of 0.0.1 is still written on request, with the same columns.
- `output_dtype="uint8"` and `--output-dtype` (opt-in, `nearest` only): whole numbers 0 to 100 and
  255 for a missing pixel, read back as NaN by xarray; the same values, in a store 10 to 16 %
  smaller than float16's on three real outputs. float16 stays the default.
- The days after Terra's last one. NASA ended Terra's data collection on 2026-12-01, and 0.0.1 stops
  there. 1.0.0 goes on with Aqua alone, as it uses Terra alone before Aqua's first images, and the
  `summary` of the output says from which day on. The days 0.0.1 can give keep its values.
- `--export-counters-csv`, another name for `--save-counters`.
- `snowmappy mcp`: a Model Context Protocol server, so an AI assistant can start and follow
  runs, from Earth Engine (with the sign-in of `earthengine authenticate`) or from inputs saved
  with `--save-original`, and read their results (summaries, preview images, pixel series,
  metadata), inside the folders it is given.
- Prebuilt wheels for Windows x64, Linux x86_64 and aarch64, and macOS on Intel and Apple
  silicon, for Python 3.11 to 3.14. Other systems build from the source distribution with Rust.
- `CITATION.cff`, and `THIRD-PARTY-NOTICES.txt` with the licences of the packages compiled into the
  core.

### Fixed

- The quality-control description lists the classes that are actually masked (200, 201, 211,
  237, 239, 250, 254).
- No `scale_factor` and `add_offset` on the data, so xarray keeps float16 when reading.
- No `standard_name: surface_snow_area_fraction` (NDSI snow cover is not a snow area fraction);
  `valid_range` has the type of the data; the missing value is the Zarr fill value instead of an
  attribute.
- Projected grids have `y`/`x` coordinates and correct bounds instead of metres under
  `lat`/`lon` names.
- No more hard-coded resolution, compression and version strings, and no deprecated
  `datetime.utcnow()` warning on Python 3.12 and later.
- Signing in to Earth Engine when no credentials are saved: 0.0.1 asked earthengine-api for a
  sign-in mode it does not have, so the sign-in failed. The banner shows the real version.
- The package's runs print the banner once per session, and the command line its completion
  message once.
- Downloading no longer holds the whole period in memory. 0.0.1 clipped the Earth Engine data to
  the study area before making it lazy, and the clip downloaded every day of the period at once:
  2.1 GB for one year of a 281 x 477 pixel region. The data are now downloaded in blocks of at
  most 64 days while the gap-filling runs, each block once: 645 MB for 4 months, 789 MB for one
  year and 755 MB for two years of the same region.
- An Earth Engine request that never gets an answer no longer stops a run for good: requests
  give up after 5 minutes without an answer and are tried again, up to 5 times (with
  earthengine-api 0.1.404 or later; older versions stop the run with an error instead).
- Ctrl+C stops the command line with exit code 1 and a short message, also at a question of
  the interactive mode. During a download it takes effect once the days being downloaded (from
  both satellites) have arrived; on Windows, while the sign-in waits for the browser, once the
  browser answers.
- `requirements.txt` lists the same dependencies as the package.
- Colours are only used on a terminal, and printing to a file or a pipe on Windows no longer
  fails on the status symbols; the package also imports where there is no console (`pythonw`).
- `initialize_earth_engine(..., force_auth=True)` runs the sign-in again, as documented.

## [0.0.1] - 2026-02-17

### Initial Release

SnowMapPy is a high-performance Python package for processing MODIS NDSI snow cover data from Google Earth Engine with scientifically validated gap-filling algorithms.

### Features

- **Google Earth Engine Integration** - Direct cloud data access without local downloads
- **Server-Side Reprojection** - Data reprojection on GEE servers for reduced memory usage
- **Numba JIT Kernels** - High-performance interpolation (50-200x speedup over scipy)
- **Multiple Interpolation Methods** - `nearest`, `linear`, and `cubic` options
- **DEM-Based Spatial Correction** - Elevation-aware snow detection using SRTM
- **Zarr Output Format** - Cloud-optimized chunked storage with ZSTD compression
- **Float16 Support** - 50% memory reduction for output storage
- **Dask Lazy Loading** - Handle datasets larger than available RAM
- **Sensor Fusion** - Combines Terra (MOD10A1) and Aqua (MYD10A1) observations
- **6-Day Moving Window** - Temporal gap-filling (3 days before + current + 2 days after)
- **Command-Line Interface** - Full CLI for non-Python workflows
- **Quality Control** - MODIS QA flag filtering

### Authors

- **Haytam Elyoussfi** - Lead Developer
- **Hatim Bechri** - Co-Author
- **Mostafa Bousbaa** - Co-Author

[1.0.0]: https://github.com/haytamelyo/SnowMapPy/compare/5e13e83...v1.0.0
[0.0.1]: https://pypi.org/project/SnowMapPy/0.0.1/

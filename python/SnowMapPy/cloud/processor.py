"""
MODIS Cloud Processing Pipeline
================================

Process MODIS snow cover data from Google Earth Engine.

The two entry points, `process_modis_ndsi_cloud` and `modis_time_series_cloud`, keep the
signatures of the published version and run on the compiled core (`SnowMapPy._core`):

    - 6-day moving window: 3 days before + current day + 2 days after
    - Terra/Aqua fusion with quality control
    - Elevation-based snow correction
    - Temporal interpolation

Each input day is read, masked and merged once; memory holds one batch of input days (at most
64) and a few merged days around the current one, and the output is written while the computation
runs. Values are identical, bit for bit, to those of the published version (haytamelyo/SnowMapPy @ 5e13e83).

Authors: Haytam Elyoussfi, Hatim Bechri
"""

import json
import os
import shutil
import time
import uuid
from typing import Literal, Optional, Tuple

import numpy as np
import xarray as xr

from .. import _core
from ..core.console import (
    print_section, print_success, print_info, print_config, _banner_once,
    print_complete, print_warning,
)


# Type alias for interpolation methods
InterpolationMethod = Literal["nearest", "linear", "cubic"]

# Type alias for spatial correction methods
# Technical names: elevation_mean (old), neighbor_based (new), none
SpatialCorrectionMethod = Literal["old", "new", "none", "elevation_mean", "neighbor_based"]

# Valid output dtypes (float only, no integer types)
VALID_OUTPUT_DTYPES = ['float16', 'float32', 'float64']

CLASS_VAR = 'NDSI_Snow_Cover_Class'

# The published time loop and its helpers: kept for existing users, imported (with numba) on first use
_LEGACY = ('process_files_array', '_prepare_dem_data', '_load_or_create_nan_array')


def __getattr__(name):
    if name in _LEGACY:
        from . import _legacy
        return getattr(_legacy, name)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def _validate_output_dtype(dtype: str) -> str:
    """
    Validate output dtype and return normalized value.

    Raises
    ------
    ValueError
        If dtype is invalid (integer types or unsupported float types).
    """
    dtype_lower = dtype.lower().strip()

    # uint8 is the one integer type accepted, with the nearest method only (see `_validate_uint8`)
    if dtype_lower == 'uint8':
        return dtype_lower

    # Check for integer types and reject them
    integer_types = ['int8', 'int16', 'int32', 'int64', 'uint16', 'uint32', 'uint64']
    if dtype_lower in integer_types:
        raise ValueError(
            f"Invalid output_dtype '{dtype}'. Integer types are not supported because:\n"
            f"  - NDSI data requires NaN representation for missing values\n"
            f"  - Integer types cannot represent NaN\n"
            f"  - Minimum supported dtype is 'float16' (sufficient for NDSI range 0-100)\n"
            f"\nValid options: {', '.join(VALID_OUTPUT_DTYPES)}"
        )

    # Check for valid float types
    if dtype_lower not in VALID_OUTPUT_DTYPES:
        raise ValueError(
            f"Invalid output_dtype '{dtype}'.\n"
            f"Valid options: {', '.join(VALID_OUTPUT_DTYPES)}\n"
            f"Recommended: 'float16' (50% memory savings, sufficient for NDSI 0-100 range)"
        )

    return dtype_lower


def _validate_uint8(output_dtype: str, interpolation_method: str) -> None:
    """uint8 stores whole numbers 0-100 and 255 for missing pixels (read back as NaN). It loses
    nothing with 'nearest' on MODIS data, which are whole numbers; 'linear' and 'cubic' give
    fractions, so they are refused. A run whose values are not whole numbers stops with an error."""
    if output_dtype == 'uint8' and interpolation_method != 'nearest':
        raise ValueError(
            f"output_dtype 'uint8' is only available with interpolation_method 'nearest' "
            f"(got '{interpolation_method}'): the other methods give fractions, which uint8 cannot hold.\n"
            f"Use 'float16' (the default)."
        )


def _validate_methods(interpolation_method: str, spatial_correction_method: str) -> Tuple[str, str]:
    valid_methods = ["nearest", "linear", "cubic"]
    if interpolation_method.lower() not in valid_methods:
        raise ValueError(
            f"Invalid interpolation_method '{interpolation_method}'. "
            f"Must be one of: {valid_methods}"
        )
    valid_spatial = ["new", "old", "none", "elevation_mean", "neighbor_based"]
    if spatial_correction_method.lower() not in valid_spatial:
        raise ValueError(
            f"Invalid spatial_correction_method '{spatial_correction_method}'. "
            f"Must be one of: {valid_spatial}"
        )
    return interpolation_method.lower(), spatial_correction_method.lower()


def _place(folder, file_name: str) -> Tuple[str, str]:
    """The folder and the plain name of the output store: `file_name` may hold folders of its own
    ("2020/basin"), as in the published version. Only another Zarr store is ever replaced."""
    folder, name = os.path.split(os.path.join(str(folder), file_name))
    if name in ('', '.', '..'):
        raise ValueError(f"Invalid file_name '{file_name}': give the name of the output, without .zarr.")
    path = os.path.join(folder, f"{name}.zarr")
    if os.path.exists(path) and not any(os.path.isfile(os.path.join(path, f)) for f in ('zarr.json', '.zgroup')):
        raise RuntimeError(f"{path} exists and is not a Zarr store; not overwriting it")
    return folder, name


def _refuse_own_input(folder: str, name: str, inputs) -> None:
    """An output in the place of one of its inputs would destroy it."""
    def key(path):
        return os.path.normcase(os.path.abspath(path))
    path = os.path.join(folder, f"{name}.zarr")
    if key(path) in {key(p) for p in inputs if p}:
        raise ValueError(f"{path} is one of the inputs of this run: choose another file_name.")


def _load(*arrays):
    """Values of lazy arrays as C-contiguous float32 or float64, dask-backed ones loaded together."""
    data = [a.data for a in arrays]
    if any(hasattr(d, "dask") for d in data):
        import dask
        data = dask.compute(*data)
    # native float32 stays float32 (widened exactly by the core); everything else becomes float64
    return [np.ascontiguousarray(d, dtype=np.float32 if d.dtype == np.float32 else np.float64) for d in data]


def _by_day(values, classes):
    """One sensor as (days since 1970-01-01, values, classes), dims (time, lat, lon), in the order of
    its days. The classes are those of the same calendar days (NaN for a day without any), as in the
    published version: the two datasets may cover different days."""
    def days(a):
        return a['time'].values.astype('datetime64[D]').astype(np.int64)
    values, classes = (a.transpose('time', 'lat', 'lon') for a in (values, classes))
    if (np.diff(days(values)) < 0).any():
        values = values.isel(time=np.argsort(days(values), kind='stable'))
    if not np.array_equal(days(classes), days(values)):
        classes = classes.assign_coords(time=days(classes)).reindex(time=days(values))
    return days(values), values, classes


def _feed(sensors):
    """The function the core calls for its input days.

    `sensors` is [(values, classes)] for Terra and, if any, Aqua. `fetch(first, n)` yields for
    each sensor the days of `first .. first + n` (days since 1970-01-01) that have an image, as
    offsets from `first`, with their values and classes as (days, lat, lon) arrays. Days are
    matched by calendar date, as in the published version.

    Dask-backed inputs whose blocks of days (their chunks along time) are at most 64 days are
    loaded whole blocks at a time, and the blocks of a request are kept for the next one, so each
    block is read (for Earth Engine data: downloaded) once. Other inputs are read as asked.
    """
    sensors = [_by_day(v, c) for v, c in sensors]
    # start of each block along time, and the end (None: read as asked)
    blocks = [v.chunksizes.get('time') for _, v, _ in sensors]
    edges = [np.concatenate([[0], np.cumsum(b)]) if b and max(b) <= 64 else None for b in blocks]
    held = [{} for _ in sensors]  # per sensor: block -> (values, classes)

    def take(k, values, classes, i0, i1):
        if i0 == i1:  # no image in this window (dask would still read a whole block to slice nothing)
            empty = np.empty((0, *values.shape[1:]), np.float32)
            return [empty, empty]
        if edges[k] is None:
            return _load(values.isel(time=slice(i0, i1)), classes.isel(time=slice(i0, i1)))
        e = edges[k]
        need = range(int(np.searchsorted(e, i0, 'right')) - 1, int(np.searchsorted(e, i1, 'left')))
        kept = {j: held[k][j] for j in need if j in held[k]}
        new = [j for j in need if j not in kept]
        loaded = _load(*(a.isel(time=slice(int(e[j]), int(e[j + 1]))) for j in new for a in (values, classes)))
        kept.update({j: (loaded[2 * m], loaded[2 * m + 1]) for m, j in enumerate(new)})
        held[k] = kept
        s = slice(i0 - int(e[need[0]]), i1 - int(e[need[0]]))
        parts = [[kept[j][x] for j in need] for x in (0, 1)]
        return [np.ascontiguousarray((p[0] if len(p) == 1 else np.concatenate(p))[s]) for p in parts]

    def fetch(first, n):
        for k, (days, values, classes) in enumerate(sensors):
            i0, i1 = (int(i) for i in np.searchsorted(days, [first, first + n]))
            yield (days[i0:i1] - first).tolist(), *take(k, values, classes, i0, i1)

    return fetch


def _window(values, n_sensors: int) -> int:
    """Terra images per request: a stored time chunk when the data come in chunks (each chunk is
    then loaded once), else what fits in about 256 MB; never more than 64."""
    chunks = values.chunksizes.get('time')
    if chunks:
        return min(int(chunks[0]), 64)
    frame = values.sizes['lat'] * values.sizes['lon'] * values.dtype.itemsize * 2 * n_sensors
    return int(max(1, min(64, 256e6 // max(frame, 1))))


def _grid(target_crs, lat, lon):
    """The CRS as the core takes it: its name and, for anything but EPSG:4326, its description.

    The core has no projection library, so pyproj describes the CRS here: the CF attributes of
    the grid mapping and of the two axes, and the bounds of the grid in degrees.
    """
    crs = str(target_crs) if target_crs else "EPSG:4326"
    if crs.upper() == "EPSG:4326":
        return "EPSG:4326", None
    from pyproj import CRS, Transformer
    target = CRS.from_user_input(crs)
    axes = {a.get("axis"): a for a in target.cs_to_cf()}
    if not {"X", "Y"} <= set(axes):
        raise ValueError(f"CRS {crs} has no X and Y axes")

    def edges(c):
        c = np.asarray(c, dtype=np.float64)
        step = (c[-1] - c[0]) / (len(c) - 1) if len(c) > 1 else 0.0
        return sorted((float(c[0] - step / 2), float(c[-1] + step / 2)))

    (south, north), (west, east) = edges(lat), edges(lon)
    bounds = Transformer.from_crs(target, "EPSG:4326", always_xy=True).transform_bounds(west, south, east, north, densify_pts=21)
    if not np.all(np.isfinite(bounds)):
        raise ValueError(f"the grid lies outside the area where {crs} is defined")
    return target.to_string(), json.dumps({"grid_mapping": target.to_cf(), "y": axes["Y"], "x": axes["X"], "bounds": list(bounds)})


def _move(source, target):
    """Rename a file or a store. On Windows an antivirus that reads a file just written is in the way
    for a moment, so it is tried again."""
    for left in range(40, -1, -1):
        try:
            return os.replace(source, target)
        except PermissionError:
            if not left:
                raise
            time.sleep(0.25)


def _put_in_place(part, folder, name):
    """Move the finished output, "result" in the folder `part`, to its place beside it; what was
    there goes only now. Nothing is lost if a file there is open in another program."""
    path = os.path.join(folder, f"{name}.zarr")
    try:
        if os.path.exists(path):
            _move(path, os.path.join(part, "replaced"))
        for kind in (".zarr", "_pixel_counters.csv"):
            if os.path.exists(os.path.join(part, f"result{kind}")):
                _move(os.path.join(part, f"result{kind}"), os.path.join(folder, f"{name}{kind}"))
    except OSError as e:
        raise RuntimeError(f"The result is complete in {part}, but could not take its place: a file there may be open in another program ({e}).") from e
    shutil.rmtree(part, ignore_errors=True)


def _stamp(path, var_name):
    """What changes when the values of a store are written again: its id, by another run; the
    metadata file of the array, by xarray."""
    with open(os.path.join(path, "zarr.json"), encoding="utf-8") as root, open(os.path.join(path, var_name, "zarr.json"), encoding="utf-8") as array:
        return json.load(root)["attributes"]["id"], array.read()


def _of_run(block, path, var_name, stamp):
    """A block of a returned dataset, read from the store only now: the store must still be as its
    run left it, or the block would hold other values."""
    try:
        same = _stamp(path, var_name) == stamp
    except (OSError, ValueError, KeyError):
        same = False
    if not same:
        raise RuntimeError(
            f"{path} no longer holds this result: another run has replaced it, or it was written again, moved or deleted. "
            f"The returned dataset reads its values from that store. Give each run its own file_name, "
            f"or call .load() on the result before its store changes."
        )
    return block


def _gap_fill(start, output_zarr, file_name, *, roi_name, var_name, interpolation_method,
              spatial_correction_method, verbose, save_pixel_counters, output_dtype, target_crs, grid):
    """Run the core and return what the public functions return.

    `start(folder, options)` runs it on a data source whose `grid` is (lat, lon), the coordinates
    of the rows and columns in the units of `target_crs`, and writes `result.zarr` in `folder` (a
    short name: Windows limits the length of a path). The output takes its place once it is
    complete, so a run that fails leaves an earlier result of its name as it was, as in the
    published version. The returned dataset holds the values of the
    saved file, read lazily (dask) and presented as float64 with dims (lat, lon, time): what
    is analysed in memory is what is on disk. The published version returned the float64
    values from before the rounding to the stored type; for 'linear' and 'cubic' stored as
    float16 they differ from the saved ones by up to 0.03.
    """
    bar = None
    if verbose:
        from tqdm import tqdm
        bar = tqdm(desc="Gap-filling", unit="day")

    def progress(ingested, computed, written, days_in, days_out):
        bar.total = days_out
        bar.n = computed
        bar.refresh()

    crs, projection = _grid(target_crs, *grid)
    options = dict(
        method=interpolation_method, spatial=spatial_correction_method, dtype=output_dtype,
        threads=0, chunk=(32, 64, 64), zstd_level=15,
        crs=crs, projection=projection,
        roi_name=roi_name, var_name=var_name, counters_csv=bool(save_pixel_counters),
        resume=False, progress=progress if verbose else None,
    )
    part = os.path.join(output_zarr, f"{file_name}.part-{uuid.uuid4().hex[:8]}")
    try:
        start(part, options)
    except BaseException:
        shutil.rmtree(part, ignore_errors=True)
        raise
    finally:
        if bar is not None:
            bar.close()
    _put_in_place(part, output_zarr, file_name)

    path = os.path.abspath(os.path.join(output_zarr, f"{file_name}.zarr"))
    counters = {'date': [], 'original_nan_count': [], 'spatial_filled_count': [], 'temporal_filled_count': []}
    if save_pixel_counters:
        with xr.open_dataset(path, engine="zarr", chunks=None) as written:
            counters = {
                'date': written['time'].dt.strftime('%Y-%m-%d').values.tolist(),
                'original_nan_count': written['n_missing_initial'].values.tolist(),
                'spatial_filled_count': written['n_filled_spatial'].values.tolist(),
                'temporal_filled_count': written['n_filled_temporal'].values.tolist(),
            }
        if verbose:
            print_success("Pixel counters saved")

    # one dask chunk per stored block of days, so a selection reads only the blocks it needs
    ds_out = xr.open_dataset(path, engine="zarr", chunks={'time': options['chunk'][0]})[[var_name]]
    stored = ds_out[var_name]
    ds_out[var_name] = stored.copy(data=stored.data.map_blocks(_of_run, path, var_name, _stamp(path, var_name), dtype=stored.dtype))
    if 'y' in ds_out.dims:  # a projected CRS is stored as y/x; the functions return lat/lon as before
        ds_out = ds_out.rename({'y': 'lat', 'x': 'lon'})
    ds_out = ds_out.astype(np.float64).transpose('lat', 'lon', 'time')
    if verbose:
        print_success("Gap-filled snow cover saved")
    return ds_out, counters


def modis_time_series_cloud(
    mod_ds: xr.Dataset,
    myd_ds: xr.Dataset,
    mod_class_ds: xr.Dataset,
    myd_class_ds: xr.Dataset,
    dem_ds: xr.Dataset,
    output_zarr: str,
    file_name: str,
    var_name: str = 'NDSI_Snow_Cover',
    source: str = 'cloud',
    oparams_file: Optional[str] = None,
    interpolation_method: InterpolationMethod = "nearest",
    spatial_correction_method: SpatialCorrectionMethod = "old",
    verbose: bool = True,
    save_pixel_counters: bool = False,
    output_dtype: str = 'float16',
    target_crs: str = None
) -> Tuple[xr.Dataset, dict]:
    """
    Process MODIS time series and save to Zarr format.

    This is the main processing entry point for cloud data. It applies the
    6-day moving window gap-filling algorithm with Terra/Aqua fusion.

    Moving Window: 6 days total
        - 3 days before current day
        - Current day (target for gap-filling)
        - 2 days after current day

    Memory: the inputs are read one batch of days at a time (a stored time chunk, at most 64
    days; lazily, if they are Dask-backed or opened from disk) and the output is written while
    the computation runs, so memory does not grow with the length of the time series.

    Parameters
    ----------
    mod_ds : xr.Dataset
        Terra (MOD10A1) NDSI dataset (can be Dask-backed).
    myd_ds : xr.Dataset
        Aqua (MYD10A1) NDSI dataset (can be Dask-backed), or None for Terra only.
    mod_class_ds : xr.Dataset
        Terra quality class dataset (can be Dask-backed).
    myd_class_ds : xr.Dataset
        Aqua quality class dataset (can be Dask-backed), or None.
    dem_ds : xr.Dataset
        Digital Elevation Model dataset (can be Dask-backed).
    output_zarr : str
        Output directory for Zarr store.
    file_name : str
        Name for output file.
    var_name : str
        Variable name for NDSI data (default: 'NDSI_Snow_Cover').
    source : str
        Data source identifier (default: 'cloud'). Kept for backward compatibility: the
        dimensions are found by name (lat, lon, time) in any order.
    oparams_file : str, optional
        Deprecated. Kept for backward compatibility, ignored.
    interpolation_method : str
        Temporal interpolation method. One of:
        - "nearest": Forward/backward fill (fastest, default)
        - "linear": Linear interpolation
        - "cubic": Cubic spline interpolation (smoothest)
    spatial_correction_method : str
        Spatial snow correction method. One of:
        - "elevation_mean" or "old": Mean snow elevation method (recommended)
        - "neighbor_based" or "new": Checks surrounding pixels above 1000m
        - "none": No spatial correction applied
    verbose : bool
        Print progress messages. Default True.
    save_pixel_counters : bool
        Save pixel counters to CSV. Default False.
    output_dtype : str
        Data type of the stored output: 'float16' (default), 'float32', or 'float64'.
        'uint8' is accepted with 'nearest' only (whole numbers 0-100, 255 = missing).
    target_crs : str, optional
        Coordinate reference system of the grid (default: EPSG:4326).

    Returns
    -------
    Tuple[xr.Dataset, dict]
        Processed NDSI dataset, dims (lat, lon, time): the values of the saved file as
        float64, read lazily from disk, so the file must stay in place until they are used;
        `.load()` gives a dataset of its own, to change in place or to save over that file; and
        the counters dictionary (empty lists unless save_pixel_counters).
    """
    # Validate output dtype (rejects integer types), interpolation and spatial correction methods
    output_dtype = _validate_output_dtype(output_dtype)
    interpolation_method, spatial_correction_method = _validate_methods(interpolation_method, spatial_correction_method)
    _validate_uint8(output_dtype, interpolation_method)
    return _from_datasets(
        mod_ds, myd_ds, mod_class_ds, myd_class_ds, dem_ds, output_zarr, file_name, roi_name=os.path.basename(file_name),
        var_name=var_name, interpolation_method=interpolation_method,
        spatial_correction_method=spatial_correction_method, verbose=verbose,
        save_pixel_counters=save_pixel_counters, output_dtype=output_dtype, target_crs=target_crs,
    )


def _from_datasets(mod_ds, myd_ds, mod_class_ds, myd_class_ds, dem_ds, output_zarr, file_name, *,
                   roi_name, var_name, verbose, **options):
    """Gap-fill datasets held by xarray (`modis_time_series_cloud`, options already validated).
    `roi_name` is the name of the study area written in the metadata."""
    output_zarr, file_name = _place(output_zarr, file_name)
    _refuse_own_input(output_zarr, file_name, [
        d.encoding.get('source') for d in (mod_ds, myd_ds, mod_class_ds, myd_class_ds, dem_ds) if d is not None
    ])
    if var_name not in mod_ds:
        raise ValueError(f"Terra dataset does not contain variable '{var_name}'.")
    sensors = [(mod_ds[var_name], mod_class_ds[CLASS_VAR])]
    if myd_ds is None:
        # Dates before July 2002: the algorithm proceeds unchanged, on Terra only
        if verbose:
            print_warning("Aqua data not available for this date range - using Terra only")
    else:
        if var_name not in myd_ds:
            raise ValueError(f"Aqua dataset does not contain variable '{var_name}'.")
        sensors.append((myd_ds[var_name], myd_class_ds[CLASS_VAR]))
        mod_shape, myd_shape = ([s.sizes[d] for d in ('lat', 'lon')] for s in (mod_ds, myd_ds))
        if mod_shape != myd_shape:
            raise ValueError(
                f"Terra and Aqua spatial dimensions do not match: "
                f"Terra {tuple(mod_shape)} vs Aqua {tuple(myd_shape)}"
            )

    # DEM as (lat, lon); a time dimension, if present, is a singleton from Earth Engine
    dem = dem_ds['elevation']
    if 'time' in dem.dims:
        dem = dem.isel(time=0)
    dem = np.ascontiguousarray(dem.transpose('lat', 'lon').values, dtype=np.float64)
    lat, lon = (np.ascontiguousarray(mod_ds[c].values, dtype=np.float64) for c in ('lat', 'lon'))
    # the series runs from the first Terra date given to the last one given
    terra_times = mod_ds['time'].values.astype('datetime64[s]').astype(np.int64)
    terra_times = np.sort(terra_times[(terra_times >= terra_times[0]) & (terra_times <= terra_times[-1])]).tolist()
    if not terra_times:
        raise ValueError("The first Terra date comes after the last one: give the days in the order of their dates.")

    if verbose:
        print_info("Applying spatio-temporal gap-filling algorithm...")

    def start(folder, options):
        return _core.run_feed(
            _feed(sensors), lat, lon, dem, terra_times, len(sensors) == 2,
            _window(sensors[0][0], len(sensors)), folder, "result", options,
        )

    return _gap_fill(start, output_zarr, file_name, roi_name=roi_name, var_name=var_name, verbose=verbose, grid=(lat, lon), **options)


def process_modis_ndsi_cloud(
    project_name: str,
    shapefile_path: str,
    start_date: str,
    end_date: str,
    output_path: str,
    file_name: Optional[str] = None,
    crs: str = "EPSG:4326",
    save_original_data: bool = False,
    terra_file_name: str = "MOD",
    aqua_file_name: str = "MYD",
    dem_file_name: str = "DEM",
    interpolation_method: InterpolationMethod = "nearest",
    spatial_correction_method: SpatialCorrectionMethod = "old",
    save_pixel_counters: bool = False,
    verbose: bool = True,
    output_dtype: str = 'float16'
) -> Tuple[xr.Dataset, dict]:
    """
    Complete cloud processing pipeline for MODIS NDSI data from Google Earth Engine.

    This is the main entry point for processing MODIS snow cover data. It handles:
    1. Loading data from Google Earth Engine (with server-side reprojection)
    2. Date validation against MODIS data availability (2000-02-24 onwards)
    3. Clipping to study area
    4. Gap-filling using 6-day moving window (3 before + current + 2 after)
    5. Terra/Aqua sensor fusion
    6. Elevation-based snow correction
    7. Temporal interpolation
    8. Saving results to Zarr format
    9. Saving pixel counters to CSV

    Each day is downloaded once, and the computation runs while the download goes on.
    Memory does not grow with the length of the time series.

    Parameters
    ----------
    project_name : str
        Google Earth Engine project name for authentication.
    shapefile_path : str
        Path to shapefile defining the study area.
    start_date : str
        Start date in 'YYYY-MM-DD' format.
        Note: MODIS data starts from 2000-02-24. Earlier dates will be adjusted.
    end_date : str
        End date in 'YYYY-MM-DD' format.
        Note: Dates after latest available data will be adjusted.
    output_path : str
        Directory for output files.
    file_name : str, optional
        Name for output time series file. If None, defaults to
        '<shapefile_name>_NDSI' (e.g., 'study_area_NDSI').
    crs : str
        Coordinate reference system (default: 'EPSG:4326').
        Reprojection is handled on the GEE server.
    save_original_data : bool
        Save original Terra/Aqua data before processing (streamed to disk). The
        gap-filling then reads the saved copies, so nothing is downloaded twice.
    terra_file_name : str
        Name for Terra data file if saving.
    aqua_file_name : str
        Name for Aqua data file if saving.
    dem_file_name : str
        Name for DEM file if saving.
    interpolation_method : str
        Temporal interpolation method:
        - "nearest": Forward/backward fill (fastest)
        - "linear": Linear interpolation
        - "cubic": Cubic spline interpolation
    spatial_correction_method : str
        Spatial snow correction method:
        - "elevation_mean" or "old": Mean snow elevation method (recommended)
        - "neighbor_based" or "new": Checks surrounding pixels above 1000m
        - "none": No spatial correction
    save_pixel_counters : bool
        Save pixel counters to CSV for debugging. Default False.
    verbose : bool
        Print progress messages.
    output_dtype : str
        Data type of the stored output: 'float16' (default), 'float32', or 'float64'.
        'uint8' is accepted with 'nearest' only (whole numbers 0-100, 255 = missing).
        Float16 preserves NaN values and is sufficient for NDSI data (0-100 range).

    Returns
    -------
    Tuple[xr.Dataset, dict]
        Processed NDSI time series dataset, read lazily from the saved file (it must stay in
        place until the values are used; `.load()` gives a dataset of its own, to change in place
        or to save over that file), and pixel counters.

    Examples
    --------
    >>> from SnowMapPy import process_modis_ndsi_cloud
    >>>
    >>> result, counters = process_modis_ndsi_cloud(
    ...     project_name="my-gee-project",
    ...     shapefile_path="study_area.shp",
    ...     start_date="2020-01-01",
    ...     end_date="2020-12-31",
    ...     output_path="./output",
    ...     crs="EPSG:32629",  # UTM Zone 29N - reprojected on GEE server
    ...     interpolation_method="linear",
    ...     spatial_correction_method="elevation_mean",
    ...     save_original_data=True,
    ...     output_dtype="float16"
    ... )
    """
    from .loader import load_modis_cloud_data

    # Validate before any download
    output_dtype = _validate_output_dtype(output_dtype)
    interpolation_method, spatial_correction_method = _validate_methods(interpolation_method, spatial_correction_method)
    _validate_uint8(output_dtype, interpolation_method)

    # Default file_name to shapefile name + _NDSI
    roi_name = os.path.splitext(os.path.basename(shapefile_path))[0]
    if file_name is None:
        file_name = f"{roi_name}_NDSI"
    folder, name = _place(output_path, file_name)
    originals = [terra_file_name, f"{terra_file_name}_class", aqua_file_name, f"{aqua_file_name}_class", dem_file_name]
    if save_original_data:
        _refuse_own_input(folder, name, [os.path.join(output_path, f"{n}.zarr") for n in originals])

    if verbose:
        _banner_once()
        print_section("Processing Parameters")
        print_config("Study area", os.path.basename(shapefile_path))
        print_config("Date range", f"{start_date} to {end_date}")
        print_config("Output", f"{file_name}.zarr")
        print_config("Target CRS", crs)
        print_config("Interpolation", interpolation_method)
        print_config("Spatial correction", spatial_correction_method)
        print()

    # Load data from Google Earth Engine (reprojection happens on GEE server!)
    (ds_terra_value_clipped, ds_aqua_value_clipped,
     ds_terra_class_clipped, ds_aqua_class_clipped,
     ds_dem_clipped, roi_checker) = load_modis_cloud_data(
        project_name, shapefile_path, start_date, end_date, crs
    )

    # Standardize dimension order to (lat, lon, time) for ALL datasets
    # GEE/xee may return projected CRS data as (time, X, Y) which becomes
    # (time, lon, lat) after renaming. This must be standardized BEFORE
    # saving original data so it matches the processed output dimension order.
    spatial_dims = [d for d in ds_terra_value_clipped.dims if d != 'time']
    if list(ds_terra_value_clipped.dims).index(spatial_dims[0]) != 0 or \
       list(ds_terra_value_clipped.dims) != ['lat', 'lon', 'time']:
        target_order = ('lat', 'lon', 'time')
        ds_terra_value_clipped = ds_terra_value_clipped.transpose(*target_order)
        ds_terra_class_clipped = ds_terra_class_clipped.transpose(*target_order)
        # Only transpose Aqua if available
        if ds_aqua_value_clipped is not None:
            ds_aqua_value_clipped = ds_aqua_value_clipped.transpose(*target_order)
            ds_aqua_class_clipped = ds_aqua_class_clipped.transpose(*target_order)

        # DEM may have a singleton time dimension from GEE - squeeze it out first
        if 'time' in ds_dem_clipped.dims:
            ds_dem_clipped = ds_dem_clipped.isel(time=0, drop=True)
        # Now transpose DEM to (lat, lon)
        dem_dims = [d for d in ds_dem_clipped.dims if d in ('lat', 'lon')]
        if len(dem_dims) == 2 and list(ds_dem_clipped.dims) != ['lat', 'lon']:
            ds_dem_clipped = ds_dem_clipped.transpose('lat', 'lon')

    common = dict(
        interpolation_method=interpolation_method, spatial_correction_method=spatial_correction_method,
        verbose=verbose, save_pixel_counters=save_pixel_counters, output_dtype=output_dtype, target_crs=crs,
    )

    if not save_original_data:
        if verbose:
            print_info("Running time series analysis...")
        time_series, counters = _from_datasets(
            ds_terra_value_clipped, ds_aqua_value_clipped,
            ds_terra_class_clipped, ds_aqua_class_clipped,
            ds_dem_clipped, output_path, file_name,
            roi_name=roi_name, var_name='NDSI_Snow_Cover', **common
        )
    else:
        # Save original data (streaming to Zarr), then gap-fill from the saved copies
        if verbose:
            print_info("Saving original data...")

        # Rechunk to Zarr-compatible chunks
        n_lat = len(ds_terra_value_clipped.lat)
        n_lon = len(ds_terra_value_clipped.lon)
        n_time = len(ds_terra_value_clipped.time)
        zarr_chunks = {'lat': n_lat, 'lon': n_lon, 'time': min(64, n_time)}

        def store(name):
            return os.path.join(output_path, f"{name}.zarr")

        ds_terra_value_clipped.chunk(zarr_chunks).to_zarr(store(terra_file_name), mode="w")
        if ds_aqua_value_clipped is not None:
            ds_aqua_value_clipped.chunk(zarr_chunks).to_zarr(store(aqua_file_name), mode="w")
        ds_dem_clipped.chunk({'lat': n_lat, 'lon': n_lon}).to_zarr(store(dem_file_name), mode="w")
        ds_terra_class_clipped.chunk(zarr_chunks).to_zarr(store(f"{terra_file_name}_class"), mode="w")
        if ds_aqua_class_clipped is not None:
            ds_aqua_class_clipped.chunk(zarr_chunks).to_zarr(store(f"{aqua_file_name}_class"), mode="w")

        if verbose:
            print_success("Original data saved")
            print_info("Running time series analysis...")
            if ds_aqua_value_clipped is None:
                print_warning("Aqua data not available for this date range - using Terra only")
            print_info("Applying spatio-temporal gap-filling algorithm...")

        aqua = None if ds_aqua_value_clipped is None else (store(aqua_file_name), store(f"{aqua_file_name}_class"))

        def start(folder, options):
            return _core.run_stores(
                store(terra_file_name), store(f"{terra_file_name}_class"), aqua,
                store(dem_file_name), folder, "result", options,
            )

        grid = (ds_terra_value_clipped['lat'].values, ds_terra_value_clipped['lon'].values)
        time_series, counters = _gap_fill(start, folder, name, roi_name=roi_name, var_name='NDSI_Snow_Cover', grid=grid, **common)

    if verbose:
        print_complete("Processing complete!")

    return time_series, counters

"""
MODIS Cloud Processing: the published time loop
================================================

`process_files_array` as published (haytamelyo/SnowMapPy @ 5e13e83), kept unchanged for
existing users of that function. It is the reference the compiled core reproduces bit for
bit; `modis_time_series_cloud` and `process_modis_ndsi_cloud` (processor.py) no longer call it.

Implements a 6-day moving window algorithm for gap-filling:
    - 3 days before + current day + 2 days after
    - Terra/Aqua fusion with quality control
    - Elevation-based snow correction
    - Numba-accelerated interpolation

Authors: Haytam Elyoussfi, Hatim Bechri
"""

import os
import numpy as np
import pandas as pd
import xarray as xr
from tqdm import tqdm
from typing import Literal, Optional, Tuple

# Import optimized modules
from ..core.data_io import save_as_zarr, load_dem_and_nanmask
from ..core.temporal import interpolate_temporal, get_interpolation_methods
from ..core.quality import get_invalid_modis_classes
from ..core.utils import generate_time_series
from ..core.console import (
    print_header, print_section, print_success, print_error, 
    print_info, print_config, print_banner, print_complete,
    print_warning, suppress_warnings, green, blue, dim
)

# Suppress warnings on module load
suppress_warnings()

# Import Numba kernels for maximum performance
from .._numba_kernels import (
    merge_terra_aqua_3d,
    apply_elevation_snow_correction,
    apply_spatial_snow_correction,
    apply_old_spatial_snow_correction,
    clip_values_3d,
    apply_nanmask_3d,
    INVALID_CLASSES
)


# Type alias for interpolation methods
InterpolationMethod = Literal["nearest", "linear", "cubic"]

# Type alias for spatial correction methods
# Technical names: elevation_mean (old), neighbor_based (new), none
# Internal mapping: old/elevation_mean, new/neighbor_based, none
SpatialCorrectionMethod = Literal["old", "new", "none", "elevation_mean", "neighbor_based"]


def _prepare_dem_data(dem_ds: xr.Dataset) -> Tuple[np.ndarray, np.ndarray]:
    """
    Prepare DEM data and create nanmask.
    
    MEMORY OPTIMIZATION: Handles Dask-backed arrays by computing only
    the DEM slice needed, not the full time series if present.
    
    Parameters
    ----------
    dem_ds : xr.Dataset
        DEM dataset from Earth Engine (can be Dask-backed).
        
    Returns
    -------
    dem : np.ndarray
        2D elevation array (lat, lon).
    nanmask : np.ndarray
        2D boolean mask for invalid pixels.
    """
    # Transpose to (lat, lon, time) if needed
    if 'time' in dem_ds.dims:
        dem_ds = dem_ds.transpose('lat', 'lon', 'time')
        dem_ds = dem_ds.isel(time=0)
    
    # Get elevation data - handle Dask arrays
    dem_data = dem_ds['elevation']
    if hasattr(dem_data, 'data') and hasattr(dem_data.data, 'compute'):
        # Dask array - compute to numpy
        dem = dem_data.values.astype(np.float64)
    else:
        dem = dem_data.values.astype(np.float64)
    
    # Handle 3D case
    if dem.ndim == 3:
        dem = dem[:, :, 0]
    
    nanmask = np.isnan(dem)
    
    return dem, nanmask


def _load_or_create_nan_array(
    dataset: xr.Dataset,
    date: pd.Timestamp,
    shape: Tuple[int, int],
    var_name: str
) -> np.ndarray:
    """
    Load data for specific date or create NaN array if missing.
    
    MEMORY OPTIMIZATION: Handles both Dask-backed and numpy-backed arrays.
    For Dask arrays, only computes the specific time slice needed.
    
    This is a critical function called many times during processing.
    Optimized for fast date lookup with minimal memory footprint.
    
    Parameters
    ----------
    dataset : xr.Dataset
        Dataset containing the variable (can be Dask-backed).
    date : pd.Timestamp
        Date to extract.
    shape : tuple
        Shape of output array (lat, lon).
    var_name : str
        Variable name to extract.
        
    Returns
    -------
    np.ndarray
        Data for the date, or NaN array if date not available.
        Always returns a numpy array (not Dask).
    """
    date_str = date.strftime('%Y-%m-%d')
    
    # Fast check if date exists in dataset
    if date_str in dataset.time.values:
        data = dataset.sel(time=date_str)[var_name]
        
        # Handle Dask arrays: compute only this slice
        if hasattr(data, 'data') and hasattr(data.data, 'compute'):
            # Dask array - compute to numpy
            return data.values.astype(np.float64)
        else:
            # Already numpy
            return data.values.astype(np.float64)
    else:
        return np.full(shape, np.nan, dtype=np.float64)


def process_files_array(
    series: pd.DatetimeIndex,
    movwind: range,
    currentday_ind: int,
    mod_data: xr.Dataset,
    myd_data: xr.Dataset,
    mod_class_data: xr.Dataset,
    myd_class_data: xr.Dataset,
    dem: np.ndarray,
    nanmask: np.ndarray,
    daysbefore: int,
    daysafter: int,
    var_name: str,
    interpolation_method: InterpolationMethod = "nearest",
    spatial_correction_method: SpatialCorrectionMethod = "old",
    verbose: bool = True,
    save_pixel_counters: bool = False
) -> Tuple[np.ndarray, list, dict]:
    """
    Process MODIS time series using 6-day moving window approach with quality control.
    
    The moving window consists of 6 days:
        - 3 days BEFORE the current day
        - Current day (index 3 in window)
        - 2 days AFTER the current day
    
    This is the core processing function, heavily optimized with Numba.
    Supports both Dask-backed (lazy) and numpy-backed datasets.
    
    MEMORY OPTIMIZATION: Only the current 6-day window is materialized in RAM
    at any given time, enabling processing of multi-decade time series without
    running out of memory.
    
    Parameters
    ----------
    series : pd.DatetimeIndex
        Complete daily time series.
    movwind : range
        Moving window range (range(-3, 3) for 3 before, 2 after = 6 days total).
    currentday_ind : int
        Index of current day in the window (3 for 6-day window).
    mod_data : xr.Dataset
        Terra NDSI dataset (can be Dask-backed).
    myd_data : xr.Dataset
        Aqua NDSI dataset (can be Dask-backed).
    mod_class_data : xr.Dataset
        Terra quality class dataset (can be Dask-backed).
    myd_class_data : xr.Dataset
        Aqua quality class dataset (can be Dask-backed).
    dem : np.ndarray
        Digital Elevation Model (lat, lon).
    nanmask : np.ndarray
        Boolean mask for invalid pixels.
    daysbefore : int
        Number of days before current in window (3).
    daysafter : int
        Number of days after current in window (2).
    var_name : str
        Variable name for NDSI data.
    interpolation_method : str
        Interpolation method: "nearest", "linear", or "cubic".
    spatial_correction_method : str
        Spatial correction method:
        - "elevation_mean" or "old": Mean snow elevation method (recommended)
        - "neighbor_based" or "new": Checks surrounding pixels above 1000m
        - "none": No spatial correction
    verbose : bool
        Whether to print progress messages.
    save_pixel_counters : bool
        Whether to track pixel counters. Default False.
        
    Returns
    -------
    out_arr : np.ndarray
        Processed NDSI array (lat, lon, time).
    out_dates : list
        List of processed dates.
    counters : dict
        Dictionary with pixel counters for each date (empty if save_pixel_counters=False).
    """
    # Get dimensions
    mod_arr = mod_data[var_name].values
    lat_dim, lon_dim, _ = mod_arr.shape
    n_processed = len(series) - daysbefore - daysafter
    
    # Pre-allocate output array
    out_arr = np.empty((lat_dim, lon_dim, n_processed), dtype=np.float64)
    out_dates = []
    
    # Initialize counters dictionary
    counters = {
        'date': [],
        'original_nan_count': [],
        'spatial_filled_count': [],
        'temporal_filled_count': []
    }
    
    # Count total valid pixels inside ROI (not NaN from clipping)
    total_pixels_inside_roi = np.sum(~nanmask)
    
    # Get invalid classes as numpy array for Numba
    invalid_classes = np.array(get_invalid_modis_classes(), dtype=np.float64)
    
    # Window size
    window_size = len(movwind)
    
    # Progress bar
    iterator = range(daysbefore, len(series) - daysafter)
    if verbose:
        iterator = tqdm(iterator, desc="Processing MODIS time series")
    
    # Initialize window arrays (will be rolled efficiently)
    window_mod = None
    window_myd = None
    window_mod_class = None
    window_myd_class = None
    
    for i in iterator:
        if i == daysbefore:
            # Initialize moving window - load all window data
            window_mod = np.stack([
                _load_or_create_nan_array(mod_data, series[i + j], (lat_dim, lon_dim), var_name)
                for j in movwind
            ], axis=-1)
            window_myd = np.stack([
                _load_or_create_nan_array(myd_data, series[i + j], (lat_dim, lon_dim), var_name)
                for j in movwind
            ], axis=-1)
            window_mod_class = np.stack([
                _load_or_create_nan_array(mod_class_data, series[i + j], (lat_dim, lon_dim), 'NDSI_Snow_Cover_Class')
                for j in movwind
            ], axis=-1)
            window_myd_class = np.stack([
                _load_or_create_nan_array(myd_class_data, series[i + j], (lat_dim, lon_dim), 'NDSI_Snow_Cover_Class')
                for j in movwind
            ], axis=-1)
        else:
            # Roll window forward (efficient in-place operation)
            window_mod = np.roll(window_mod, -1, axis=2)
            window_myd = np.roll(window_myd, -1, axis=2)
            window_mod_class = np.roll(window_mod_class, -1, axis=2)
            window_myd_class = np.roll(window_myd_class, -1, axis=2)
            
            # Load new data for end of window
            window_mod[:, :, -1] = _load_or_create_nan_array(
                mod_data, series[i + daysafter], (lat_dim, lon_dim), var_name
            )
            window_myd[:, :, -1] = _load_or_create_nan_array(
                myd_data, series[i + daysafter], (lat_dim, lon_dim), var_name
            )
            window_mod_class[:, :, -1] = _load_or_create_nan_array(
                mod_class_data, series[i + daysafter], (lat_dim, lon_dim), 'NDSI_Snow_Cover_Class'
            )
            window_myd_class[:, :, -1] = _load_or_create_nan_array(
                myd_class_data, series[i + daysafter], (lat_dim, lon_dim), 'NDSI_Snow_Cover_Class'
            )
        
        # Apply DEM mask and invalid class mask to the original window arrays IN-PLACE
        # This matches the old behavior where masks persist across rolling iterations
        # Old code: window_mod[nanmask, :] = np.nan; window_mod[MOD_class_invalid] = np.nan
        
        # Apply DEM nanmask in-place (old: window_mod[nanmask, :] = np.nan)
        window_mod[nanmask, :] = np.nan
        window_myd[nanmask, :] = np.nan
        window_mod_class[nanmask, :] = np.nan
        window_myd_class[nanmask, :] = np.nan
        
        # Apply class-based invalid mask in-place (old: window_mod[MOD_class_invalid] = np.nan)
        MOD_class_invalid = np.isin(window_mod_class, invalid_classes)
        MYD_class_invalid = np.isin(window_myd_class, invalid_classes)
        window_mod[MOD_class_invalid] = np.nan
        window_myd[MYD_class_invalid] = np.nan
        
        # Merge Terra and Aqua with quality control
        # Old merge logic: MERGEind = np.isnan(window_mod) & ~np.isnan(window_myd)
        #                  NDSIFill_MERGE = np.where(MERGEind, window_myd, window_mod)
        merge_ind = np.isnan(window_mod) & ~np.isnan(window_myd)
        merged = np.where(merge_ind, window_myd, window_mod)
        
        # Get current day NDSI before interpolation
        ndsi_current = merged[:, :, currentday_ind].copy()
        
        # Count original NaN pixels INSIDE ROI (before spatial correction)
        # Only count NaN where nanmask is False (inside the shape)
        original_nan_inside_roi = np.sum(np.isnan(ndsi_current) & ~nanmask)
        
        # Apply spatial snow correction based on selected method
        # Support both technical names and legacy names
        spatial_filled = 0
        method_lower = spatial_correction_method.lower()
        if method_lower in ("new", "neighbor_based"):
            ndsi_current, spatial_filled = apply_spatial_snow_correction(
                ndsi_current, dem, window_size=5, min_elevation=1000.0
            )
        elif method_lower in ("old", "elevation_mean"):
            ndsi_current, spatial_filled = apply_old_spatial_snow_correction(
                ndsi_current, dem, threshold_elevation=1000.0
            )
        # else: "none" - no spatial correction applied
        
        # Update merged with corrected current day
        merged[:, :, currentday_ind] = ndsi_current
        
        # Set values > 100 to NaN (invalid NDSI values)
        merged = np.where(merged > 100, np.nan, merged)
        
        # Count NaN before temporal interpolation (inside ROI)
        nan_before_temporal = np.sum(np.isnan(merged[:, :, currentday_ind]) & ~nanmask)
        
        # Temporal interpolation using selected method (Numba-accelerated)
        merged = interpolate_temporal(merged, nanmask, method=interpolation_method)
        
        # Count NaN after temporal interpolation (inside ROI)
        nan_after_temporal = np.sum(np.isnan(merged[:, :, currentday_ind]) & ~nanmask)
        
        # Calculate temporal filled count
        temporal_filled = nan_before_temporal - nan_after_temporal
        
        # Clip to valid NDSI range [0, 100]
        merged = clip_values_3d(merged, 0.0, 100.0)
        
        # Extract current day result
        ndsi_final = merged[:, :, currentday_ind]
        
        # Set all pixels below 1000m elevation to 0 (no snow)
        # Snow is unlikely at low elevations, matching local processor behavior
        low_elevation_mask = dem < 1000
        ndsi_final[low_elevation_mask] = 0
        
        # Store result
        out_arr[:, :, i - daysbefore] = ndsi_final
        out_dates.append(series[i])
        
        # Store counters for this date (only if enabled)
        if save_pixel_counters:
            counters['date'].append(series[i].strftime('%Y-%m-%d'))
            counters['original_nan_count'].append(int(original_nan_inside_roi))
            counters['spatial_filled_count'].append(int(spatial_filled))
            counters['temporal_filled_count'].append(int(temporal_filled))
    
    return out_arr, out_dates, counters

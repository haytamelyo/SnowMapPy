"""
SnowMapPy - MODIS Snow Cover Processing Package
================================================

Gap-filling of daily MODIS NDSI (Normalized Difference Snow Index) snow cover from
Google Earth Engine, on a compiled core.

The algorithm is a 6-day moving window (3 days before + current + 2 days after) that
combines Terra and Aqua observations, with quality control based on the MODIS snow cover
classes, an elevation-aware spatial snow correction and temporal interpolation. Output
values are identical, bit for bit, to those of the published version.

Memory:
    - Each input day is read, masked and merged once, as it arrives
    - Memory holds one batch of input days (at most 64) and a few merged days around the
      current one, never the whole time series
    - The output is written block by block while the computation runs

Key Features:
    - Cloud processing via Google Earth Engine
    - Terra/Aqua sensor fusion with quality control
    - Temporal interpolation (nearest, linear, cubic)
    - Elevation-aware spatial snow correction (>1000m)
    - Compact Zarr output with CF/ACDD metadata
    - Interactive command-line interface
    - Automatic MODIS date validation (2000-02-24 onwards)

Quick Start:
    >>> from SnowMapPy import process_modis_ndsi_cloud
    >>> result, counters = process_modis_ndsi_cloud(
    ...     project_name="your-gee-project",
    ...     shapefile_path="study_area.shp",
    ...     start_date="2020-01-01",
    ...     end_date="2020-12-31",
    ...     output_path="./output",
    ... )

Authors: Haytam Elyoussfi, Hatim Bechri, Mostafa Bousbaa
License: MIT
Repository: https://github.com/haytamelyo/SnowMapPy
"""

# Suppress warnings early - before other imports
import warnings
warnings.filterwarnings('ignore')

from ._core import __version__
from ._lazy import lazy

__author__ = "Haytam Elyoussfi, Hatim Bechri, Mostafa Bousbaa"
__email__ = "haytam.elyoussfi@um6p.ma"
__license__ = "MIT"

__getattr__, _names = lazy(__name__, {
    # Cloud processing (main entry points)
    ".cloud": [
        'process_modis_ndsi_cloud',
        'modis_time_series_cloud',
        'process_files_array',
        'load_modis_cloud_data',
        'initialize_earth_engine',
    ],
    ".core": [
        # Data I/O
        'save_as_zarr',
        'save_as_zarr_optimized',
        'find_optimal_zarr_params',
        'load_dem_and_nanmask',
        'load_shapefile',
        'load_zarr_dataset',
        # Spatial operations
        'clip_dem_to_roi',
        'check_overlap',
        'reproject_raster',
        'reproject_shp',
        'handle_reprojection',
        # Temporal interpolation
        'interpolate_temporal',
        'get_interpolation_methods',
        'validate_interpolation_method',
        # Quality control
        'validate_modis_class',
        'get_valid_modis_classes',
        'get_invalid_modis_classes',
        'create_modis_class_mask',
        'apply_modis_quality_mask',
        # Utilities
        'extract_date',
        'generate_file_lists',
        'get_map_dimensions',
        'generate_time_series',
        # Date validation utilities
        'validate_modis_date_range',
        'MODIS_FIRST_AVAILABLE_DATE',
        'prompt_user_date_adjustment',
        # Optimal chunking utilities
        'calculate_optimal_chunks',
        'estimate_memory_for_processing',
        # Console utilities
        'suppress_warnings',
        'print_banner',
        'print_section',
        'print_config',
        'print_success',
        'print_error',
        'print_warning',
        'print_info',
        'print_complete',
    ],
    # Numba kernels of the published version, for advanced users
    "._numba_kernels": [
        'interpolate_nearest_3d',
        'interpolate_linear_3d',
        'interpolate_cubic_3d',
        'merge_terra_aqua_3d',
        'apply_elevation_snow_correction',
        'apply_spatial_snow_correction',
        'clip_values_3d',
        'apply_nanmask_3d',
        'INVALID_CLASSES',
    ],
})

__all__ = ['__version__', '__author__', *_names]

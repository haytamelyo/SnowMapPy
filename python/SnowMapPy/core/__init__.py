"""
SnowMapPy Core Module
====================

Shared functionality for MODIS NDSI data processing.

This module provides the building blocks used by both cloud and local
processing pipelines:
    - Data I/O with Zarr compression
    - Temporal gap-filling algorithms
    - Quality control using MODIS class values
    - Spatial operations and coordinate handling
    - Console utilities for colored output

Authors: Haytam Elyoussfi, Hatim Bechri
"""

from .._lazy import lazy

# submodule -> the public names it provides, resolved on first use
__getattr__, __all__ = lazy(__name__, {
    ".data_io": [
        'save_as_zarr',
        'save_as_zarr_optimized',
        'find_optimal_zarr_params',
        'load_dem_and_nanmask',
        'load_shapefile',
        'load_zarr_dataset',
        'optimal_combination',
    ],
    ".spatial": [
        'clip_dem_to_roi',
        'check_overlap',
        'reproject_raster',
        'reproject_shp',
        'handle_reprojection',
    ],
    ".temporal": [
        'interpolate_temporal',
        'get_interpolation_methods',
        'validate_interpolation_method',
        'vectorized_interpolation_griddata_parallel',
    ],
    ".quality": [
        'validate_modis_class',
        'get_valid_modis_classes',
        'get_invalid_modis_classes',
        'create_modis_class_mask',
        'apply_modis_quality_mask',
    ],
    ".utils": [
        'extract_date',
        'generate_file_lists',
        'get_map_dimensions',
        'generate_time_series',
        'validate_modis_date_range',
        'check_aqua_availability',
        'MODIS_FIRST_AVAILABLE_DATE',
        'MODIS_TERRA_FIRST_AVAILABLE_DATE',
        'MODIS_TERRA_LAST_AVAILABLE_DATE',
        'MODIS_AQUA_FIRST_AVAILABLE_DATE',
        'prompt_user_date_adjustment',
        'calculate_optimal_chunks',
        'estimate_memory_for_processing',
    ],
    ".console": [
        'suppress_warnings',
        'print_banner',
        'print_section',
        'print_config',
        'print_success',
        'print_error',
        'print_warning',
        'print_info',
        'print_complete',
        'green',
        'red',
        'blue',
        'cyan',
        'yellow',
        'white',
        'bold',
        'dim',
    ],
    ".memory": [
        'get_memory_usage_mb',
        'get_memory_usage_gb',
        'log_memory',
        'estimate_array_memory_gb',
        'estimate_dataset_memory',
        'cleanup',
        'check_memory_available',
        'MemoryTracker',
        'print_memory_summary',
    ],
})

"""
SnowMapPy Cloud Processing Module
==================================

Process MODIS snow cover data directly from Google Earth Engine.

This module handles the complete cloud processing pipeline:
    - Earth Engine authentication and data loading
    - Terra/Aqua fusion with quality control
    - Moving window gap-filling
    - Elevation-based snow correction

Authors: Haytam Elyoussfi, Hatim Bechri
Version: 2.0.0
"""

from .._lazy import lazy

# submodule -> the public names it provides, resolved on first use
__getattr__, __all__ = lazy(__name__, {
    # Main entry points, and the published time loop
    ".processor": [
        'process_modis_ndsi_cloud',
        'modis_time_series_cloud',
        'process_files_array',
    ],
    # Data loading
    ".loader": ['load_modis_cloud_data'],
    # Authentication
    ".auth": ['initialize_earth_engine'],
})

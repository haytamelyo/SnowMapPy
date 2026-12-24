"""Validate the metadata of a NEW SnowMapPy output store (the machine-checkable parts).

  python bench/check_metadata.py <out.zarr>      exit 0 = PASS, 1 = FAIL

Values are checked by compare_outputs.py; this script checks metadata and layout only.
"""
import json
import sys
from pathlib import Path

VAR = "NDSI_Snow_Cover"
INVALID_CLASSES = [200, 201, 211, 237, 239, 250, 254]
REQUIRED_GLOBAL = [
    "Conventions", "title", "summary", "keywords", "keywords_vocabulary", "id", "product_version",
    "processing_level", "source", "platform", "instrument", "history", "date_created",
    "creator_name", "institution", "references", "license", "acknowledgment",
    "geospatial_bounds", "geospatial_bounds_crs", "geospatial_lat_min", "geospatial_lat_max",
    "geospatial_lon_min", "geospatial_lon_max", "time_coverage_start", "time_coverage_end",
    "time_coverage_duration", "time_coverage_resolution",
    "snowmappy_version", "snowmappy_interpolation_method", "snowmappy_spatial_correction_method",
    "snowmappy_window_days_before", "snowmappy_window_days_after", "snowmappy_elevation_threshold_m",
    "snowmappy_invalid_class_values", "snowmappy_invalid_class_meanings", "snowmappy_merge_rule",
    "snowmappy_aqua_available", "snowmappy_roi_name", "snowmappy_roi_sha256", "snowmappy_config",
]
REMOVED_GLOBAL = ["quality_control", "elevation_threshold", "spatial_resolution", "compression",
                  "storage_format", "crs_wkt", "processing_software", "processing_software_url",
                  "moving_window_days_before", "moving_window_days_after",
                  "interpolation_method", "spatial_correction_method"]
FORBIDDEN_VAR_ATTRS = ["scale_factor", "add_offset", "_FillValue", "valid_min", "valid_max", "standard_name"]
COUNTERS = ["n_pixels_roi", "n_missing_initial", "n_filled_spatial", "n_filled_temporal"]


def check(g: dict, arrays: dict) -> list:
    """g: global attrs; arrays: {name: (attrs, dims)}."""
    p = []
    p += [f"missing global attribute {k!r}" for k in REQUIRED_GLOBAL if g.get(k) in (None, "", [])]
    p += [f"global attribute {k!r} must be removed" for k in REMOVED_GLOBAL if k in g]
    conv = str(g.get("Conventions", ""))
    if "CF-1." not in conv or "ACDD-1.3" not in conv:
        p.append(f"Conventions must name CF-1.x and ACDD-1.3, got {conv!r}")
    if g.get("snowmappy_invalid_class_values") != INVALID_CLASSES:
        p.append(f"snowmappy_invalid_class_values must be {INVALID_CLASSES}")
    if len(str(g.get("snowmappy_invalid_class_meanings", "")).split()) != len(INVALID_CLASSES):
        p.append("snowmappy_invalid_class_meanings must have one word per class value")
    try:
        cfg = json.loads(g.get("snowmappy_config", ""))
        if any("project" in k.lower() or "credential" in k.lower() or "key" in k.lower() for k in cfg):
            p.append("snowmappy_config must not contain project ids, keys or credentials")
    except (TypeError, ValueError):
        p.append("snowmappy_config must be a JSON string")
    for k in ("geospatial_lat_min", "geospatial_lat_max"):
        if isinstance(g.get(k), (int, float)) and not -90 <= g[k] <= 90:
            p.append(f"{k} = {g[k]} is not a latitude in degrees")
    for k in ("geospatial_lon_min", "geospatial_lon_max"):
        if isinstance(g.get(k), (int, float)) and not -180 <= g[k] <= 180:
            p.append(f"{k} = {g[k]} is not a longitude in degrees")

    if VAR not in arrays:
        return p + [f"data variable {VAR!r} missing"]
    va, vdims = arrays[VAR]
    p += [f"{VAR}: attribute {k!r} must not be set" for k in FORBIDDEN_VAR_ATTRS if k in va]
    p += [f"{VAR}: missing attribute {k!r}" for k in ("long_name", "units", "valid_range", "grid_mapping", "coverage_content_type") if k not in va]
    if va.get("grid_mapping") and va["grid_mapping"] not in arrays:
        p.append(f"{VAR}: grid_mapping {va['grid_mapping']!r} has no variable")
    if vdims and vdims[0] != "time":
        p.append(f"{VAR}: dims {vdims} should be (time, y, x)")
    if vdims and set(vdims[1:]) not in ({"lat", "lon"}, {"y", "x"}):
        p.append(f"{VAR}: spatial dims must be lat/lon (geographic) or y/x (projected), got {vdims[1:]}")
    if "gap_fill_flag" in va.get("ancillary_variables", "") and "gap_fill_flag" not in arrays:
        p.append("ancillary_variables names gap_fill_flag but it is not written")
    if "gap_fill_flag" in arrays:
        fa = arrays["gap_fill_flag"][0]
        if "flag_values" not in fa or "flag_meanings" not in fa:
            p.append("gap_fill_flag needs flag_values and flag_meanings")
    present = [c for c in COUNTERS if c in arrays]
    if present and len(present) != len(COUNTERS):
        p.append(f"counters must be written together: missing {sorted(set(COUNTERS) - set(present))}")
    for name, (a, dims) in arrays.items():
        if name in ("lat", "y") and a.get("axis") != "Y" or name in ("lon", "x") and a.get("axis") != "X":
            p.append(f"{name}: axis attribute missing or wrong")
        if name == "time" and (a.get("axis") != "T" or "since" not in str(a.get("units", ""))):
            p.append("time: needs axis T and CF units '<unit> since <date>'")
    return p


def read(path: Path) -> tuple[dict, dict]:
    import zarr
    grp = zarr.open_group(str(path), mode="r")
    arrays = {}
    for name, arr in grp.arrays():
        attrs = dict(arr.attrs)
        if arr.dtype.kind in "iu":
            # An integer array has no NaN: `_FillValue` is how readers know its missing value
            # (the opt-in uint8 output). The ban on `_FillValue` is for float arrays.
            attrs.pop("_FillValue", None)
        dims = getattr(arr.metadata, "dimension_names", None) or attrs.get("_ARRAY_DIMENSIONS")
        arrays[name] = (attrs, list(dims) if dims else None)
    return dict(grp.attrs), arrays


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    problems = check(*read(Path(sys.argv[1])))
    for x in problems:
        print("META", x)
    print("PASS" if not problems else f"FAIL ({len(problems)} problem(s))")
    sys.exit(1 if problems else 0)

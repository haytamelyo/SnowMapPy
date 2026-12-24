# CLI Reference

SnowMapPy installs the `snowmappy` command, so you can process data without writing Python code.

---

## Overview

`snowmappy` does the whole job: it downloads MODIS Terra, Aqua and the DEM from Google Earth Engine, gap-fills them and writes a Zarr store. You can use it in three ways:

| Command | Use |
|---------|-----|
| `snowmappy` | Interactive wizard that asks for each setting (recommended for a first run) |
| `snowmappy -p PROJECT -s SHAPEFILE --start DATE --end DATE -o OUTPUT [options]` | Command-line mode, for scripts and batch runs |
| `snowmappy mcp [--allow-dir FOLDER]... [--jobs FOLDER]` | MCP server for an AI assistant |

```bash
# All options
snowmappy --help

# Version (prints "SnowMapPy v1.0.0")
snowmappy --version
```

The wizard and command-line mode both call [`process_modis_ndsi_cloud`](api/cloud.md). Given the same settings, the command and the Python function write the same values.

!!! note "Earth Engine sign-in"
    Before your first run, sign in once with `earthengine authenticate` (see [Google Earth Engine Setup](gee-setup.md)). After that, give the Cloud project registered for Earth Engine with `-p`. The project name is never written into the output.

---

## Commands

### Interactive mode

Run `snowmappy` with no arguments to start the wizard:

```bash
snowmappy
```

The wizard asks for:

1. **Earth Engine project name**, for example `ee-myproject`.
2. **Shapefile**: the path to a `.shp` file.
3. **Start date** and **end date** in `YYYY-MM-DD` format (defaults `2020-01-01` and `2020-12-31`). The start date must come before the end date.
4. **Output directory** (default `./`) and **output filename** without extension (default `<shapefile name>_NDSI`).
5. **Interpolation method** (default `nearest`).
6. **Spatial correction method** (default `elevation_mean`).
7. **Advanced options** (optional): save the original Terra/Aqua data, save the pixel counters to CSV, and change the coordinate reference system (default `EPSG:4326`).

Next, the wizard shows a summary and asks for confirmation before it starts. Press ++ctrl+c++ to cancel at any point. During a download, the run stops once the days being downloaded have arrived; on Windows, while the sign-in waits for the browser, once the browser answers.

!!! info
    The wizard always stores `float16`, the default. To choose another stored type, use command-line mode with `--output-dtype`.

### Command-line mode

Any argument other than `mcp`, `--help` or `--version` switches `snowmappy` to command-line mode, and then all five required options must be given:

```bash
snowmappy -p PROJECT -s SHAPEFILE --start DATE --end DATE -o OUTPUT [options]
```

#### Required Options

| Option | Description |
|--------|-------------|
| `-p`, `--project PROJECT` | Google Cloud project registered for Earth Engine |
| `-s`, `--shapefile SHAPEFILE` | Path to the study area shapefile (`.shp`) |
| `--start START` | Start date (`YYYY-MM-DD`) |
| `--end END` | End date (`YYYY-MM-DD`) |
| `-o`, `--output OUTPUT` | Output directory |

`--start` and `--end` have no short form. MODIS Terra data run from 2000-02-24 to 2026-12-01, and Aqua data begin on 2002-07-04. If the start date is earlier than 2000-02-24, or the end date is later than the latest available image, the dates are adjusted. Before 2002-07-04 the run uses Terra only, and after 2026-12-01 Aqua only.

#### Optional Options

| Option | Default | Description |
|--------|---------|-------------|
| `-n`, `--name NAME` | `<shapefile name>_NDSI` | Name of the output store, without `.zarr` |
| `-i`, `--interpolation` | `nearest` | Temporal interpolation: `nearest`, `linear` or `cubic` |
| `--spatial-correction` | `elevation_mean` | Spatial correction: `elevation_mean`, `neighbor_based` or `none` |
| `--crs CRS` | `EPSG:4326` | Coordinate reference system of the output. Earth Engine reprojects the data on its server |
| `--output-dtype` | `float16` | Stored data type: `float16`, `float32`, `float64` or `uint8` (`uint8` only with `-i nearest`) |
| `--save-original` | off | Also save the original Terra, Aqua and DEM data as Zarr stores |
| `--save-counters`, `--export-counters-csv` | off | Also write the pixel counters to `<name>_pixel_counters.csv` (the two flags are the same) |
| `--version` | | Print the version and exit |
| `-h`, `--help` | | Print the help and exit |

**`--output-dtype uint8`** is opt-in. It stores whole numbers from 0 to 100, with 255 for missing pixels (`_FillValue: 255`, so xarray reads them back as NaN). On three real outputs the store is 10 to 16 % smaller than with `float16`, and the values are the same. It is only accepted with `-i nearest`: with `linear` or `cubic` the run is refused before any download. If the result holds a value that is not a whole number, the run stops with an error: nothing is rounded. `float16` remains the default.

**`--save-original`** streams the original data to Zarr as they arrive. Gap-filling then reads these saved copies, so nothing is downloaded twice.

#### Output Files

All files go into the `-o` directory:

| File | When |
|------|------|
| `<name>.zarr` | Always. `NDSI_Snow_Cover` with dimensions `(time, lat, lon)`, or `(time, y, x)` for a projected `--crs`, plus the pixel counters `n_pixels_roi`, `n_missing_initial`, `n_filled_spatial` and `n_filled_temporal` |
| `<name>_pixel_counters.csv` | With `--save-counters`. Columns `date`, `original_nan_count`, `spatial_filled_count`, `temporal_filled_count` |
| `MOD.zarr`, `MOD_class.zarr`, `DEM.zarr` | With `--save-original` |
| `MYD.zarr`, `MYD_class.zarr` | With `--save-original`, when Aqua data exist for the dates |

Open the result with `xarray.open_zarr("<output>/<name>.zarr")`. For the layout and attributes of the store, see [Output Formats](user-guide/output.md).

#### Examples

**Basic usage:**

```bash
snowmappy -p ee-myproject -s ./roi.shp --start 2020-01-01 --end 2020-12-31 -o ./output
```

This writes `./output/roi_NDSI.zarr`.

**Full options:**

```bash
snowmappy \
    --project ee-myproject \
    --shapefile study_area.shp \
    --start 2015-10-01 \
    --end 2020-09-30 \
    --output ./output \
    --name snow_cover_multiyear \
    --interpolation linear \
    --spatial-correction neighbor_based \
    --crs EPSG:32629 \
    --output-dtype float32 \
    --save-original \
    --save-counters
```

**Short form, with the smaller `uint8` store:**

```bash
snowmappy \
    -p ee-myproject \
    -s study_area.shp \
    --start 2020-01-01 \
    --end 2020-12-31 \
    -o ./output \
    -i nearest \
    --output-dtype uint8
```

---

### `snowmappy mcp`

`snowmappy mcp` starts an MCP (Model Context Protocol) server on standard input and output. An AI assistant that supports MCP can use it to start and follow gap-filling runs and to read their results. You do not run this command in a terminal yourself: the assistant's host starts it from its configuration.

```bash
snowmappy mcp [--allow-dir FOLDER]... [--jobs FOLDER]
```

#### Options

| Option | Default | Description |
|--------|---------|-------------|
| `--allow-dir FOLDER` | `SnowMapPy` in your home folder (created if missing) | A folder whose files the assistant may read and write. Repeat the option to allow more folders. Shapefiles, saved inputs and results must be inside one of them |
| `--jobs FOLDER` | `SNOWMAPPY_JOBS` if set; otherwise `%LOCALAPPDATA%\SnowMapPy\jobs` on Windows and `~/.local/share/SnowMapPy/jobs` elsewhere | The folder where runs are kept |

`snowmappy mcp --help` prints these options. `python -P -m SnowMapPy.mcp` takes the same options and starts a little faster, because it skips the imports of the command line (`-P` keeps Python from loading modules out of the folder the server is started in). An `--allow-dir` folder that is not there (a drive that is not connected) is left out until the next start, with a line on standard error. When none of them is there, the server starts all the same and tells the assistant so. An unknown option ends it with an error.

#### Host Configuration

Add the server to the MCP configuration of the assistant's host:

```json
{
  "mcpServers": {
    "snowmappy": {
      "command": "snowmappy",
      "args": ["mcp", "--allow-dir", "/path/to/folder"]
    }
  }
}
```

If SnowMapPy is installed in a virtual environment, set `command` to the full path of that environment's `snowmappy` (`.venv/bin/snowmappy`, or `.venv\Scripts\snowmappy.exe` on Windows). In JSON, each backslash of a Windows path must be doubled.

#### Tools

| Tool | What it does |
|------|--------------|
| `describe_options` | Lists the settings a run accepts, their defaults and the allowed folders |
| `auth_status` | Says whether runs can download from Earth Engine. Does not reveal the account or the project |
| `validate_job` | Checks a run without starting it, and reports the days it would read, the first and last day of its result (and the grid, for saved inputs) |
| `start_job` | Starts a run in its own process and returns a job id at once |
| `job_status` | State and progress of a run, with the error if it failed |
| `cancel_job` | Stops a run, also one that is still connecting to Earth Engine. The days already saved stay on disk |
| `resume_job` | Continues a cancelled, failed or interrupted run from its last saved day, with the same result as an uninterrupted run |
| `list_jobs` | The 50 most recent runs whose result is in the allowed folders, or those in one state |
| `summarize_output` | A result in numbers: grid, days, size on disk and, month by month, the mean NDSI snow cover, the share of the area under snow, the snowiest day and how many gaps were filled |
| `preview_image` | One day of a result as a PNG picture |
| `pixel_series` | The values of one pixel, given by longitude and latitude, day by day, with the number of days that have a value and of days under snow |
| `inspect_metadata` | The attributes written in a result |

#### Limits

- The assistant can only use paths inside the allowed folders. Paths are checked on their real location, so `..` and links cannot lead out of these folders.
- An existing result is replaced only when the assistant explicitly asks to overwrite it.
- Each run computes in its own process and is kept in the jobs folder, so it keeps going if the host closes. A host that ends every program it started ends the run too: it is then `interrupted`, and `resume_job` continues it from its last saved day. One run computes at a time, and the others wait in a queue.
- A result belongs to the run that makes it: a second run into the same store is refused until the first has ended.
- Runs whose result lies outside the allowed folders, such as your own runs kept elsewhere, are not shown to the assistant.
- Answers are summaries and small pictures, never raw arrays.
- `summarize_output` and `pixel_series` count snow from an NDSI snow cover of 40 up, the usual threshold. The assistant can use another one: 20 is recommended for Morocco.
- The tools that read results (`summarize_output`, `preview_image`, `pixel_series`, `inspect_metadata`) read a result on a latitude and longitude grid, stored as `(time, lat, lon)`: one of the server's runs, or one of `snowmappy` with the default `--crs`. A result written with a projected `--crs`, or by SnowMapPy 0.0.1, is refused.

#### Earth Engine Sign-In

A run from a shapefile and dates downloads from Earth Engine with the same sign-in as `snowmappy` and the Python functions. Sign in once, and choose your Cloud project, since the server has no `-p` option:

```bash
earthengine authenticate
earthengine set_project your-gee-project
```

The `auth_status` tool says whether both are done, without giving the assistant your account or your project. An assistant can never sign in for you.

The server reaches Google through the proxy named in `HTTPS_PROXY`, or on Windows through the one set in the system's network settings, and accepts the certificates your computer trusts, as some institutions' networks need. A proxy given only as a setup script (PAC file) is not read: set `HTTPS_PROXY` then.

!!! note "Runs from saved inputs"
    A run can also read inputs saved earlier with `--save-original` and the default `--crs` (EPSG:4326): the folder that holds `MOD.zarr`, `MOD_class.zarr` and `DEM.zarr`, plus `MYD.zarr` and `MYD_class.zarr` when Aqua data exist. Such a run needs no sign-in. Inputs saved with another `--crs` are refused.

---

## Interpolation Methods

| Value | CLI Flag | Description |
|-------|----------|-------------|
| Nearest | `-i nearest` | The closest earlier valid observation; a later one only when no earlier one is valid (default) |
| Linear | `-i linear` | Linear interpolation between valid observations |
| Cubic | `-i cubic` | Catmull-Rom cubic curve through the valid observations (smoothest) |

The Python functions take the same names (`interpolation_method="nearest"` and so on). For details, see [Interpolation Methods](user-guide/interpolation.md).

---

## Spatial Correction Methods

| Value | CLI Flag | Python value | Description |
|-------|----------|--------------|-------------|
| Elevation Mean | `--spatial-correction elevation_mean` | `"elevation_mean"` or `"old"` | Sets a missing pixel to full snow (100) when it lies above the mean elevation of the day's full-snow pixels. Skipped on days with too many missing pixels above 1000 m or too few full-snow pixels (default) |
| Neighbor-Based | `--spatial-correction neighbor_based` | `"neighbor_based"` or `"new"` | Sets a missing pixel at or above 1000 m to full snow (100) when it lies above the mean elevation of the full-snow pixels around it |
| None | `--spatial-correction none` | `"none"` | No spatial correction |

`--spatial-correction` has no short form. For details, see [Spatial Correction](user-guide/spatial-correction.md).

---

## Batch Processing with Shell Scripts

Process multiple years:

=== "Bash (Linux/macOS)"
    ```bash
    #!/bin/bash
    PROJECT="ee-myproject"
    SHAPEFILE="study_area.shp"
    OUTPUT="./output"

    for YEAR in {2015..2020}; do
        echo "Processing $YEAR..."
        snowmappy \
            -p "$PROJECT" \
            -s "$SHAPEFILE" \
            --start "${YEAR}-01-01" \
            --end "${YEAR}-12-31" \
            -o "$OUTPUT" \
            -n "snow_cover_${YEAR}"
    done
    ```

=== "PowerShell (Windows)"
    ```powershell
    $PROJECT = "ee-myproject"
    $SHAPEFILE = "study_area.shp"
    $OUTPUT = "./output"

    2015..2020 | ForEach-Object {
        Write-Host "Processing $_..."
        snowmappy `
            -p $PROJECT `
            -s $SHAPEFILE `
            --start "$_-01-01" `
            --end "$_-12-31" `
            -o $OUTPUT `
            -n "snow_cover_$_"
    }
    ```

Each year gets its own store (`snow_cover_2015.zarr`, `snow_cover_2016.zarr` and so on). Each run uses the first 3 and the last 2 days of its input series only as window padding, so they are not in that run's output (see [Algorithm Overview](user-guide/algorithm.md)): separate runs per year leave these days out at every year boundary. For one continuous series, make a single run over the whole period; memory does not grow with the number of days.

---

## Environment Variables

`snowmappy` reads no environment variables of its own, so give the project and the output directory on every call. The Earth Engine credentials are the ones saved by `earthengine authenticate`.

| Variable | Description |
|----------|-------------|
| `SNOWMAPPY_JOBS` | `snowmappy mcp` only: the folder of runs when `--jobs` is not given |

---

## Exit Codes

| Code | Meaning |
|------|---------|
| 0 | Success, or the wizard was declined at the confirmation step |
| 1 | Error: a required option is missing, the shapefile was not found, a date is not in `YYYY-MM-DD` format, processing failed (the message is printed), the wizard was cancelled with ++ctrl+c++, or the wizard's start date was not before its end date |
| 2 | Invalid command line: an unknown option, an option without its value, or a value that is not one of the choices |

`snowmappy mcp` exits with 1 and a message for an unknown option or an option without its folder.

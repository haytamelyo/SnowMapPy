# Google Earth Engine Setup

Detailed guide for configuring Google Earth Engine with SnowMapPy.

---

## Overview

SnowMapPy reads its input from Google Earth Engine (GEE):

| Data | Earth Engine asset | Bands used |
|------|--------------------|------------|
| MODIS Terra daily snow cover | `MODIS/061/MOD10A1` | `NDSI_Snow_Cover`, `NDSI_Snow_Cover_Class` |
| MODIS Aqua daily snow cover | `MODIS/061/MYD10A1` | `NDSI_Snow_Cover`, `NDSI_Snow_Cover_Class` |
| SRTM elevation | `USGS/SRTMGL1_003` | `elevation` |

Earth Engine reprojects the data to the coordinate system you ask for and limits them to the extent of your study area on Google's servers; SnowMapPy then downloads each day once and gap-fills it while the download goes on. You do not need to download or store the MODIS archive yourself.

The SRTM elevation covers the land between 56° S and 60° N. A pixel beyond these latitudes has no elevation, and SnowMapPy gives it no value.

MODIS Terra data run from 2000-02-24 to 2026-12-01, and Aqua data start on 2002-07-04; before 2002-07-04 the run uses Terra only, and after 2026-12-01 Aqua only. A start date before 2000-02-24 is moved to that day, and an end date after the latest available image is moved back to it.

To use Earth Engine, SnowMapPy needs two things from you:

1. a **Google Cloud project registered for Earth Engine**, whose ID you pass as `project_name` (Python) or `-p` / `--project` (command line);
2. **saved Earth Engine credentials** on your machine, created once with `earthengine authenticate` (or `ee.Authenticate()` in Python).

SnowMapPy has no sign-in command of its own: it uses earthengine-api's.

---

## Creating a GEE Account

### Step 1: Register for Earth Engine

1. Visit [earthengine.google.com](https://earthengine.google.com/)
2. Click **Get Started** and sign in with your Google account
3. Select your intended use:
    - **Noncommercial** - research, education, nonprofit work
    - **Commercial** - business applications (paid)

!!! success "Free for Research"
    
    Earth Engine is free for research, education, and nonprofit use. Commercial use is paid.

### Step 2: Accept Terms of Service

Accept the Earth Engine Terms of Service when asked during registration.

---

## Creating a Cloud Project

SnowMapPy needs the ID of a Google Cloud project registered for Earth Engine, not just a Google account.

### Step 1: Access Google Cloud Console

1. Go to [console.cloud.google.com](https://console.cloud.google.com/)
2. Sign in with your Google account

### Step 2: Create a Project

1. Click the project dropdown at the top of the page
2. Click **New Project**
3. Enter a project name (e.g., `my-snow-analysis`)
4. Note the **Project ID** - this is what you'll use in SnowMapPy

!!! warning "Project ID vs Project Name"
    
    The **Project ID** is a unique identifier (e.g., `my-snow-analysis-12345`) and cannot be changed. The **Project Name** is just a display label. SnowMapPy needs the ID.

### Step 3: Enable the Earth Engine API

1. In the Cloud Console, go to **APIs & Services** > **Library**
2. Search for "Earth Engine API"
3. Click **Enable**

### Step 4: Register the Project for Earth Engine

Register the project for Earth Engine use (noncommercial or commercial) on the [Earth Engine registration page](https://console.cloud.google.com/earth-engine/configuration), choosing the project you created. A project that is not registered is refused by Earth Engine.

---

## Authentication Methods

### Interactive Authentication (Recommended)

On your own computer, sign in once with earthengine-api's command:

```bash
earthengine authenticate
```

or from Python:

```python
import ee

ee.Authenticate()
```

This will:

1. Open a browser window
2. Ask you to sign in to Google
3. Request permission to access Earth Engine
4. Save credentials locally

Run it again with `earthengine authenticate --force` to sign in with another account. On a machine without a browser, such as a remote server, see the options in the [Earth Engine authentication guide](https://developers.google.com/earth-engine/guides/auth).

!!! info "Credentials Location"
    
    Credentials are stored at:
    
    - **Windows**: `%USERPROFILE%\.config\earthengine\credentials`
    - **Linux/macOS**: `~/.config/earthengine/credentials`

### Service Accounts and Automated Workflows

`process_modis_ndsi_cloud` and the `snowmappy` command initialize Earth Engine themselves at the start of every run: they call `ee.Initialize` with your project and no explicit credentials, so earthengine-api uses the credentials it finds by itself, such as the ones saved by `earthengine authenticate`. Credentials that your script passes to its own earlier `ee.Initialize(credentials, ...)` call, such as service-account credentials, are replaced by that call: neither has a parameter to take them.

For servers and scheduled jobs, set up credentials that earthengine-api finds by itself; the [Earth Engine authentication guide](https://developers.google.com/earth-engine/guides/auth) describes the sources it checks.

!!! danger "Protect Your Keys"
    
    Never commit credentials or service account keys to version control. Use environment variables or secret management systems in production.

---

## Using with SnowMapPy

### Basic Initialization

SnowMapPy initializes Earth Engine automatically when you give it a project ID:

```python
from SnowMapPy import process_modis_ndsi_cloud

result, counters = process_modis_ndsi_cloud(
    project_name="your-project-id",  # Cloud project registered for Earth Engine
    shapefile_path="study_area.shp",
    start_date="2020-01-01",
    end_date="2020-12-31",
    output_path="./output"
)
```

On the command line, the project ID goes to `-p` / `--project`:

```bash
snowmappy -p your-project-id -s study_area.shp --start 2020-01-01 --end 2020-12-31 -o ./output
```

### Manual Initialization

To check a project before a long run, call the function SnowMapPy uses at the start of every run:

```python
from SnowMapPy import initialize_earth_engine

# Returns True when Earth Engine is ready for this project
if initialize_earth_engine("your-project-id"):
    print("Earth Engine is ready")
```

It returns `False` and prints the reason when the project cannot be used.

---

## Troubleshooting

### Common Errors

??? failure "Failed to initialize Earth Engine"
    
    **Cause**: SnowMapPy could not initialize Earth Engine with your project. The lines printed just before this error give the reason, for example a sign-in that was not completed or a project that is not registered for Earth Engine.
    
    **Solution**:
    ```bash
    earthengine authenticate
    ```
    then run again. If the error stays, check the project as described below.

??? failure "Earth Engine API has not been enabled"
    
    **Cause**: The Earth Engine API is not enabled for your project.
    
    **Solution**:

    1. Go to [Google Cloud Console](https://console.cloud.google.com/)
    2. Select your project
    3. Go to **APIs & Services** > **Library**
    4. Search for "Earth Engine API"
    5. Click **Enable**

??? failure "Project not found or not registered for Earth Engine"
    
    **Cause**: Invalid project ID, a project that is not registered for Earth Engine, or insufficient permissions.
    
    **Solution**:

    1. Verify the project ID (not the display name) in Google Cloud Console
    2. Ensure you have access to the project
    3. Check that the project is active (not deleted) and [registered for Earth Engine](https://console.cloud.google.com/earth-engine/configuration)

??? failure "Quota exceeded"
    
    **Cause**: You've hit Earth Engine usage limits.
    
    **Solution**:

    - Process shorter time periods
    - Use smaller study areas
    - Wait for the quota to reset and run again

### Verify Your Setup

Run this test to verify everything is configured correctly:

```python
import ee
from SnowMapPy import initialize_earth_engine

# Initialize, as SnowMapPy does at the start of a run
if initialize_earth_engine("your-project-id"):
    # Check that the MODIS Terra collection and the bands SnowMapPy uses are reachable
    bands = ee.ImageCollection("MODIS/061/MOD10A1").first().bandNames().getInfo()
    print("NDSI_Snow_Cover" in bands and "NDSI_Snow_Cover_Class" in bands)
```

Expected output (last line):

```text
True
```

---

## Next Steps

Once GEE is configured:

- [Quick Start](quickstart.md) - Run your first analysis
- [User Guide](user-guide/index.md) - Learn advanced features

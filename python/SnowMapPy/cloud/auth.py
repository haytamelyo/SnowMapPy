"""
Google Earth Engine Authentication
===================================

Handle GEE authentication and session initialization with proper
error handling and re-authentication support.

Authors: Haytam Elyoussfi, Hatim Bechri
"""

import ee
from google.auth.exceptions import TransportError

from ..core.console import _redact


def _initialize(project_name):
    # Without a time limit, a request that never gets an answer waits forever. With one, it fails
    # after 5 minutes without an answer (earthengine-api 0.1.404 and later try it again, up to 5
    # times). The
    # limit is set before ee.Initialize, so its own requests have it too, and a limit already set
    # is kept. earthengine-api reads this private setting when the sign-in builds its client.
    if hasattr(ee.data, '_get_state'):  # earthengine-api 1.6.12 and later
        state = ee.data._get_state()
        state.deadline_ms = state.deadline_ms or 300_000
    else:  # earlier versions
        ee.data._deadline_ms = getattr(ee.data, '_deadline_ms', 0) or 300_000
    ee.Initialize(project=project_name, opt_url='https://earthengine-highvolume.googleapis.com')


def initialize_earth_engine(project_name, force_auth=False):
    """
    Initialize Google Earth Engine with project authentication.
    
    Handles three scenarios:
        1. Already authenticated with correct project - use existing session
        2. Authenticated but different project - re-initialize
        3. Not authenticated - trigger browser authentication flow
    
    Args:
        project_name: GEE project ID (e.g., 'ee-myproject')
        force_auth: Force re-authentication even if already initialized
    
    Returns:
        True if initialization successful, False otherwise
    """
    from ..core.console import print_success, print_info, print_error
    
    # Check if already initialized
    try:
        if not force_auth:
            # Try to use existing credentials
            _initialize(project_name)
            print_success("Earth Engine initialized")
            return True
    except ee.EEException:
        # Not initialized or wrong project, continue to authentication
        pass
    except (OSError, TransportError) as e:
        # no answer or no connection (signing in again would not help)
        print_error(f"Could not reach Earth Engine: {_redact(e, project_name)}")
        return False
    except Exception:
        pass
    
    # Need to authenticate
    print_info("Authenticating with Google Earth Engine...")
    print_info("Follow the sign-in steps in your browser or notebook.")
    print()
    
    try:
        # earthengine-api picks the sign-in flow that suits this environment
        ee.Authenticate(force=force_auth)
        
        # Initialize after authentication
        _initialize(project_name)
        
        print_success("Earth Engine authenticated and initialized")
        return True
        
    except ee.EEException as e:
        error_msg = str(e)
        
        if "not registered" in error_msg.lower() or "not found" in error_msg.lower():
            print_error("The Cloud project was not found or is not registered for Earth Engine.")
            print_error("Please verify your project ID at: https://console.cloud.google.com/")
            print_error("Make sure Earth Engine API is enabled for your project.")
        elif "quota" in error_msg.lower():
            print_error("Earth Engine quota exceeded. Please try again later.")
        elif "permission" in error_msg.lower():
            print_error("No permission to use this Cloud project.")
            print_error("Make sure you have the correct permissions.")
        else:
            print_error(f"Earth Engine error: {_redact(error_msg, project_name)}")
        
        return False
        
    except Exception as e:
        print_error(f"Failed to initialize Earth Engine: {_redact(e, project_name)}")
        return False


def check_earth_engine_auth():
    """
    Check if Earth Engine credentials exist.
    
    Returns:
        True if credentials file exists, False otherwise
    """
    import os
    
    # Default credentials location
    cred_paths = [
        os.path.expanduser('~/.config/earthengine/credentials'),
        os.path.expanduser('~/.config/earthengine/credentials.json'),
    ]
    
    # Windows paths
    if os.name == 'nt':
        appdata = os.environ.get('APPDATA', '')
        cred_paths.extend([
            os.path.join(appdata, 'earthengine', 'credentials'),
            os.path.join(appdata, 'earthengine', 'credentials.json'),
        ])
    
    return any(os.path.exists(p) for p in cred_paths)

"""`snowmappy mcp [--allow-dir DIR]... [--jobs DIR]`: the MCP server, for an AI assistant.

Also `python -P -m SnowMapPy.mcp`, which starts sooner: it skips the imports of the command line
(`-P` leaves the folder it is started in out of the places Python looks for modules).
The server lets an assistant start gap-filling runs, follow them and look at results, inside
the folders given with `--allow-dir` (default `~/SnowMapPy`). A run reads a region and dates
from Earth Engine, with the usual sign-in (`earthengine authenticate`) and its Cloud project
(`earthengine set_project`), or inputs saved on disk (`snowmappy ... --save-original`). It
talks on stdin and stdout, so nothing else may print there. Each run it starts computes in its
own process: this module again, with `job-run` as its first word.
"""
import importlib.util
import os
import signal
import sys
import threading
import time
from pathlib import Path

from . import _core

# PROJ for region files in other coordinate systems: the copy pyproj uses, its wheel's own or the
# conda environment's, found from its site-packages folder; passed on to the runs this server starts
if "SNOWMAPPY_PROJ_DIR" not in os.environ and (spec := importlib.util.find_spec("pyproj")) and spec.origin:
    os.environ["SNOWMAPPY_PROJ_DIR"] = str(Path(spec.origin).parents[1])


def _sign_in():
    """The usual Earth Engine sign-in, as earthengine-api keeps it: None when there is none, else
    its Cloud project (None when none is set) and the function that gives its access tokens."""
    import ee
    from google.auth.exceptions import RefreshError, TransportError
    from google.auth.transport.requests import Request
    from google.oauth2.credentials import Credentials

    try:
        credentials = ee.data.get_persistent_credentials()
    except (ee.EEException, TransportError):
        # it tries the sign-in at once, and gives up on it also when Google does not answer just now
        try:
            kept = ee.oauth.get_credentials_arguments()
            kept["quota_project_id"] = kept["quota_project_id"] or ee.oauth.get_appdefault_project()
            credentials = Credentials(None, **kept)
            credentials.refresh(Request())
        except TransportError:
            pass
        except RefreshError as e:
            if not getattr(e, "retryable", False):
                return None
        except OSError:
            return None
    lock = threading.Lock()

    def token(refused):
        """An access token, a new one if the last was refused; None once the sign-in has ended."""
        with lock:  # one refresh for all the requests that wait for it
            if credentials.valid and not refused:
                return credentials.token
            for wait in (1, 2, 4, 8, 0):  # a short loss of connection does not end a run
                try:
                    credentials.refresh(Request())
                    return credentials.token
                except TransportError:
                    pass
                except RefreshError as e:
                    if not getattr(e, "retryable", False):
                        return None
                time.sleep(wait)
        raise ConnectionError("cannot reach Google: check the internet connection, then resume the run")

    return credentials.quota_project_id, token


def main(args=None):
    signal.signal(signal.SIGINT, signal.SIG_DFL)  # Ctrl-C ends it, as it ends a program that is not Python
    try:
        # -P: a run never loads a module of the folder this server was started in
        _core.mcp(sys.argv[1:] if args is None else args, [sys.executable, "-P", "-m", "SnowMapPy.mcp"], _sign_in)
    except RuntimeError as e:
        print(f"snowmappy mcp: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

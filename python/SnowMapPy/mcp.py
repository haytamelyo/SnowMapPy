"""`snowmappy mcp [--allow-dir DIR]... [--jobs DIR]`: the MCP server, for an AI assistant.

Also `python -m SnowMapPy.mcp`, which starts sooner: it skips the imports of the command line.
The server lets an assistant start gap-filling runs from inputs saved on disk (`snowmappy ...
--save-original`), follow them and look at results, inside the folders given with
`--allow-dir` (default `~/SnowMapPy`). Runs from a region and dates download from Earth Engine
with a sign-in of SnowMapPy's own, which this package cannot create (docs/cli.md). It talks on stdin and stdout, so nothing else may print
there. Each run it starts computes in its own process: this module again, with `job-run` as
its first word.
"""
import importlib.util
import os
import signal
import sys
from pathlib import Path

from . import _core

# PROJ for region files in other coordinate systems: pyproj's own copy (its wheel's
# site-packages layout), passed on to the runs this server starts
if "SNOWMAPPY_PROJ_DIR" not in os.environ and (spec := importlib.util.find_spec("pyproj")) and spec.origin:
    os.environ["SNOWMAPPY_PROJ_DIR"] = str(Path(spec.origin).parents[1])


def main(args=None):
    signal.signal(signal.SIGINT, signal.SIG_DFL)  # Ctrl-C ends it, as it ends a program that is not Python
    try:
        _core.mcp(sys.argv[1:] if args is None else args, [sys.executable, "-m", "SnowMapPy.mcp"])
    except RuntimeError as e:
        print(f"snowmappy mcp: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

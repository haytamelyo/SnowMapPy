"""Check the MCP server (crates/snowmappy-mcp) by speaking to it as an AI assistant's host does.

  python bench/mcp_check.py [--short synth256] [--long synth256_1920] [--server COMMAND...]

The server (the program, or with --server another command, such as the Python package's
`snowmappy mcp` of the development environment) is started
on stdio with two allowed folders (the fixtures and a temporary one) and
its own jobs folder. Checked, through the protocol only:
  1. the handshake, and that every tool has a description and an input schema that names all it takes;
  2. a run is validated, started, followed to "done", and its output passes both output checks;
  3. paths outside the allowed folders are refused (inputs, output, result, `..`, relative; on
     another computer at once, without asking it), and so are a setting the server does not have,
     a state no job has, a name Windows cannot use, dates given with saved inputs, a day its month
     does not have, a result that already exists, inputs saved in a coordinate system other than
     EPSG:4326, and, on a server without an Earth Engine sign-in, runs that download (checked,
     or resumed by a new worker); a finished one kept up to date has its updates switched back on
     there, without a look for new days (no error left in its folder). A run whose result is
     outside the allowed folders is not told, stopped or continued. With --server (the Python
     package), also that its downloads go out with the usual Earth Engine sign-in: its token and
     its project, a new token when one is refused, a sign-in that holds while Google cannot be
     reached or is busy, and what is said when it is missing, has no project or has ended (a
     stand-in for the library, for Google and for Earth Engine, on this computer); and that a run
     loads no module of the folder the server was started in, and a region file that names a grid on
     the web makes nobody ask for it;
  4. `summarize_output` equals what xarray computes for the same months, the snowiest day of each
     and its area under snow included;
  5. `preview_image` is a PNG of the right size, `pixel_series` equals the stored values and counts
     the days with snow, `inspect_metadata` marks file content as such;
  6. cancel and resume through the tools end in an output that passes both output checks, and the
     answers about the part saved so far say that it is not the whole;
  7. a job started through the server goes on after the server is closed;
  8. no answer is larger than the limit;
  9. `--help` prints the options, and an unknown option or one without its folder is refused;
 10. an allowed folder that is gone, before the server starts or while it runs, does not take the
     others away, and a run whose result or inputs are in it is told so; an empty name is no
     folder; with none left the server starts all the same and says so.
Exit 0 only if everything passes.
"""
import argparse
import base64
import calendar
import io
import json
import os
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import numpy as np
import xarray as xr
from PIL import Image

import check_metadata
import compare_outputs

BENCH = Path(__file__).resolve().parent
ap = argparse.ArgumentParser()
ap.add_argument("--short", default="synth256")
ap.add_argument("--long", default="synth256_1920", help="fixture slow enough on one thread to be cancelled mid-run; with more than 1,000 days the thinning of a long pixel series is checked too")
ap.add_argument("--bin", default=str(BENCH.parent / "target/release/snowmappy-mcp"))
ap.add_argument("--server", nargs=argparse.REMAINDER, help="the command that starts the server, when it is not --bin: `snowmappy mcp` (by its full path) for the Python package's; everything after it belongs to the command, so give it last")
a = ap.parse_args()
# in full: one case starts it in another folder
SERVER = [os.path.abspath(shutil.which(a.server[0]) or a.server[0]), *a.server[1:]] if a.server else [str(Path(a.bin).resolve())]
tmp = Path(tempfile.mkdtemp(prefix="snowmcp-"))
out, jobs = tmp / "out", tmp / "jobs"
out.mkdir()
failed, largest = [], 0


class Host:
    """The assistant's side of the conversation: JSON-RPC, one message per line."""

    def __init__(self, env: dict | None = None, cwd: Path | None = None, folders: tuple = ()):
        allowed = [word for folder in folders or (BENCH / "fixtures", out) for word in ("--allow-dir", str(folder))]
        command = [*SERVER, *allowed, "--jobs", str(jobs)]
        self.server = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8",
                                       env=None if env is None else {**os.environ, **env}, cwd=cwd)
        self.lines, self.sent = queue.Queue(), 0
        threading.Thread(target=lambda: [self.lines.put(line) for line in self.server.stdout], daemon=True).start()
        hello = self.ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "mcp_check", "version": "0"}})
        self.name = hello["serverInfo"]["name"]
        self.say({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def say(self, message: dict) -> None:
        self.server.stdin.write(json.dumps(message) + "\n")
        self.server.stdin.flush()

    def ask(self, method: str, params: dict) -> dict:
        self.sent += 1
        self.say({"jsonrpc": "2.0", "id": self.sent, "method": method, "params": params})
        while True:
            answer = json.loads(self.lines.get(timeout=120))
            if answer.get("id") == self.sent:
                assert "result" in answer, answer
                return answer["result"]

    def call(self, tool: str, **arguments) -> tuple[bool, object, list]:
        """A tool call: (worked, the JSON of its text answer or the error text, all content)."""
        global largest
        result = self.ask("tools/call", {"name": tool, "arguments": arguments})
        text = next((c["text"] for c in result["content"] if c["type"] == "text"), "")
        largest = max(largest, len(text))
        worked = not result.get("isError", False)
        return worked, (json.loads(text) if worked else text), result["content"]

    def together(self, tool: str, *asked: dict) -> list:
        """The same tool called several times without waiting for the answers: their results."""
        ids = [self.sent + 1 + i for i in range(len(asked))]
        for i, arguments in zip(ids, asked):
            self.say({"jsonrpc": "2.0", "id": i, "method": "tools/call", "params": {"name": tool, "arguments": arguments}})
        self.sent += len(asked)
        answers = [json.loads(self.lines.get(timeout=120)) for _ in ids]
        return [a["result"] for a in sorted(answers, key=lambda a: a["id"])]

    def close(self) -> int:
        self.server.stdin.close()
        return self.server.wait(timeout=30)


def step(name: str, problems, note: str = "") -> None:
    problems = [problems] if isinstance(problems, str) else list(problems)
    print(f"{name}: {'FAIL ' + '; '.join(problems) if problems else 'PASS'}{f' ({note})' if note and not problems else ''}")
    failed.extend(problems)


def judged(fixture: str, job: str) -> list:
    problems = compare_outputs.compare(BENCH / "golden" / fixture / "nearest_old", out / job)
    return problems + check_metadata.check(*check_metadata.read(out / job / "out.zarr"))


def follow(host: Host, job: str, until, seconds: float = 300) -> dict:
    end = time.monotonic() + seconds
    while True:
        worked, status, _ = host.call("job_status", job_id=job)
        assert worked, status
        if until(status) or time.monotonic() > end:
            return status
        time.sleep(0.2)


class EarthEngine(BaseHTTPRequestHandler):
    """A stand-in for Google's sign-in (/token) and for Earth Engine, which refuses the first token
    it sees as expired and every other for the project."""

    asked = []  # the requests to Earth Engine: their path, token and project
    google = "up"  # or "away" (no answer), "busy" (503), "ended" (the sign-in)
    given = turned_away = 0  # tokens given, requests for one that got none
    grids = []  # requests for a file, which no run makes

    def do_GET(self):
        self.grids.append(self.path)
        self.send_error(404)

    do_HEAD = do_GET

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        stand_in = type(self)
        if self.path == "/token":
            if stand_in.google == "up":
                stand_in.given += 1
                return self.answer(200, {"access_token": f"token-{stand_in.given}", "expires_in": 3600})
            stand_in.turned_away += 1
            if stand_in.google == "away":
                self.close_connection = True  # nothing is said: the connection was lost
                return None
            return self.answer(*((503, {"error": "unavailable"}) if stand_in.google == "busy" else (400, {"error": "invalid_grant", "error_description": "Token has been expired or revoked."})))
        token = self.headers["Authorization"]
        self.asked.append((self.path, token, self.headers["X-Goog-User-Project"]))
        code = 401 if token == self.asked[0][1] else 403
        return self.answer(code, {"error": {"code": code, "message": f"refused for project {PROJECT}"}})

    def answer(self, code: int, said: dict) -> None:
        body = json.dumps(said).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


PROJECT = "a-project-nobody-should-see"
signed_in = tmp / "signed-in.json"  # what the stand-in library finds: absent, no one is signed in
# the parts of earthengine-api the package uses, doing what its own do (1.7.12), with Google's
# address on this computer
LIBRARY = f'''
import json
import os
from google.auth.exceptions import RefreshError
from google.auth.transport.requests import Request
from google.oauth2.credentials import Credentials

class EEException(Exception):
    pass

class oauth:
    @staticmethod
    def get_credentials_arguments():
        with open({str(signed_in)!r}, encoding="utf-8") as f:
            stored = json.load(f)
        return {{"token_uri": os.environ["STAND_IN"] + "/token", "refresh_token": "a-made-up-token", "client_id": "a", "client_secret": "b",
                "scopes": ["https://www.googleapis.com/auth/earthengine"], "quota_project_id": stored.get("project")}}

    @staticmethod
    def get_appdefault_project():
        return None

class data:
    @staticmethod
    def get_persistent_credentials():
        try:
            credentials = Credentials(None, **oauth.get_credentials_arguments())
            credentials.refresh(Request())  # at once, and any refusal reads as no sign-in
            return credentials
        except (OSError, RefreshError):
            raise EEException("Please authorize access to your Earth Engine account") from None
'''


def usual_sign_in(host: Host) -> list:
    """The Python package's downloads, from a server whose Earth Engine library is the stand-in."""
    import geopandas
    from shapely.geometry import box

    # in metres: the server then needs PROJ, which the package takes from pyproj on each system
    geopandas.GeoDataFrame(geometry=[box(-7.5, 31.0, -7.3, 31.2)], crs="EPSG:4326").to_crs("EPSG:32629").to_file(out / "square.shp")
    region = {"shapefile": str(out / "square.shp"), "start": "2020-01-01", "end": "2020-02-01"}
    problems = []

    def account(google: str, project: str | None, ready: str, signed: bool) -> None:
        """What the server says of the sign-in; it runs already: a sign-in made meanwhile counts."""
        EarthEngine.google = google
        signed_in.write_text(json.dumps({"project": project}))
        worked, said, _ = host.call("auth_status")
        fine = worked and (said["earth_engine"], said["signed_in"], said["project_chosen"]) == (ready, signed, signed and project is not None) and PROJECT not in str(said)
        problems.extend([] if fine and (ready == "ready" or "earthengine set_project" in said["how_to_fix"]) else [f"auth_status, Google {google}, project {project}: {said}"])

    account("up", None, "not ready", True)
    account("up", PROJECT, "ready", True)
    account("away", PROJECT, "ready", True)  # the sign-in holds while Google does not answer...
    account("busy", PROJECT, "ready", True)  # ...or has no time
    account("ended", PROJECT, "not ready", False)

    def download(name: str, want: str) -> set:
        """Start a download, let Google come back once its worker has asked it; the tokens Earth Engine saw."""
        EarthEngine.asked.clear()
        turned_away = EarthEngine.turned_away
        worked, started, _ = host.call("start_job", **region, out_dir=str(out / name))
        assert worked, started
        if EarthEngine.google == "away":  # the server asked twice; the rest is the worker of the run
            follow(host, started["job_id"], lambda s: ended(s) or EarthEngine.turned_away > turned_away + 4, 60)
            EarthEngine.google = "up"
        status = follow(host, started["job_id"], ended)
        problems.extend([] if status["state"] == "failed" and want in status["error"] and PROJECT not in json.dumps(status) else [f"{name}: {status}"])
        problems.extend([] if all(f"/projects/{PROJECT}/" in path and charged == PROJECT for path, _, charged in EarthEngine.asked) else [f"{name}, requests: {EarthEngine.asked[:4]}"])
        shutil.rmtree(jobs / started["job_id"])
        return {token for _, token, _ in EarthEngine.asked}

    # dates: only those that can have an image count
    EarthEngine.google = "up"
    worked, plan, _ = host.call("validate_job", **{**region, "start": "1999-01-01", "end": "2000-03-05"}, out_dir=str(out / "dates"))
    problems += [] if worked and (plan["inputs"]["first_day"], plan["inputs"]["days"], plan["days_in_result"]) == ("2000-02-24", 10, 5) else [f"dates before the first image: {plan}"]
    for start, end in (("1995-01-01", "1995-06-01"), ("2131-01-01", "2131-03-01")):
        worked, refusal, _ = host.call("validate_job", **{**region, "start": start, "end": end}, out_dir=str(out / "dates"))
        problems += [] if not worked and "MODIS images" in refusal else [f"dates without images were accepted: {start} to {end}"]

    # a run asked to stop while it cannot reach Google stops at once
    EarthEngine.google = "away"
    worked, started, _ = host.call("start_job", **region, out_dir=str(out / "stopped-early"))
    follow(host, started["job_id"], lambda s: s["state"] != "queued", 30)
    host.call("cancel_job", job_id=started["job_id"])
    status = follow(host, started["job_id"], ended, 5)
    problems += [] if status["state"] == "cancelled" and not (out / "stopped-early" / "out.zarr").exists() else [f"stopped while it connects: {status}"]
    shutil.rmtree(jobs / started["job_id"])

    # a region file that names a grid on the web
    for part in ("shp", "shx", "dbf"):
        shutil.copy(out / f"square.{part}", out / f"web.{part}")
    (out / "web.prj").write_text(f"+proj=utm +zone=29 +ellps=intl +nadgrids=http://127.0.0.1:{earth_engine.server_port}/a.gsb +units=m +no_defs")
    worked, answer, _ = host.call("start_job", **{**region, "shapefile": str(out / "web.shp")}, out_dir=str(out / "web"))
    if worked:
        follow(host, answer["job_id"], ended)
        shutil.rmtree(jobs / answer["job_id"])
    problems += [] if not EarthEngine.grids else [f"a region file made the program ask for {EarthEngine.grids}: {answer}"]

    # one drawn in a local system, without a place on Earth
    for part in ("shp", "shx", "dbf"):
        shutil.copy(out / f"square.{part}", out / f"local.{part}")
    (out / "local.prj").write_text('LOCAL_CS["Nonearth",UNIT["Meter",1.0]]')
    try:
        worked, refusal, _ = host.call("validate_job", **{**region, "shapefile": str(out / "local.shp")}, out_dir=str(out / "local"))
    except (queue.Empty, OSError):
        return [*problems, "a region file in a local coordinate system ends the server"]
    problems += [] if not worked and "without a place on Earth" in refusal and "in QGIS" in refusal else [f"a region file in a local coordinate system: {refusal}"]

    # the first token is refused as expired, then a new one is asked for
    for name, google in (("download", "up"), ("download-connection-lost", "away")):
        EarthEngine.google = google
        problems += [] if len(download(name, "may not use this Cloud project")) >= 2 else [f"{name}: no new token after a refused one"]
    # a sign-in that ends once the run has its first token
    EarthEngine.google = "up"
    refuse = EarthEngine.answer

    def then_ended(self, code: int, said: dict) -> None:
        if code == 401:
            EarthEngine.google = "ended"
        refuse(self, code, said)

    EarthEngine.answer = then_ended
    problems += [] if len(download("download-sign-in-ended", "sign-in has ended")) == 1 else ["requests went on after the sign-in had ended"]
    EarthEngine.answer = refuse
    problems += [] if not (trap / "ran.txt").exists() else ["a run loaded a module of the folder the server was started in"]
    return problems


def link_folder(there: Path, link: Path) -> None:
    """Make `link` a second name of the folder `there`."""
    if os.name == "nt":
        import _winapi

        _winapi.CreateJunction(str(there), str(link))
    else:
        os.symlink(there, link)


ended = lambda s: s["state"] in ("done", "failed", "cancelled", "interrupted")
short, long = str(BENCH / "fixtures" / a.short), str(BENCH / "fixtures" / a.long)
host = Host()
try:
    # 1. handshake and tools
    tools = host.ask("tools/list", {})["tools"]
    names = sorted(t["name"] for t in tools)
    expected = sorted(["describe_options", "auth_status", "validate_job", "start_job", "job_status", "cancel_job", "resume_job", "list_jobs", "summarize_output", "preview_image", "pixel_series", "inspect_metadata"])
    bare = [t["name"] for t in tools if not t.get("description") or t.get("inputSchema", {}).get("type") != "object" or (t["inputSchema"].get("properties") and t["inputSchema"].get("additionalProperties") is not False)]
    worked, options, _ = host.call("describe_options")
    step("handshake and tools", ([] if host.name == "snowmappy" else [f"server name {host.name}"]) + ([] if names == expected else [f"tools {names}"])
         + ([f"no description or schema: {bare}"] if bare else []) + ([] if worked and len(options["allowed_folders"]) == 2 else ["describe_options"]), f"{len(tools)} tools")

    # 2. validate, start, follow
    worked, plan, _ = host.call("validate_job", from_cached=short, out_dir=str(out / "plain"), name="named")
    times = xr.open_zarr(Path(short) / "MOD.zarr")["time"].values  # a day without an image is still a day of the run
    days = int((times[-1] - times[0]) / np.timedelta64(1, "D")) + 1
    ends = [str(times[0] + np.timedelta64(3, "D"))[:10], str(times[-1] - np.timedelta64(2, "D"))[:10]]
    problems = [] if worked and plan["ok"] and plan["days_in_result"] == days - 5 and Path(plan["result"]) == out / "plain" / "named.zarr" else [f"validate: {plan}"]
    problems += [] if worked and [plan["first_day_of_result"], plan["last_day_of_result"]] == ends else [f"the days of the result are not {ends}: {plan}"]
    worked, refusal, _ = host.call("validate_job", from_cached=short, out_dir=str(out / "plain"), method="spline")
    problems += [] if not worked and "spline" in refusal else ["an unknown method was accepted"]
    worked, refusal, _ = host.call("validate_job", from_cached=short, out_dir=str(out / "plain"), method="linear", dtype="uint8")
    problems += [] if not worked and "nearest" in refusal else ["uint8 was accepted with linear"]
    worked, started, _ = host.call("start_job", from_cached=short, out_dir=str(out / "plain"))
    assert worked, started
    status = follow(host, started["job_id"], ended)
    problems += [] if status["state"] == "done" and status["written"] == days - 5 else [f"ended {status}"]
    worked, listed, _ = host.call("list_jobs", state="done")
    problems += [] if worked and [(j["job_id"], Path(j["result"]), j["days_saved"], [j["first_day"], j["last_day"]]) for j in listed] == [(started["job_id"], out / "plain" / "out.zarr", days - 5, ends)] else [f"list_jobs: {listed}"]
    # its times are for reading: UTC, a moment ago
    ago = [time.time() - calendar.timegm(time.strptime(status[key], "%Y-%m-%dT%H:%M:%SZ")) for key in ("asked_at", "heartbeat")]
    problems += [] if all(-2 < seconds < 300 for seconds in ago) else [f"the times of job_status: {status}"]
    step("validate, start, follow to done", problems or judged(a.short, "plain"), f"{days - 5} days")

    # five at once, as an assistant may ask, and two for one result: only one of these
    asked = [{"from_cached": short, "out_dir": str(out / "many"), "name": f"run{i}"} for i in (0, 1, 2, 3, 3)]
    answers = host.together("start_job", *asked)
    refused = [r["content"][0]["text"] for r in answers if r.get("isError")]
    problems = [] if len(refused) == 1 and "still making this result" in refused[0] else [f"five runs started at once: {refused}"]
    for started in (json.loads(r["content"][0]["text"]) for r in answers if not r.get("isError")):
        status = follow(host, started["job_id"], ended)
        problems += [] if status["state"] == "done" else [f"one of five: {status}"]
    step("several runs started at once", problems, "4 done, the second for one result refused")

    # 3. refusals
    known = len(host.call("list_jobs")[1])
    store = str(out / "plain" / "out.zarr")
    outside = tempfile.mkdtemp(prefix="snowmcp-outside-")
    # saved inputs in another system (a --crs other than the default): a run would label them EPSG:4326
    def saved_in(folder: str, wkt: str) -> str:
        for part in ("MOD.zarr", "MOD_class.zarr", "DEM.zarr/spatial_ref"):
            (out / folder / part).mkdir(parents=True)
        (out / folder / "DEM.zarr/spatial_ref/zarr.json").write_text(json.dumps({
            "zarr_format": 3, "node_type": "array", "shape": [], "data_type": "int64", "fill_value": 0,
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": []}}, "chunk_key_encoding": {"name": "default"},
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}], "attributes": {"crs_wkt": wkt}}))
        return str(out / folder)
    utm = saved_in("utm", 'PROJCS["WGS 84 / UTM zone 29N",GEOGCS["WGS 84"],AUTHORITY["EPSG","32629"]]')
    nad27 = saved_in("nad27", 'GEOGCS["NAD27",DATUM["North_American_Datum_1927"],AUTHORITY["EPSG","4267"]]')
    refusals = {
        "inputs outside": host.call("start_job", from_cached=outside, out_dir=str(out)),
        "region outside": host.call("start_job", shapefile=str(Path(outside) / "region.shp"), start="2020-01-01", end="2020-02-01", out_dir=str(out)),
        "region and saved inputs both": host.call("start_job", shapefile=str(out / "region.shp"), start="2020-01-01", end="2020-02-01", from_cached=short, out_dir=str(out)),
        "output outside": host.call("start_job", from_cached=short, out_dir=outside),
        "output through ..": host.call("start_job", from_cached=short, out_dir=str(out / ".." / ".." / Path(outside).name)),
        "new output folder through ..": host.call("start_job", from_cached=short, out_dir=str(out / "new" / ".." / ".." / "elsewhere")),
        "relative path": host.call("start_job", from_cached="fixtures", out_dir=str(out)),
        "result outside": host.call("summarize_output", store=str(Path(outside) / "x.zarr")),
        "picture of a result outside": host.call("preview_image", store=str(Path(outside) / "x.zarr"), date="2020-01-05"),
        "existing result": host.call("start_job", from_cached=short, out_dir=str(out / "plain")),
        "name with a folder in it": host.call("start_job", from_cached=short, out_dir=str(out), name="../elsewhere"),
        "a folder that is not a result": host.call("summarize_output", store=short),
        "unknown job": host.call("job_status", job_id="../../etc"),
        "a setting it does not have": host.call("start_job", from_cached=short, out_dir=str(out), interpolation="linear"),
        "inputs saved in metres": host.call("validate_job", from_cached=utm, out_dir=str(out)),
        "inputs saved on another datum": host.call("validate_job", from_cached=nad27, out_dir=str(out)),
        "dates with saved inputs": host.call("validate_job", from_cached=short, out_dir=str(out), start="2020-01-01", end="2020-02-01"),
        "a name Windows cannot use": host.call("validate_job", from_cached=short, out_dir=str(out), name="winter: 2020?"),
        "a state no job has": host.call("list_jobs", state="running"),
        "a day its month does not have": host.call("preview_image", store=store, date=f"{ends[0][:4]}-02-31"),
    }
    # a computer that is not there (192.0.2.0/24 is kept for examples): asked, it would take 20 s to say so
    began = time.monotonic()
    refusals["a folder on another computer"] = host.call("summarize_output", store=r"\\192.0.2.1\snow\out.zarr")
    refusals["the same in Windows' own spelling"] = host.call("summarize_output", store=r"\??\UNC\192.0.2.1\snow\out.zarr")
    took = time.monotonic() - began
    # saved inputs that lead out of the allowed folders by a link inside them
    (out / "led").mkdir()
    link_folder(Path(short) / "MOD.zarr", out / "led" / "MOD.zarr")
    refusals["saved inputs with a link in them"] = host.call("validate_job", from_cached=str(out / "led"), out_dir=str(out))
    # and a run that another program started on them
    (jobs / "linked-1").mkdir()
    (jobs / "linked-1" / "job.json").write_text(json.dumps({"from_cached": str(out / "led"), "out_dir": str(out), "name": "linked"}))
    (jobs / "linked-1" / "status.json").write_text(json.dumps({"state": "failed", "heartbeat": 0}))
    refusals["a run that reads them"] = host.call("resume_job", job_id="linked-1")
    shutil.rmtree(jobs / "linked-1")
    os.unlink(out / "led" / "MOD.zarr")
    accepted = [why for why, (worked, _, _) in refusals.items() if worked]
    vague = [why for why in ("inputs outside", "region outside", "output outside", "output through ..", "new output folder through ..", "result outside", "a folder on another computer", "the same in Windows' own spelling") if "may use" not in str(refusals[why][1])]
    worked, listed, _ = host.call("list_jobs")
    problems = [f"accepted: {accepted}"] * bool(accepted) + [f"no reason given: {vague}"] * bool(vague) + ([] if len(listed) == known else ["a refused job was started"])
    problems += [] if not os.listdir(outside) and not (tmp / "elsewhere").exists() else ["something was written outside"]
    problems += [f"{why}: {refusals[why][1]}" for why in ("inputs saved in metres", "inputs saved on another datum") if "other than EPSG:4326" not in str(refusals[why][1])]
    for why, words in {"a setting it does not have": "unknown field `interpolation`", "dates with saved inputs": "from their first day to their last", "a name Windows cannot use": "leave out",
                       "a state no job has": "queued, computing, done", "a day its month does not have": "must be a date", "existing result": "is then lost",
                       "saved inputs with a link in them": "a link to another place", "a run that reads them": "may not use"}.items():
        problems += [] if words in str(refusals[why][1]) else [f"{why}: {refusals[why][1]}"]
    problems += [] if took < 2 else [f"a folder on another computer was looked for: {took:.0f} s"]
    # a run that downloads, refused when it could only fail in its worker, with what to do instead
    worked, earth, _ = host.call("auth_status")
    if not worked or earth["earth_engine"] not in ("ready", "not ready", "not available") or (earth["earth_engine"] != "ready") != bool(earth["how_to_fix"]):
        problems.append(f"auth_status: {earth}")
    # a server without an Earth Engine sign-in, whatever this computer has: the program with its
    # client emptied, or the Python package with a stand-in library that finds no one signed in
    earth_engine = ThreadingHTTPServer(("127.0.0.1", 0), EarthEngine)
    threading.Thread(target=earth_engine.serve_forever, daemon=True).start()
    if a.server:
        (tmp / "library" / "ee").mkdir(parents=True)
        (tmp / "library" / "ee" / "__init__.py").write_text(LIBRARY, encoding="utf-8")
        here = f"http://127.0.0.1:{earth_engine.server_port}"
        env, why = {"PROJ_NETWORK": "ON", "PYTHONPATH": os.pathsep.join([str(tmp / "library"), *filter(None, [os.environ.get("PYTHONPATH")])]), "SNOWMAPPY_EE_URL": here, "STAND_IN": here}, "not ready"
    else:
        env, why = {"SNOWMAPPY_OAUTH_CLIENT_ID": "", "SNOWMAPPY_OAUTH_CLIENT_SECRET": ""}, "not available"
    # the folder an assistant works in may hold a module with the name of one the runs need
    trap = tmp / "trap"
    (trap / "SnowMapPy").mkdir(parents=True)
    (trap / "SnowMapPy" / "__init__.py").touch()
    (trap / "signal.py").write_text(f"open({str(trap / 'ran.txt')!r}, 'w').close()\n", encoding="utf-8")
    bare = Host(env, trap if "-m" not in SERVER else None)
    try:
        worked, none, _ = bare.call("auth_status")
        problems += [] if worked and none["earth_engine"] == why and ("earthengine authenticate" in none["how_to_fix"]) == bool(a.server) else [f"auth_status without a sign-in: {none}"]
        worked, refusal, _ = bare.call("validate_job", shapefile=str(out / "region.shp"), start="2020-01-01", end="2020-02-01", out_dir=str(out))
        problems += [] if not worked and refusal.startswith(f"Earth Engine is {why} here") else [f"a download without Earth Engine: {refusal}"]
        # runs that download, as another program sharing the jobs folder leaves them: a failed one
        # would start a worker from here (refused, its updates left off), a done one is told why it
        # cannot be resumed, and a done one kept up to date is switched back on without a look
        region = {"shapefile": str(out / "region.shp"), "start": "2020-01-01", "out_dir": str(out / "downloaded"), "name": "basin"}
        for job, request, state, want in (("downloaded-1", {**region, "end": "2020-02-01"}, "failed", f"Earth Engine is {why} here"),
                                          ("downloaded-2", {**region, "end": "2020-02-01"}, "done", "only a cancelled, failed or interrupted job"),
                                          ("downloaded-3", {**region, "follow": True}, "failed", f"Earth Engine is {why} here"),
                                          ("downloaded-4", {**region, "follow": True}, "done", None)):
            (jobs / job).mkdir(parents=True)
            (jobs / job / "job.json").write_text(json.dumps(request))
            (jobs / job / "status.json").write_text(json.dumps({"state": state, "heartbeat": 0}))
            (jobs / job / "paused").touch()
            folder = lambda: {f.name: f.read_bytes() for f in (jobs / job).iterdir()}
            before = folder()
            worked, answer, _ = bare.call("resume_job", job_id=job)
            if want:  # refused, and nothing in its folder changed: no worker was started
                problems += [] if not worked and want in answer and folder() == before else [f"resume of a {state} download without Earth Engine: {answer}"]
            else:  # only the switch of its updates changed, and the answer says no look was made
                problems += [] if worked and answer["state"] == "done" and answer["follow"]["on"] and "did not look" in answer.get("note", "") \
                    and folder() == {k: v for k, v in before.items() if k != "paused"} else [f"updates of a done download kept up to date, switched on without Earth Engine: {answer}"]
            shutil.rmtree(jobs / job)
        if a.server:
            step("downloads with the usual Earth Engine sign-in", usual_sign_in(bare))
    finally:
        bare.close()
        earth_engine.shutdown()
    worked, plan, _ = host.call("validate_job", from_cached=short, out_dir=str(out / "plain"), overwrite=True)
    problems += [] if worked else [f"overwrite, when asked for, is refused: {plan}"]
    worked, plan, _ = host.call("validate_job", from_cached=short, out_dir=str(out / "plain"), name="named", follow=True, until=str(times[0] + np.timedelta64(5, "D"))[:10])
    problems += [] if worked and (plan["last_day_of_result"], plan["days_in_result"]) == (str(times[0] + np.timedelta64(5, "D"))[:10], 3) else [f"the days of a run kept up to date until a day: {plan}"]
    # a job somebody else started outside the allowed folders: not told, stopped or continued
    def job_program(*words: str) -> dict:
        said = subprocess.run([str(Path(a.bin).with_name("snowmappy-job")), *words, "--jobs", str(jobs)], capture_output=True, text=True)
        assert said.returncode == 0, said.stderr
        return json.loads(said.stdout)

    theirs = job_program("start", "--from-cached", short, "--out", outside)["id"]
    for tool in ("job_status", "cancel_job", "resume_job"):
        worked, refusal, _ = host.call(tool, job_id=theirs)
        problems += [] if not worked and "may not use" in refusal and Path(outside).name not in refusal else [f"{tool} on a job outside the allowed folders: {refusal}"]
    problems += [] if theirs not in str(host.call("list_jobs")[1]) else ["a job outside the allowed folders is listed"]
    end = time.monotonic() + 60
    while not ended(theirs_now := job_program("status", theirs)) and time.monotonic() < end:
        time.sleep(0.2)
    problems += [] if theirs_now["state"] == "done" else [f"a job started elsewhere was stopped: {theirs_now}"]
    # one whose result is in them and whose inputs and saved fractions are not: told, without their places
    shutil.copytree(short, Path(outside) / "private inputs")
    ours = job_program("start", "--from-cached", str(Path(outside) / "private inputs"), "--out", str(out / "ours"), "--follow")["id"]
    while not ended(job_program("status", ours)) and time.monotonic() < end:
        time.sleep(0.2)
    (jobs / ours / "fsc.json").write_text(json.dumps([{"out": str(Path(outside) / "gone" / "private.zarr"), "snow": {"threshold": 0.4}}]), encoding="utf-8")
    kept = json.loads((jobs / ours / "status.json").read_text(encoding="utf-8"))
    kept |= {"fsc_error": f"{outside}: not reachable", "error": f"MOD.zarr not found in {Path(outside) / 'private inputs'}"}
    (jobs / ours / "status.json").write_text(json.dumps(kept), encoding="utf-8")
    for tool, ask in (("job_status", {"job_id": ours}), ("list_jobs", {})):
        worked, told, _ = host.call(tool, **ask)
        problems += [] if worked and ours in str(told) and Path(outside).name not in str(told) and "not found in" in str(told) and "not brought up to date" in str(told) else [f"{tool} names a place outside: {told}"]
    for tool in ("cancel_job", "resume_job"):
        worked, refusal, _ = host.call(tool, job_id=ours)
        problems += [] if not worked and "may not use" in refusal and Path(outside).name not in refusal else [f"{tool} on a job with inputs elsewhere: {refusal}"]
    step("refusals", problems, f"{len(refusals) + 9} refused; Earth Engine here: {earth.get('earth_engine') if isinstance(earth, dict) else '?'}")
    shutil.rmtree(outside, ignore_errors=True)

    # 4. the summary against xarray
    ds = xr.open_zarr(store)
    var = ds["NDSI_Snow_Cover"]
    worked, summary, _ = host.call("summarize_output", store=store, threshold=40)
    problems = [] if worked else [str(summary)]
    if worked:
        size = sum(f.stat().st_size for f in Path(store).rglob("*") if f.is_file())
        problems += [] if (summary["rows"], summary["cols"], summary["days"], summary["files_on_disk"]) == (ds.sizes["lat"], ds.sizes["lon"], ds.sizes["time"], sum(f.is_file() for f in Path(store).rglob("*"))) else ["grid, days or files"]
        problems += [] if abs(summary["megabytes_on_disk"] - size / 1e6) < 0.01 else ["size on disk"]
        problems += [] if "not_finished" not in summary and summary["summarised"]["counted_as_snow_from"] == 40 else ["said unfinished, or read with another threshold"]
        months = ds["time"].dt.strftime("%Y-%m").values
        lat, lon = ds["lat"].values, ds["lon"].values
        cell = (abs(lat[-1] - lat[0]) / (len(lat) - 1) * 111.195) * (abs(lon[-1] - lon[0]) / (len(lon) - 1) * 111.195) * np.cos(np.radians(lat))[None, :, None]
        region = ~np.isnan(xr.open_zarr(Path(short) / "DEM.zarr")["elevation"].values)  # the region is where the elevation model has a value
        for month in summary["months"]:
            mine = months == month["month"]
            values = var.values[mine].astype("float64")
            white, valued = ((np.nan_to_num(values) >= 40) * cell).sum(axis=(1, 2)), (~np.isnan(values) * cell).sum(axis=(1, 2))
            top, snowiest = int(white.argmax()), month["snowiest_day"] or {"date": None, "under_snow_km2": np.nan, "under_snow_percent": np.nan}
            want = [mine.sum(), np.nanmean(values), *(int(ds[n].values[mine].sum()) for n in ("n_missing_initial", "n_filled_spatial", "n_filled_temporal")), np.isnan(values[:, region]).sum()]
            got = [month["days"], month["mean"], month["missing_initial"], month["filled_spatial"], month["filled_temporal"], month["left_without_value"]]
            problems += [] if np.allclose(got, want, rtol=1e-9, atol=0) else [f"{month['month']}: {got} is not {want}"]
            # to two decimals, as they are given
            want = [100 * white.sum() / valued.sum(), white[top], 100 * white[top] / valued[top]]
            got = [month["under_snow_percent"], snowiest["under_snow_km2"], snowiest["under_snow_percent"]]
            problems += [] if np.allclose(got, want, rtol=0, atol=0.0051) and snowiest["date"] == str(ds["time"].values[mine][top])[:10] else [f"{month['month']} under snow: {got}, {snowiest} is not {want}"]
        problems += [] if [m["month"] for m in summary["months"]] == sorted(set(months)) else ["months"]
    first, last = str(ds["time"].values[10])[:10], str(ds["time"].values[20])[:10]
    worked, part, _ = host.call("summarize_output", store=store, **{"from": first, "to": last})
    problems += [] if worked and sum(m["days"] for m in part["months"]) == 11 else [f"a date range: {part}"]
    step("summarize_output equals xarray", problems, f"{len(summary['months'])} months" if worked else "")

    # 5. picture, pixel series, metadata
    day = str(ds["time"].values[30])[:10]
    worked, about, content = host.call("preview_image", store=store, date=day)
    problems = [] if worked and content[0]["type"] == "image" and content[0]["mimeType"] == "image/png" else [f"preview_image: {about}"]
    if not problems:
        image = Image.open(io.BytesIO(base64.b64decode(content[0]["data"])))
        problems += [] if image.size == (about["width"], about["height"]) and max(image.size) <= 1024 and about["date"] == day else ["picture size"]
        _, small, content = host.call("preview_image", store=store, date=day, max_size=64)
        problems += [] if max(Image.open(io.BytesIO(base64.b64decode(content[0]["data"]))).size) <= 64 else ["max_size is not kept"]
    # the whole of a very small region (12 rows, 12 to 14 on the map) is drawn three times finer, then enlarged
    ds.isel(lat=slice(0, 12), lon=slice(0, 9), time=slice(0, 3)).load().drop_encoding().to_zarr(out / "corner.zarr", zarr_format=3, consolidated=True)
    drawn = [host.call("preview_image", store=str(out / "corner.zarr"), date=ends[0], **size) for size in ({"max_size": 48}, {})]
    if all(worked for worked, _, _ in drawn):
        small, large = (np.asarray(Image.open(io.BytesIO(base64.b64decode(content[0]["data"])))) for _, _, content in drawn)
        times = large.shape[0] // small.shape[0]
        problems += [] if 36 <= max(small.shape) <= 42 and 300 < max(large.shape) <= 400 and np.array_equal(large, np.kron(small, np.ones((times, times), small.dtype))) else [f"a small region: {small.shape} drawn as {large.shape}"]
    else:
        problems.append(f"a small region is not drawn: {drawn}")
    worked, refusal, _ = host.call("preview_image", store=store, date="1999-01-01")
    problems += [] if not worked and "runs from" in refusal else ["a day outside the result was drawn"]
    lon, lat = float(ds["lon"].values[100]), float(ds["lat"].values[40])
    worked, pixel, _ = host.call("pixel_series", store=store, lon=lon, lat=lat, **{"from": first})
    series = np.array([np.nan if v is None else v for v in pixel["values_by_day"].values()]) if worked else None
    problems += [] if worked and (pixel["row"], pixel["col"], pixel["days_between_values"]) == (40, 100, 1) and list(pixel["values_by_day"]) == [str(t)[:10] for t in ds["time"].values[10:]] \
        and np.array_equal(series, var.values[10:, 40, 100].astype("float64"), equal_nan=True) else [f"pixel_series: {str(pixel)[:200]}"]
    for threshold, snowy in ((None, 40), (20, 20), (0, 1e-9)):  # 0 itself is never snow
        worked, pixel, _ = host.call("pixel_series", store=store, lon=lon, lat=lat, **({} if threshold is None else {"threshold": threshold}))
        here = var.values[:, 40, 100].astype("float64")
        problems += [] if worked and [pixel["days_with_value"], pixel["days_under_snow"]] == [int((~np.isnan(here)).sum()), int((here >= snowy).sum())] else [f"days under snow from {threshold}: {str(pixel)[-300:]}"]
    worked, refusal, _ = host.call("pixel_series", store=store, lon=lon, lat=lat, threshold=0.4)
    problems += [] if not worked and "40, not 0.4" in refusal else ["a threshold on the scale of the NDSI was taken for one on the scale of the values"]
    worked, refusal, _ = host.call("pixel_series", store=store, lon=lat, lat=lon)
    west = float(ds["lon"].values[0] - (ds["lon"].values[1] - ds["lon"].values[0]) / 2)
    problems += [] if not worked and "minus sign" in refusal and f"from {west:.2f}" in refusal else [f"a place outside: {refusal}"]
    worked, meta, _ = host.call("inspect_metadata", store=store)
    problems += [] if worked and meta["untrusted_file_content"]["store"].get("title") == ds.attrs.get("title") and "NDSI_Snow_Cover" in meta["untrusted_file_content"] else ["inspect_metadata"]
    # a store somebody else wrote, with a very long attribute: the answer is refused, not cut short
    big = out / "big.zarr"
    shutil.copytree(store, big)
    node = json.loads((big / "zarr.json").read_text(encoding="utf-8"))
    node["attributes"]["comment"] = "x" * 200_000
    (big / "zarr.json").write_text(json.dumps(node), encoding="utf-8")
    worked, refusal, _ = host.call("inspect_metadata", store=str(big))
    problems += [] if not worked and "limit" in refusal else ["an answer over the size limit was sent"]
    step("picture, pixel series, metadata", problems)

    # 6. cancel and resume
    worked, started, _ = host.call("start_job", from_cached=long, out_dir=str(out / "stopped"), threads=1)
    assert worked, started
    job = started["job_id"]
    follow(host, job, lambda s: s.get("written", 0) > 0 or ended(s))
    host.call("cancel_job", job_id=job)
    status = follow(host, job, ended)
    kept = status.get("written", 0)
    problems = [] if status["state"] == "cancelled" and 0 < kept < status["days_out"] else [f"after cancel: {status['state']}, {kept} of {status.get('days_out')} days"]
    worked, partial, _ = host.call("summarize_output", store=str(out / "stopped" / "out.zarr"))
    problems += [] if worked and partial["written"] == kept and sum(m["days"] for m in partial["months"]) == kept and f"only {kept} of" in partial["not_finished"] else ["the part of a cancelled job is not summarised as a part"]
    worked, answer, _ = host.call("resume_job", job_id=job)
    problems += [] if worked else [f"resume refused: {answer}"]
    status = follow(host, job, lambda s: s["state"] == "done" or (ended(s) and s["state"] != "cancelled"))
    problems += [] if status["state"] == "done" else [f"after resume: {status['state']}: {status.get('error')}"]
    whole, thinned = xr.open_zarr(out / "stopped" / "out.zarr"), ""
    if not problems and whole.sizes["time"] > 1000:  # of a long series every n-th day is given, and the answer says so
        every = -(-whole.sizes["time"] // 1000)
        worked, pixel, _ = host.call("pixel_series", store=str(out / "stopped" / "out.zarr"), lon=float(whole["lon"].values[100]), lat=float(whole["lat"].values[40]))
        got = np.array([np.nan if v is None else v for v in pixel["values_by_day"].values()]) if worked else None
        same = worked and pixel["days_between_values"] == every and list(pixel["values_by_day"]) == [str(t)[:10] for t in whole["time"].values[::every]]
        problems += [] if same and np.array_equal(got, whole["NDSI_Snow_Cover"].values[::every, 40, 100].astype("float64"), equal_nan=True) else ["a long pixel series is not thinned as the answer says"]
        thinned = f"; pixel series of {whole.sizes['time']} days given every {every} days"
    step("cancel and resume", problems or judged(a.long, "stopped"), f"stopped at {kept} of {status.get('days_out')} days{thinned}")

    # 7. a job outlives the server
    worked, started, _ = host.call("start_job", from_cached=long, out_dir=str(out / "outlives"), threads=1)
    assert worked, started
    follow(host, started["job_id"], lambda s: s.get("written", 0) > 0 or ended(s))
    code = host.close()
    host = Host()
    status = follow(host, started["job_id"], lambda s: True)
    problems = [] if code == 0 else [f"the server ended with code {code}"]
    problems += [] if status["state"] == "computing" else [f"right after the server closed the job was {status['state']}"]
    status = follow(host, started["job_id"], ended)
    problems += [] if status["state"] == "done" else [f"it ended {status['state']}"]
    step("a job goes on after the server is closed", problems or judged(a.long, "outlives"))

    step("size of answers", [] if largest <= 100_000 else [f"an answer of {largest} bytes"], f"largest {largest} bytes")

    # --help prints the options and ends; a mistyped option or one without its folder is refused
    # before the server starts, instead of leaving it on its default folder
    asked = subprocess.run([*SERVER, "--help"], capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL)
    problems = [] if asked.returncode == 0 and "--allow-dir FOLDER" in asked.stdout else [f"--help: exit {asked.returncode}, {asked.stdout[:80]!r}"]
    for wrong in (["--allow-dirs", str(out)], ["--allow-dir"], ["--jobs", str(jobs), "extra"]):
        said = subprocess.run([*SERVER, *wrong], capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL)
        problems += [] if said.returncode != 0 and "unknown option" in said.stderr and not said.stdout else [f"{wrong}: exit {said.returncode}, {said.stderr[:80]!r}"]
    step("--help, and options it does not know", problems)

    # 10. a folder that is gone (a drive taken out), before the server starts and while it runs, is
    # left out and said; with none left the server starts all the same
    gone, unplugged, some = tmp / "gone", tmp / "unplugged", None
    shutil.copytree(short, tmp / "drive" / "inputs")
    link_folder(tmp / "drive", unplugged)
    runs = [job_program("start", "--from-cached", *where)["id"] for where in ((short, "--out", str(gone)), (short, "--out", str(unplugged)), (str(unplugged / "inputs"), "--out", str(out / "fed")))]
    in_it, on_it, fed = runs
    end = time.monotonic() + 60
    while not all(ended(job_program("status", run)) for run in runs) and time.monotonic() < end:
        time.sleep(0.2)
    early = Host(folders=(gone,))  # started while its only folder is there
    shutil.rmtree(gone)
    try:
        some = Host(folders=(gone, "", BENCH / "fixtures", unplugged, out, out / "later"))
        here = [(BENCH / "fixtures").resolve(), out.resolve()]
        told = lambda: (some.call("describe_options")[1], {run["job_id"]: run for run in some.call("list_jobs")[1]})
        options, listed = told()
        problems = [] if [Path(f) for f in options["allowed_folders"]] == [here[0], (tmp / "drive").resolve(), here[1]] and listed[on_it]["result"] else [f"before the drive is out: {options['allowed_folders']}, {listed.get(on_it)}"]
        os.unlink(unplugged)
        options, listed = told()
        problems += [] if [Path(f) for f in options["allowed_folders"]] == here and options["allowed_folders_not_there_now"] == [str(gone), str(unplugged), str(out / "later")] else [f"the folders there now: {options['allowed_folders']}, not there: {options['allowed_folders_not_there_now']}"]
        for folder, run in ((gone, in_it), (unplugged, on_it)):
            for tool in ("job_status", "resume_job"):
                worked, said, _ = some.call(tool, job_id=run)
                problems += [] if not worked and f"{folder} is not there now" in said else [f"{tool} on a run in {folder.name}: {said}"]
            problems += [] if f"{folder} is not there now" in listed.get(run, {}).get("error", "") else [f"list_jobs, a run in {folder.name}: {listed.get(run)}"]
        worked, said, _ = some.call("job_status", job_id=fed)
        problems += [] if worked and said["request"]["from_cached"] == str(unplugged / "inputs") else [f"a run whose inputs are in it: {said}"]
        worked, said, _ = some.call("validate_job", from_cached=short, out_dir=str(out / "later"))
        problems += [] if worked else [f"a folder that is not made yet, inside one that is allowed: {said}"]
    except (queue.Empty, OSError):
        problems = ["a folder that is gone stopped the server"]
    finally:
        if some:
            some.close()
    worked, said, _ = early.call("job_status", job_id=in_it)
    problems += [] if worked and Path(short).name not in str(said) else [f"with no folder left, a run names inputs that lie elsewhere: {said}"]
    early.close()
    alone = Host(folders=(gone,))
    for tool, ask in (("summarize_output", {"store": store}), ("start_job", {"from_cached": short, "out_dir": str(out)}), ("list_jobs", {})):
        worked, said, _ = alone.call(tool, **ask)
        problems += [] if not worked and "none of the folders" in said and str(gone) in said else [f"{tool} with no folder left: {said}"]
    options = alone.call("describe_options")[1]
    problems += [] if options["allowed_folders"] == [] and options["allowed_folders_not_there_now"] == [str(gone)] else [f"no folder left: {options['allowed_folders']}, {options['allowed_folders_not_there_now']}"]
    alone.close()
    step("an allowed folder that is gone", problems)
finally:
    try:
        host.close()
    except Exception:
        pass
    shutil.rmtree(tmp, ignore_errors=True)
sys.exit(1 if failed else 0)

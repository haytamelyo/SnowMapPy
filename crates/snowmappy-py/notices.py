"""Write THIRD-PARTY-NOTICES.txt at the root of the repository: the licences of the Rust packages
compiled into the wheels, each followed by the packages it covers. The wheels and the source
distribution carry the file beside LICENSE (`license-files` in pyproject.toml).

  python crates/snowmappy-py/notices.py           after a change of Cargo.lock
  python crates/snowmappy-py/notices.py --check   exit 1 if the file is not the one it would write
"""
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "THIRD-PARTY-NOTICES.txt"
# the systems release.yml builds wheels for
TARGETS = ["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "x86_64-apple-darwin", "aarch64-apple-darwin"]
LICENCE_FILE = re.compile(r"^(licen[cs]e|copying|notice|copyright)", re.I)
SOURCE_FILE = re.compile(r"\.(rs|toml|json|html)$", re.I)

command = ["cargo", "metadata", "--format-version", "1", "--locked", *(word for t in TARGETS for word in ("--filter-platform", t))]
meta = json.loads(subprocess.run(command, cwd=ROOT, check=True, stdout=subprocess.PIPE).stdout)
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}

# the normal dependencies of the compiled core: what is built only to build it is not in a wheel
todo, seen = [p["id"] for p in meta["packages"] if p["name"] == "snowmappy-py"], set()
while todo:
    if (package := todo.pop()) not in seen:
        seen.add(package)
        todo += [d["pkg"] for d in nodes[package]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]

texts, bare = {}, []  # a licence text without its spacing -> (the text, the packages it covers)
for p in sorted((packages[i] for i in seen), key=lambda p: (p["name"], p["version"])):
    if p["source"] is None:
        continue  # SnowMapPy's own
    name = f"{p['name']} {p['version']}"
    files = sorted((f for f in Path(p["manifest_path"]).parent.iterdir() if f.is_file() and LICENCE_FILE.match(f.name) and not SOURCE_FILE.search(f.name)), key=lambda f: f.name)
    for f in files:
        text = "\n".join(line.rstrip() for line in f.read_text(encoding="utf-8").strip().splitlines())
        texts.setdefault(" ".join(text.split()), (text, []))[1].append(name)
    if not files:
        bare.append(f"{name} ({p['license'] or 'licence not stated'})")

rule = "=" * 78
lines = [
    "The compiled core of SnowMapPy (SnowMapPy/_core) contains the open-source Rust packages below.",
    "Each licence is followed by the packages it covers; not every package is in the wheel of every",
    "system. SnowMapPy itself is under the MIT licence, in LICENSE.",
    "",
]
for text, names in texts.values():
    lines += [rule, ", ".join(dict.fromkeys(names)), rule, "", text, ""]
if bare:
    lines += [rule, "These packages ship no licence file; the licence they declare is in brackets:", rule, "", *bare, ""]
said = "\n".join(lines)
if "--check" in sys.argv:
    same = OUT.is_file() and OUT.read_text(encoding="utf-8") == said
    print(f"{OUT.name}: {'up to date' if same else 'not up to date: run python crates/snowmappy-py/notices.py'}")
    sys.exit(0 if same else 1)
OUT.write_text(said, encoding="utf-8", newline="\n")
print(f"{OUT.name}: {len(seen)} packages, {len(texts)} licence texts, {len(bare)} without a file, {OUT.stat().st_size // 1024} KB")

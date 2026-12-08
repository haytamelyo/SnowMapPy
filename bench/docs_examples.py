"""Static look at the Python examples in docs/ and README.md: do their calls fit the public signatures?

Run with the reference's interpreter, so the signatures are the reference's:
  .venv-ref/Scripts/python -I bench/docs_examples.py
"""
import ast
import importlib
import inspect
import re
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent
public = {}
for module in ("SnowMapPy", "SnowMapPy.core", "SnowMapPy.cloud"):
    m = importlib.import_module(module)
    for name in m.__all__:
        public[name] = getattr(m, name)

files = [root / "README.md", *sorted((root / "docs").rglob("*.md"))]
blocks = problems = calls = 0
for f in files:
    for code in re.findall(r"```python\n(.*?)```", f.read_text(encoding="utf-8"), flags=re.S):
        blocks += 1
        try:
            tree = ast.parse(code)
        except SyntaxError as e:
            # signature listings and fragments are not examples
            continue
        imported = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.ImportFrom) and node.module and node.module.startswith("SnowMapPy"):
                for alias in node.names:
                    imported.add(alias.name)
                    try:
                        mod = importlib.import_module(node.module)
                        if alias.name != "*" and not hasattr(mod, alias.name):
                            problems += 1
                            print(f"{f.relative_to(root)}: `from {node.module} import {alias.name}` does not exist")
                    except Exception as e:
                        problems += 1
                        print(f"{f.relative_to(root)}: `import {node.module}` fails: {type(e).__name__}: {e}")
            if isinstance(node, ast.Call):
                name = node.func.id if isinstance(node.func, ast.Name) else node.func.attr if isinstance(node.func, ast.Attribute) else None
                if name in public and callable(public[name]) and not inspect.isclass(public[name]):
                    calls += 1
                    try:
                        sig = inspect.signature(public[name])
                    except (TypeError, ValueError):
                        continue
                    if any(k.arg is None for k in node.keywords) or any(isinstance(a, ast.Starred) for a in node.args):
                        continue
                    try:
                        sig.bind(*[None] * len(node.args), **{k.arg: None for k in node.keywords})
                    except TypeError as e:
                        problems += 1
                        print(f"{f.relative_to(root)}: {name}(...): {e}")
print(f"{len(files)} files, {blocks} python blocks, {calls} calls of public functions, {problems} problems")

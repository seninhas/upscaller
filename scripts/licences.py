"""Writes the licences of everything built into the programs, for the release packages.

usage: python scripts/licences.py THIRD-PARTY-LICENCES.txt
"""
import json
import pathlib
import subprocess
import sys

NAMES = ("licen", "copying", "notice", "unlicense", "copyright")
MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy of this software
and associated documentation files (the "Software"), to deal in the Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute,
sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT
OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE."""

meta = json.loads(subprocess.run(
    ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", "x86_64-pc-windows-msvc"],
    check=True, capture_output=True).stdout)
used = {n["id"] for n in meta["resolve"]["nodes"]}
packages = sorted((p for p in meta["packages"] if p["id"] in used and p["name"] != "upscaler"), key=lambda p: p["name"])

out = ["The programs contain the open-source software below.",
       "The AI models and their licences are described in assets/onnx/README.md.",
       "DirectML.dll and the Visual C++ runtime files are Microsoft's, included under its terms for\n"
       "redistribution.",
       "=" * 78 + "\nONNX Runtime (https://github.com/microsoft/onnxruntime), MIT\n\n"
       "Copyright (c) Microsoft Corporation\n\n" + MIT,
       "=" * 78 + "\nThe prompt rewriter's instructions, from Comfy-Org's workflow_templates\n"
       "(https://github.com/Comfy-Org/workflow_templates), MIT\n\n"
       "Copyright (c) 2023-present Comfy Org\n\n" + MIT]
seen = {}  # The same text is written once.
for p in packages:
    text = [f"{p['name']} {p['version']} ({p['repository'] or 'https://crates.io/crates/' + p['name']}), {p['license']}"]
    if p["authors"]:
        text.append("Authors: " + ", ".join(p["authors"]))
    files = sorted(f for f in pathlib.Path(p["manifest_path"]).parent.iterdir() if f.is_file() and f.name.lower().startswith(NAMES))
    for f in files:
        body = f.read_text("utf-8", errors="replace").strip()
        first = seen.setdefault(" ".join(body.split()), f"{p['name']}, {f.name}")
        text.append(body if first == f"{p['name']}, {f.name}" else f"[{f.name}: the same text as {first}]")
    out.append("=" * 78 + "\n" + "\n\n".join(text))
pathlib.Path(sys.argv[1]).write_text("\n\n".join(out) + "\n", "utf-8")
print(len(packages), "packages")

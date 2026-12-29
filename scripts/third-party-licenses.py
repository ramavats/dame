"""Print the license texts of everything compiled into dm, for the release archives.

Usage: third-party-licenses.py <target triple>
"""

import json
import pathlib
import subprocess
import sys

target = sys.argv[1]


def cargo(*args):
    return subprocess.run(
        ["cargo", *args], check=True, stdout=subprocess.PIPE, encoding="utf-8"
    ).stdout


tree = cargo(
    "tree", "--locked", "-p", "dame", "-e", "normal", "--target", target,
    "--prefix", "none", "--no-dedupe", "-f", "{p}",
)  # fmt: skip
used = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
metadata = json.loads(cargo("metadata", "--locked", "--format-version", "1"))

sys.stdout.reconfigure(encoding="utf-8")
print("dm includes the following open-source packages.")
for p in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
    if p["source"] is None or (p["name"], "v" + p["version"]) not in used:
        continue
    print(f"\n{'=' * 78}\n{p['name']} {p['version']}: {p['license'] or 'see below'}")
    print(p["repository"] or "")
    folder = pathlib.Path(p["manifest_path"]).parent
    names = ("license", "licence", "copying", "notice", "copyright", "unlicense")
    files = [
        f for f in sorted(folder.iterdir())
        if f.is_file() and f.name.lower().startswith(names)
    ]  # fmt: skip
    if not files:
        print("(No license file in the package. Its license is named above.)")
        print("Authors: " + ", ".join(p["authors"]))
    for f in files:
        print(f"\n--- {f.name}\n{f.read_text(encoding='utf-8', errors='replace').strip()}")

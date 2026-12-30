#!/usr/bin/env python3
"""Print the licenses of all Rust crates that are part of the programs.

Usage: python3 -I scripts/licenses.py TARGET...    (from the root of the repository)
"""

import json
import re
import subprocess
import sys
from pathlib import Path

NAME = re.compile(r"(licen[cs]e|copying|copyright|notice|unlicense)", re.IGNORECASE)
CODE = {".rs", ".py", ".go", ".c", ".h", ".sh", ".toml", ".json"}


def used(metadata):
    """Packages that the program needs when it runs, or that create a part of it."""
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    found, waiting = set(), [metadata["resolve"]["root"]]
    while waiting:
        package = waiting.pop()
        if package in found:
            continue
        found.add(package)
        for dependency in nodes[package]["deps"]:
            if any(kind["kind"] != "dev" for kind in dependency["dep_kinds"]):
                waiting.append(dependency["pkg"])
    return found - {metadata["resolve"]["root"]}


def main():
    command = ["cargo", "metadata", "--locked", "--format-version", "1"]
    for target in sys.argv[1:]:
        command += ["--filter-platform", target]
    metadata = json.loads(subprocess.run(command, check=True, stdout=subprocess.PIPE).stdout)
    names = used(metadata)
    packages = [package for package in metadata["packages"] if package["id"] in names]
    texts = {}
    for package in sorted(packages, key=lambda package: (package["name"], package["version"])):
        title = f"{package['name']} {package['version']} ({package['license']})"
        directory = Path(package["manifest_path"]).parent
        files = [
            file
            for file in sorted(directory.rglob("*"))
            if file.is_file() and NAME.search(file.name) and file.suffix not in CODE
        ]
        if not files:
            print(f"{title}: https://crates.io/crates/{package['name']}\n")
        for file in files:
            text = file.read_text(encoding="utf-8", errors="replace").strip()
            texts.setdefault(text, []).append(title)
    for text, titles in texts.items():
        print("=" * 80)
        print("\n".join(dict.fromkeys(titles)))
        print(f"{'-' * 80}\n{text}\n")


main()

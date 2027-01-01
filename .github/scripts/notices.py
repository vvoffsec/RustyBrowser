"""Writes the licenses of all outside code in the programs, with the notices of its authors, because
most of them ask for that. Call it from the main folder: notices.py FILE"""

import json
import re
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

NOTICE = re.compile(r"(un)?licen[cs]e|copying|copyright|notice|ofl", re.I)
# These aren't in the programs.
ELSEWHERE = {"test", "tests", "benches", "examples", "fuzz", "node_modules", "target", ".git"}
# Each of its fonts has a text with the name of the font.
FONTS = "epaint_default_fonts"
CODE = {".rs", ".py", ".js", ".c", ".cc", ".cpp", ".h", ".sh", ".toml", ".json", ".html", ".css"}

machine = re.search("host: (.*)", subprocess.check_output(["rustc", "-vV"], text=True))[1]
packages = {}
for manifest in ["Cargo.toml", "vault/Cargo.toml"]:
    command = ["cargo", "metadata", "--locked", "--format-version=1", "--filter-platform", machine]
    data = json.loads(subprocess.check_output([*command, "--manifest-path", manifest]))
    nodes = {node["id"]: node for node in data["resolve"]["nodes"]}
    waiting = list(data["workspace_members"])
    used = set(waiting)
    while waiting:
        for other in nodes[waiting.pop()]["deps"]:
            # Tools for building and testing stay here.
            is_in = any(kind["kind"] is None for kind in other["dep_kinds"])
            if is_in and other["pkg"] not in used:
                used.add(other["pkg"])
                waiting.append(other["pkg"])
    used -= set(data["workspace_members"])
    packages |= {package["id"]: package for package in data["packages"] if package["id"] in used}

texts = defaultdict(set)
place = "https://github.com/rust-lang/rust"
alone = [f"Rust's standard library: MIT OR Apache-2.0, by The Rust Project contributors, {place}"]
for package in packages.values():
    name = f"{package['name']} {package['version']}"
    folder = Path(package["manifest_path"]).parent
    found = False
    for path in sorted(folder.rglob("*")):
        inside = path.relative_to(folder)
        if ELSEWHERE.intersection(inside.parts) or path.suffix.lower() in CODE:
            continue
        is_font_text = package["name"] == FONTS and path.suffix == ".txt"
        if (NOTICE.match(path.name) or is_font_text) and path.is_file():
            text = path.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n").strip()
            if text:
                texts[text].add(name)
                found = True
    if not found:
        authors = ", ".join(re.sub(r" *<.*?>", "", author) for author in package["authors"])
        place = package["repository"] or "https://crates.io"
        alone.append(f"{name}: {package['license']}, by {authors or 'its authors'}, {place}")

line = "\n\n" + "=" * 80 + "\n"
with open(sys.argv[1], "w", encoding="utf-8", newline="\n") as file:
    file.write("RustyBrowser is under the MPL 2.0. It contains code of others, under these licenses.\n")
    file.write("The code of each of them is at https://crates.io or in the folder `vendor` of\n")
    file.write("https://github.com/vvoffsec/RustyBrowser.\n")
    for text, names in sorted(texts.items(), key=lambda item: sorted(item[1])):
        file.write(f"{line}{', '.join(sorted(names))}\n\n{text}")
    file.write(f"{line}These come without a text of their own. The texts of their licenses are above:\n\n")
    file.write("\n".join(sorted(alone)) + "\n")
print(f"{len(packages)} packages, {len(texts)} texts, {len(alone)} without", file=sys.stderr)

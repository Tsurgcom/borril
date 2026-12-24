#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
if [[ $# != 1 || ! $1 =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
    echo "Usage: scripts/bump-version.sh X.Y.Z" >&2
    exit 2
fi

current="$(.github/scripts/check-versions.sh)"
python3 - "$current" "$1" <<'PY'
import re
import sys
from pathlib import Path

old, new = sys.argv[1:]
if tuple(map(int, new.split("."))) <= tuple(map(int, old.split("."))):
    sys.exit(f"Choose a version higher than {old}.")

changes = {}


def update(path, pattern, replacement, *, required=True):
    text = changes.get(path)
    if text is None:
        text = path.read_text()
    updated, count = re.subn(pattern, lambda m: m[1] + replacement, text, flags=re.M)
    if required and not count:
        sys.exit(f"Could not find the expected version in {path}.")
    if count:
        changes[path] = updated


version = re.escape(old)
for path in (Path("website/package.json"), Path("sdk/typescript/package.json"), Path("sdk/typescript/package-lock.json")):
    update(path, rf'^(  "version": "){version}(?=")', new)
update(Path("sdk/typescript/package-lock.json"), rf'^(    "": \{{\n(?:      .*\n)*?      "version": "){version}(?=")', new)
for path in (Path("Cargo.toml"), Path("sdk/python/pyproject.toml")):
    update(path, rf'^(version = "){version}(?=")', new)
for path in Path("crates").glob("*/Cargo.toml"):
    update(path, rf'^(borril[a-z-]* = .*?version = "){version}(?=")', new, required=False)
for path in (Path("Cargo.lock"), Path("sdk/python/uv.lock")):
    update(path, rf'^(name = "borril[a-z-]*"\nversion = "){version}(?=")', new)

for path in [Path("README.md"), *Path("website/content/docs").rglob("*.mdx"), *Path("skills/borril").rglob("*.md")]:
    update(path, rf'(borrild? |borril SDK |"(?:borril_)?version":\s*"){version}\b', new, required=False)
    update(path, rf'(--release v|such as `v|Borril v|--help` \(v|ghcr\.io/tsurgcom/borrild:|tagged `|releases/download/v|borril-(?=\d+\.\d+\.\d+-py3-none-any\.whl)|--tag v|tag = "v|borril==){version}(?![.\w])',
           new, required=False)

for path, text in changes.items():
    path.write_text(text)
print(f"Updated {len(changes)} files from {old} to {new}.")
PY
.github/scripts/check-versions.sh

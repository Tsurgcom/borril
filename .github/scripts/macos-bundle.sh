#!/bin/sh
# Packs the macOS archives, their wheels and the self-test into one file to copy to a Mac.
#
#   .github/scripts/macos-bundle.sh DIST OUT.tar.gz
#
# DIST holds borril-TAG-darwin-ARCH.tar.gz for one or both architectures. The script builds
# the pure wheel with uv, makes a macOS wheel from each archive with platform_wheel.py and
# writes OUT.tar.gz, which unpacks to borril-macos-selftest/. On the Mac:
#
#   tar -xzf borril-macos-selftest.tar.gz && sh borril-macos-selftest/selftest.sh

set -eu

[ $# -eq 2 ] || { printf 'usage: macos-bundle.sh DIST OUT.tar.gz\n' >&2; exit 2; }
dist=$(cd "$1" && pwd -P)
out=$2
root=$(cd "$(dirname "$0")/../.." && pwd -P)
work=$(mktemp -d "${TMPDIR:-/tmp}/borril-bundle.XXXXXX")
trap 'rm -rf "$work"' EXIT
stage=$work/borril-macos-selftest
mkdir -p "$stage" "$work/pure" "$work/bin"

uv build --project "$root/sdk/python" --wheel --out-dir "$work/pure" >/dev/null
pure=$(find "$work/pure" -name 'borril-*-py3-none-any.whl' | head -n 1)
for archive in "$dist"/borril-*-darwin-*.tar.gz; do
	[ -f "$archive" ] || continue
	name=$(basename "$archive" .tar.gz)
	tar -xzf "$archive" -C "$work/bin"
	python3 -I "$root/sdk/python/scripts/platform_wheel.py" "$pure" \
		--borrild "$work/bin/$name/bin/borrild" --borril "$work/bin/$name/bin/borril" \
		--out "$stage"
	cp "$archive" "$stage/"
done
cp "$root/.github/scripts/macos-selftest.sh" "$stage/selftest.sh"
cp "$root/scripts/install.sh" "$root/scripts/uninstall.sh" "$stage/"
tar -C "$work" -czf "$out" borril-macos-selftest
printf '%s\n' "$out"

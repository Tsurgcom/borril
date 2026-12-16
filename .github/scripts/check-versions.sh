#!/usr/bin/env bash
# Check that the Cargo workspace, its internal dependencies and the Python SDK share one
# version, and print it.
#
#   .github/scripts/check-versions.sh

set -euo pipefail

cd "$(dirname "$0")/../.."

cargo_version="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)"
python_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' sdk/python/pyproject.toml | head -n 1)"
lock_version="$(sed -n '/^name = "borril"$/{n;s/^version = "\(.*\)"$/\1/p;}' sdk/python/uv.lock)"

failed=0
fail() {
	echo "::error::$1" >&2
	failed=1
}

[[ "$cargo_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "the workspace version in Cargo.toml is '$cargo_version', not X.Y.Z"
[ "$python_version" = "$cargo_version" ] || fail "sdk/python/pyproject.toml is $python_version but Cargo.toml is $cargo_version"
[ "$lock_version" = "$cargo_version" ] || fail "sdk/python/uv.lock records borril $lock_version but Cargo.toml is $cargo_version"

while IFS= read -r line; do
	fail "an internal dependency does not ask for $cargo_version: $line"
done < <(grep -Hn -E '^(borril[a-z-]*) = \{[^}]*version = "' crates/*/Cargo.toml | grep -v "version = \"$cargo_version\"" || true)

while IFS= read -r line; do
	fail "an internal dependency has no version, so cargo publish would refuse it: $line"
done < <(for manifest in crates/*/Cargo.toml; do
	sed -n '/^\[dependencies\]/,/^\[/{/^borril[a-z-]* = {.*path = /{/version = /!{=;p;}}}' "$manifest" |
		paste -d: - - | sed "s|^|$manifest:|"
done)

if ! grep -q "^name = \"borrild\"$" Cargo.lock ||
	[ "$(sed -n '/^name = "borrild"$/{n;s/^version = "\(.*\)"$/\1/p;}' Cargo.lock)" != "$cargo_version" ]; then
	fail "Cargo.lock is stale; run cargo update --workspace"
fi

[ "$failed" = 0 ] || exit 1
echo "$cargo_version"

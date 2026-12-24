#!/usr/bin/env bash
# Run the checks CI runs, all of them or only the named parts.
#
#   .github/scripts/check.sh [rust] [wasm] [soup] [python] [typescript] [scripts]
#
# python and typescript build borrild and borril first. CARGO_BUILD_JOBS limits build concurrency.

set -euo pipefail

cd "$(dirname "$0")/../.."

binaries() {
	cargo build --locked --bin borrild --bin borril
}

check_rust() {
	cargo fmt --all -- --check
	cargo clippy --locked --workspace --all-targets -- -D warnings
	cargo clippy --locked --workspace --all-targets --features borril-runtime/postgres,borrild/postgres -- -D warnings
	cargo test --locked --workspace
}

check_wasm() {
	cargo build --locked --target wasm32-unknown-unknown -p borril-plugin-guest -p unit-convert -p borril-plugin-probe
}

check_soup() (
	cd provider-soup
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo test --locked
)

check_python() {
	binaries
	uv run --locked --project sdk/python ruff format --check sdk/python
	uv run --locked --project sdk/python ruff check sdk/python
	uv run --locked --project sdk/python mypy --config-file sdk/python/pyproject.toml sdk/python/borril sdk/python/examples
	BORRIL_REQUIRE_NATIVE_CLI=1 uv run --locked --project sdk/python python sdk/python/tests/run_parallel.py
}

check_typescript() {
	binaries
	(
		cd sdk/typescript
		npm ci --no-audit --no-fund
		npm run check
		npm run lint
		npm run build
		node scripts/check-parity.ts
		npm test
	)
}

check_scripts() {
	./.github/scripts/check-versions.sh
	uvx --from shellcheck-py==0.12.0.1 shellcheck -s sh scripts/install.sh scripts/uninstall.sh
	uvx --from shellcheck-py==0.12.0.1 shellcheck .github/scripts/*.sh
	uvx --from actionlint-py==1.7.12.25 actionlint
}

[ $# -gt 0 ] || set -- scripts rust wasm soup python typescript

for part; do
	case "$part" in
	rust | wasm | soup | python | typescript | scripts) ;;
	*)
		echo "check.sh: unknown part '$part'; use rust, wasm, soup, python, typescript or scripts" >&2
		exit 2
		;;
	esac
done

for part; do
	echo "== $part"
	"check_$part"
done
echo "== passed: $*"

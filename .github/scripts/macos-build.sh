#!/bin/sh
# Build borrild and borril on a Mac, for that Mac's own architecture, and package them.
#
#   .github/scripts/macos-build.sh arm64|amd64 TAG OUTDIR
#
# Fails unless both binaries target macOS 12.0, load only system libraries and carry a
# valid ad-hoc signature, then writes OUTDIR/borril-TAG-darwin-ARCH.tar.gz.

set -eu

MACOS_MIN=12.0

die() {
	printf 'macos-build.sh: %s\n' "$*" >&2
	exit 1
}

[ $# -eq 3 ] || die "usage: macos-build.sh arm64|amd64 TAG OUTDIR"
arch=$1
tag=$2
out=$3
case $arch in
arm64) target=aarch64-apple-darwin machine=arm64 ;;
amd64) target=x86_64-apple-darwin machine=x86_64 ;;
*) die "arch must be arm64 or amd64, not $arch" ;;
esac
[ "$(uname -s)" = Darwin ] || die "this builds on a Mac; macos-cross.sh builds on Linux"
[ "$(uname -m)" = "$machine" ] || die "this Mac is $(uname -m), not $machine"

root=$(cd "$(dirname "$0")/../.." && pwd -P)
mkdir -p "$out"
cd "$root"

CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=symbols \
	MACOSX_DEPLOYMENT_TARGET=$MACOS_MIN \
	cargo build --locked --release --target "$target" --bin borrild --bin borril

for binary in borrild borril; do
	path=$root/target/$target/release/$binary
	codesign --force --sign - "$path"
	codesign --verify --strict "$path"
	[ "$(lipo -archs "$path")" = "$machine" ] || die "$binary is not a $machine binary"
	minos=$(otool -l "$path" | awk '$1 == "minos" { print $2 }')
	[ "$minos" = "$MACOS_MIN" ] || die "$binary needs macOS $minos, expected $MACOS_MIN"
	others=$(otool -L "$path" | awk 'NR > 1 && $1 !~ /^\/(usr\/lib|System\/Library)\// { print $1 }')
	[ -z "$others" ] || die "$binary loads libraries outside the system: $others"
done

name=borril-$tag-darwin-$arch
stage=$(mktemp -d "${TMPDIR:-/tmp}/borril-build.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name/bin"
cp "$root/target/$target/release/borrild" "$root/target/$target/release/borril" "$stage/$name/bin/"
chmod 755 "$stage/$name/bin/borrild" "$stage/$name/bin/borril"
cp "$root/LICENSE" "$root/README.md" "$stage/$name/"
COPYFILE_DISABLE=1 tar -C "$stage" --uid 0 --gid 0 --numeric-owner -czf "$out/$name.tar.gz" "$name"
printf '%s\n' "$out/$name.tar.gz"

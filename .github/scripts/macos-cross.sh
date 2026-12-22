#!/bin/sh
# Cross-build borrild and borril for macOS on Linux and package them.
#
#   .github/scripts/macos-cross.sh arm64|amd64 TAG OUTDIR
#
# Links with zig against zig's own libSystem and the stub libraries in deploy/macos/stubs,
# never Apple's SDK, then checks the result with check_macos_binary.py and writes
# OUTDIR/borril-TAG-darwin-ARCH.tar.gz. Uses zig from PATH when it is ZIG_VERSION, else
# downloads that release from ziglang.org into target/ and checks its SHA-256.

set -eu

ZIG_VERSION=0.17.1
ZIG_SHA256_x86_64=3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a
ZIG_SHA256_aarch64=a1546d5646eb184437918d6635ca6b762a0e889eac09cef720ee7a1ed3fe7795
MACOS_MIN=12.0

die() {
	printf 'macos-cross.sh: %s\n' "$*" >&2
	exit 1
}

[ $# -eq 3 ] || die "usage: macos-cross.sh arm64|amd64 TAG OUTDIR"
arch=$1
tag=$2
out=$3
case $arch in
arm64) target=aarch64-apple-darwin zigarch=aarch64 machoarch=arm64 ;;
amd64) target=x86_64-apple-darwin zigarch=x86_64 machoarch=x86_64 ;;
*) die "arch must be arm64 or amd64, not $arch" ;;
esac

root=$(cd "$(dirname "$0")/../.." && pwd -P)
stubs=$root/deploy/macos/stubs
tools=$root/target/macos-cross
mkdir -p "$tools" "$out"

zig=$(command -v zig || :)
if [ -z "$zig" ] || [ "$("$zig" version)" != "$ZIG_VERSION" ]; then
	host=$(uname -m)
	case $host in
	x86_64) sum=$ZIG_SHA256_x86_64 ;;
	aarch64) sum=$ZIG_SHA256_aarch64 ;;
	*) die "no pinned zig for $host" ;;
	esac
	dir=$tools/zig-$host-linux-$ZIG_VERSION
	if [ ! -x "$dir/zig" ]; then
		archive=$tools/zig-$ZIG_VERSION.tar.xz
		curl -fsSL -o "$archive" "https://ziglang.org/download/$ZIG_VERSION/zig-$host-linux-$ZIG_VERSION.tar.xz"
		printf '%s  %s\n' "$sum" "$archive" | sha256sum --check --quiet ||
			die "zig $ZIG_VERSION failed its checksum"
		tar -xJf "$archive" -C "$tools"
		rm -f "$archive"
	fi
	zig=$dir/zig
fi

wrap=$tools/bin-$zigarch
mkdir -p "$wrap"
cat >"$wrap/cc" <<EOF
#!/bin/sh
for arg in "\$@"; do
	case \$arg in --target=*) ;; *) set -- "\$@" "\$arg" ;; esac
	shift
done
exec "$zig" cc -target $zigarch-macos.$MACOS_MIN "\$@"
EOF
cat >"$wrap/ar" <<EOF
#!/bin/sh
exec "$zig" ar "\$@"
EOF
chmod 755 "$wrap/cc" "$wrap/ar"

upper=$(printf '%s' "$target" | tr 'a-z-' 'A-Z_')
lower=$(printf '%s' "$target" | tr '-' '_')
env "CC_$lower=$wrap/cc" "AR_$lower=$wrap/ar" \
	"CARGO_TARGET_${upper}_LINKER=$wrap/cc" \
	"CARGO_TARGET_${upper}_RUSTFLAGS=-C link-arg=-L$stubs -C link-arg=-F$stubs -C link-arg=-s -C link-arg=-Wl,-x" \
	CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=none \
	MACOSX_DEPLOYMENT_TARGET=$MACOS_MIN \
	cargo build --locked --release --target "$target" --bin borrild --bin borril

bin=$root/target/$target/release
python3 -I "$root/.github/scripts/check_macos_binary.py" --arch "$machoarch" \
	--minos "$MACOS_MIN" --stubs "$stubs" "$bin/borrild" "$bin/borril"

name=borril-$tag-darwin-$arch
stage=$tools/stage-$arch
rm -rf "$stage"
mkdir -p "$stage/$name/bin"
cp "$bin/borrild" "$bin/borril" "$stage/$name/bin/"
chmod 755 "$stage/$name/bin/borrild" "$stage/$name/bin/borril"
cp "$root/LICENSE" "$root/README.md" "$stage/$name/"
tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "$out/$name.tar.gz" "$name"
rm -rf "$stage"
printf '%s\n' "$out/$name.tar.gz"

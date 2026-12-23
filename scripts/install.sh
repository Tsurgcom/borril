#!/bin/sh
set -eu

DEFAULT_REPO=Tsurgcom/borril
TAG_PATTERN='^v[0-9]+\.[0-9]+(\.[0-9]+(-nightly\.[0-9a-f]{7})?|\.[0-9a-f]{7})?$'

usage() {
	cat <<'EOF'
Usage: install.sh [--channel stable|nightly] [--release TAG] [--repo OWNER/NAME] [--prefix DIR]
                  [--python PATH | --project DIR]

Installs borril and borrild for Linux on amd64 or arm64, or for macOS on Apple silicon
or Intel (experimental).

  --channel stable|nightly
                         stable is the newest release; nightly is the newest nightly build
                         (env BORRIL_CHANNEL, default stable)
  --release TAG          install exactly this release, such as v0.3.0 or v0.3.1-nightly.85f1279
                         (env BORRIL_RELEASE; overrides --channel)
  --repo OWNER/NAME      the GitHub repository (env BORRIL_REPO, default Tsurgcom/borril)
  --prefix DIR           where the commands go (env BORRIL_PREFIX, default ~/.local/bin)
  --python PATH          install the matching SDK into this virtual environment with uv
  --project DIR          pin the SDK to this release in a uv project and sync it
  -h, --help             show this help

The installed files are recorded in ${XDG_DATA_HOME:-~/.local/share}/borril/install-manifest
for uninstall.sh.
EOF
}

wordmark() {
	cat <<'EOF'

██████▄                       ██ ██
██   ██ ▄█████▄ ██▄██▄ ██▄██▄ ▄▄ ██
██████▄ ██   ██ ██▀ ▀  ██▀ ▀  ██ ██
██   ██ ██   ██ ██     ██     ██ ██
██████▀ ▀█████▀ ██     ██     ██ ██

EOF
}

say() {
	printf '%s\n' "$*" >&2
}

die() {
	printf 'install.sh: %s\n' "$*" >&2
	exit 1
}

need() {
	command -v "$1" >/dev/null 2>&1 || die "$1 is required but was not found"
}

json_flatten() {
	awk '
	function path(   p, j) {
		p = ""
		for (j = 1; j <= d; j++) p = p (type[j] == "a" ? "[" idx[j] "]" : "." key[j])
		return p
	}
	{ buf = buf $0 "\n" }
	END {
		n = length(buf); d = 0; i = 1
		while (i <= n) {
			c = substr(buf, i, 1)
			if (c == "{") { d++; type[d] = "o"; key[d] = ""; want = 1; i++ }
			else if (c == "[") { d++; type[d] = "a"; idx[d] = 0; i++ }
			else if (c == "}" || c == "]") { d--; i++ }
			else if (c == ",") { if (type[d] == "a") idx[d]++; else want = 1; i++ }
			else if (c == ":") { want = 0; i++ }
			else if (c == "\"") {
				s = ""; i++
				while (i <= n) {
					c = substr(buf, i, 1)
					if (c == "\\") { s = s substr(buf, i, 2); i += 2 }
					else if (c == "\"") { i++; break }
					else { s = s c; i++ }
				}
				if (type[d] == "o" && want) key[d] = s
				else print path() "\t" s
			}
			else if (c == " " || c == "\t" || c == "\r" || c == "\n") { i++ }
			else {
				s = ""
				while (i <= n) {
					c = substr(buf, i, 1)
					if (c == "," || c == "}" || c == "]" || c == " " || c == "\t" || c == "\r" || c == "\n") break
					s = s c; i++
				}
				print path() "\t" s
			}
		}
	}'
}

json_get() {
	awk -F '\t' -v k="$2" '$1 == k { print $2; exit }' "$1"
}

fetch() {
	code=$(curl -sSL -H "Accept: $3" -H "X-GitHub-Api-Version: 2022-11-28" \
		-o "$2" -w '%{http_code}' "$1") || code=000
	case $code in
	2??) return 0 ;;
	000) die "$4: could not connect to $api" ;;
	404) [ "$1" != "$api/repos/$repo/releases/latest" ] ||
		die "$repo has no stable release yet; install the newest nightly build with --channel nightly" ;;
	esac
	die "$4: HTTP $code"
}

sha256_of() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | awk '{ print $1 }'
	elif command -v shasum >/dev/null 2>&1; then
		shasum -a 256 "$1" | awk '{ print $1 }'
	else
		die "sha256sum or shasum is required"
	fi
}

asset_id() {
	awk -F '\t' -v want="$2" '
		{ seen[$1] = $2 }
		$1 ~ /^\.assets\[[0-9]+\]\.name$/ && $2 == want { target = $1; sub(/\.name$/, ".id", target) }
		END { if (target != "" && (target in seen)) print seen[target] }' "$1"
}

download_asset() {
	id=$(asset_id "$tmp/release.tsv" "$1")
	[ -n "$id" ] || die "release $tag has no asset named $1"
	fetch "$api/repos/$repo/releases/assets/$id" "$2" application/octet-stream "downloading $1"
}

resolve_release() {
	if [ -n "$release" ]; then
		fetch "$api/repos/$repo/releases/tags/$release" "$tmp/release.json" \
			application/vnd.github+json "release $release in $repo"
	elif [ "$channel" = stable ]; then
		fetch "$api/repos/$repo/releases/latest" "$tmp/release.json" \
			application/vnd.github+json "latest stable release of $repo"
	else
		fetch "$api/repos/$repo/releases?per_page=100" "$tmp/releases.json" \
			application/vnd.github+json "releases of $repo"
		json_flatten <"$tmp/releases.json" >"$tmp/releases.tsv"
		pick=$(awk -F '\t' '
			{ split($1, parts, "."); r = parts[1]; f = substr($1, length(r) + 2) }
			f == "tag_name" { tagof[r] = $2; if (!(r in order)) { order[r] = ++count; rel[count] = r } }
			f == "prerelease" { pre[r] = $2 }
			f == "draft" { draft[r] = $2 }
			f == "published_at" { published[r] = $2 }
			END {
				best = ""
				for (i = 1; i <= count; i++) {
					r = rel[i]
					if (pre[r] == "true" && draft[r] != "true" &&
					(tagof[r] ~ /^v[0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]$/ ||
					tagof[r] ~ /^v[0-9]+\.[0-9]+\.[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]$/)) {
						if (best == "" || published[r] > published[best]) best = r
					}
				}
				if (best != "") print tagof[best]
			}' "$tmp/releases.tsv")
		[ -n "$pick" ] || die "$repo has no nightly build"
		fetch "$api/repos/$repo/releases/tags/$pick" "$tmp/release.json" \
			application/vnd.github+json "release $pick in $repo"
	fi
	json_flatten <"$tmp/release.json" >"$tmp/release.tsv"
	tag=$(json_get "$tmp/release.tsv" .tag_name)
	[ -n "$tag" ] || die "the release response from $api has no tag_name"
}

install_completions() {
	case ${SHELL:-} in
	*/bash)
		shell=bash
		dest=${XDG_DATA_HOME:-$HOME/.local/share}/bash-completion/completions/borril
		;;
	*/fish)
		shell=fish
		dest=${XDG_CONFIG_HOME:-$HOME/.config}/fish/completions/borril.fish
		;;
	*) return 0 ;;
	esac
	"$prefix/borril" completions "$shell" >"$tmp/completions" 2>/dev/null || return 0
	grep -q '^ *complete ' "$tmp/completions" || return 0
	mkdir -p "${dest%/*}" 2>/dev/null || return 0
	cp "$tmp/completions" "$dest" 2>/dev/null || return 0
	printf '%s\n' "$dest" >>"$tmp/files"
	say "  installed $dest"
}

install_sdk() {
	[ -n "$python" ] || [ -n "$project" ] || return 0
	ref=$tag
	if [ "$(json_get "$tmp/release.tsv" .prerelease)" = true ]; then
		commit=$(json_get "$tmp/release.tsv" .target_commitish)
		if printf '%s\n' "$commit" | grep -Eq '^[0-9a-f]{40}$'; then
			ref=$commit
		fi
	fi
	wheel="borril-${tag#v}-py3-none-any.whl"
	source_spec="borril @ https://github.com/$repo/archive/$ref.tar.gz#subdirectory=sdk/python"
	if [ -n "$(asset_id "$tmp/release.tsv" "$wheel")" ]; then
		source_spec="borril @ https://github.com/$repo/releases/download/$tag/$wheel"
	else
		wheel=
	fi
	if [ -n "$project" ]; then
		need_uv
		[ -f "$project/pyproject.toml" ] || die "no pyproject.toml in $project"
		if [ "$repo" = "$DEFAULT_REPO" ] && [ "$(json_get "$tmp/release.tsv" .prerelease)" != true ]; then
			uv add --project "$project" "borril==${tag#v}" && return
			say "borril ${tag#v} is not on PyPI. Pinning the release download instead."
		fi
		uv add --project "$project" "$source_spec" ||
			die "could not update the uv project"
		return
	fi
	if [ -z "$wheel" ]; then
		need_uv
		check_venv
		say "No release wheel for $tag. Installing the SDK from the source archive at $ref."
		uv pip install --python "$python" --no-deps --reinstall-package borril "$source_spec"
		"$python" -I -c 'from borril import Agent'
		say "  installed Python SDK $tag for $python"
		return
	fi
	download_asset "$wheel" "$tmp/$wheel"
	verify_asset "$wheel"
	check_venv
	need_uv
	uv pip install --python "$python" --no-index --no-deps "$tmp/$wheel"
	"$python" -I -c 'import sys, importlib.metadata, borril; sys.exit(importlib.metadata.version("borril") != sys.argv[1])' "${tag#v}" ||
		die "could not verify the SDK in $python"
	say "  installed Python SDK $tag for $python"
}

need_uv() {
	command -v uv >/dev/null 2>&1 ||
		die "uv is required to install the Python SDK; get it from https://docs.astral.sh/uv/"
}

check_venv() {
	"$python" -I -c 'import sys; sys.exit(sys.prefix == sys.base_prefix)' ||
		die "choose a virtual environment with --python /path/to/venv/bin/python"
}

verify_asset() {
	expected=$(awk -v f="$1" '{ n = $2; sub(/^[*.]\//, "", n); sub(/^\*/, "", n) } n == f { print $1; exit }' "$tmp/SHA256SUMS")
	[ -n "$expected" ] || die "SHA256SUMS has no entry for $1"
	actual=$(sha256_of "$tmp/$1")
	[ "$expected" = "$actual" ] || die "checksum mismatch for $1: expected $expected, got $actual; nothing was installed"
}

main() {
	python=
	project=
	channel=${BORRIL_CHANNEL:-stable}
	release=${BORRIL_RELEASE:-}
	repo=${BORRIL_REPO:-$DEFAULT_REPO}
	prefix=${BORRIL_PREFIX:-}
	api=${BORRIL_GITHUB_API:-https://api.github.com}
	while [ $# -gt 0 ]; do
		case $1 in
		--channel) [ $# -ge 2 ] || die "--channel needs a value"; channel=$2; shift 2 ;;
		--channel=*) channel=${1#*=}; shift ;;
		--release) [ $# -ge 2 ] || die "--release needs a value"; release=$2; shift 2 ;;
		--release=*) release=${1#*=}; shift ;;
		--repo) [ $# -ge 2 ] || die "--repo needs a value"; repo=$2; shift 2 ;;
		--repo=*) repo=${1#*=}; shift ;;
		--prefix) [ $# -ge 2 ] || die "--prefix needs a value"; prefix=$2; shift 2 ;;
		--prefix=*) prefix=${1#*=}; shift ;;
		--python) [ $# -ge 2 ] && [ -n "$2" ] || die "--python needs a path"; python=$2; shift 2 ;;
		--project) [ $# -ge 2 ] && [ -n "$2" ] || die "--project needs a directory"; project=$2; shift 2 ;;
		-h | --help) usage; exit 0 ;;
		*) usage >&2; die "unknown argument: $1" ;;
		esac
	done

	[ -z "$python" ] || [ -z "$project" ] || die "choose either --python or --project"
	case $channel in
	stable | nightly) ;;
	*) die "--channel must be stable or nightly, not '$channel'" ;;
	esac
	if [ -n "$release" ]; then
		case $release in v*) ;; *) release=v$release ;; esac
		printf '%s\n' "$release" | grep -Eq "$TAG_PATTERN" ||
			die "--release must look like v0.3.0 or v0.3.1-nightly.85f1279, got '$release'"
	fi
	printf '%s\n' "$repo" | grep -Eq '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$' ||
		die "--repo must be OWNER/NAME, not '$repo'"
	[ -n "${HOME:-}" ] || die "HOME is not set"
	[ -n "$prefix" ] || prefix=$HOME/.local/bin
	api=${api%/}

	case $(uname -s) in
	Linux) os=linux ;;
	Darwin) os=darwin ;;
	*) die "Borril publishes Linux and macOS builds only; build from source on $(uname -s)" ;;
	esac
	case $(uname -m) in
	x86_64 | amd64) arch=amd64 ;;
	aarch64 | arm64) arch=arm64 ;;
	*) die "no Borril build for $(uname -m); builds exist for amd64 and arm64" ;;
	esac
	if [ "$os" = darwin ] && [ "$arch" = amd64 ] &&
		[ "$(sysctl -n sysctl.proc_translated 2>/dev/null || :)" = 1 ]; then
		arch=arm64
	fi

	need curl
	need tar
	need awk
	need mktemp

	tmp=$(mktemp -d "${TMPDIR:-/tmp}/borril-install.XXXXXX")
	trap 'rm -rf "$tmp"' EXIT
	trap 'exit 1' INT TERM

	resolve_release
	printf '%s\n' "$tag" | grep -Eq "$TAG_PATTERN" || die "invalid release tag"
	archive=borril-$tag-$os-$arch.tar.gz
	say "Installing Borril $tag for $os-$arch from $repo"
	download_asset SHA256SUMS "$tmp/SHA256SUMS"
	[ -n "$(asset_id "$tmp/release.tsv" "$archive")" ] || [ "$os" = linux ] ||
		die "release $tag has no macOS build; macOS builds start with a later release"
	download_asset "$archive" "$tmp/$archive"

	verify_asset "$archive"

	mkdir "$tmp/x"
	tar -xzf "$tmp/$archive" -C "$tmp/x"
	bindir=$tmp/x/borril-$tag-$os-$arch/bin
	[ -d "$bindir" ] || die "$archive has no bin directory"

	mkdir -p "$prefix"
	prefix=$(cd "$prefix" && pwd -P)
	[ -x "$bindir/borril" ] && [ -x "$bindir/borrild" ] || die "archive is missing borril or borrild"
	[ -w "$prefix" ] || die "cannot write to $prefix"
	install_sdk
	datadir=${XDG_DATA_HOME:-$HOME/.local/share}/borril
	record=$datadir/install-manifest
	mkdir -p "$datadir"

	: >"$tmp/files"
	for src in "$bindir"/*; do
		[ -f "$src" ] || continue
		name=${src##*/}
		dest=$prefix/$name
		part=$prefix/.$name.borril-install.$$
		cp "$src" "$part"
		chmod 755 "$part"
		mv -f "$part" "$dest"
		printf '%s\n' "$dest" >>"$tmp/files"
		say "  installed $dest"
	done
	[ -s "$tmp/files" ] || die "$archive contains no commands"
	install_completions

	updated=
	if [ -f "$record" ]; then
		updated=1
		sed -n 's/^file //p' "$record" | while IFS= read -r old; do
			if [ -e "$old" ]; then printf '%s\n' "$old"; fi
		done >>"$tmp/files"
	fi
	{
		printf 'repo %s\n' "$repo"
		printf 'tag %s\n' "$tag"
		awk '!seen[$0]++ { print "file " $0 }' "$tmp/files"
	} >"$tmp/record"
	cp "$tmp/record" "$record.tmp.$$"
	mv -f "$record.tmp.$$" "$record"

	if [ -t 2 ]; then
		wordmark >&2
	fi
	if [ -x "$prefix/borril" ]; then
		say "$("$prefix/borril" --version 2>/dev/null || printf 'borril (could not run --version)')"
	fi
	case :${PATH:-}: in
	*:"$prefix":*) ;;
	*)
		case ${SHELL:-} in
		*/zsh) add="echo 'export PATH=\"$prefix:\$PATH\"' >> ~/.zshrc && exec zsh" ;;
		*/bash) add="echo 'export PATH=\"$prefix:\$PATH\"' >> ~/.bashrc && exec bash" ;;
		*/fish) add="fish_add_path $prefix" ;;
		*) add="export PATH=\"$prefix:\$PATH\"" ;;
		esac
		say "warning: $prefix is not on PATH; to add it, run: $add"
		;;
	esac
	say ""
	if [ -n "$updated" ]; then
		say "Congrats! borril and borrild are now on $tag."
		say "What's new: https://github.com/$repo/releases/tag/$tag"
		return 0
	fi
	say "Congrats! borril and borrild are now installed."
	say "Next steps you could take:"
	say "  borril connect    add a model provider's key"
	say "  borril agent      start the coding agent in a project"
	say "  uv add borril     add the Python SDK to a uv project"
	say "  https://borril.com/docs/quickstart    build your own agent"
}

main "$@"

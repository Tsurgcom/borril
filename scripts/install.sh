#!/bin/sh
# Install the borril and borrild binaries from a GitHub release.
#
#   curl -fsSL https://github.com/Tsurgcom/borril/releases/latest/download/install.sh | sh
#   sh install.sh --channel main
#   sh install.sh --help
#
# BORRIL_GITHUB_API overrides the GitHub API base URL, for testing against a fake server.

set -eu

DEFAULT_REPO=Tsurgcom/borril

usage() {
	cat <<'EOF'
Usage: install.sh [--channel stable|main] [--version TAG] [--repo OWNER/NAME] [--prefix DIR]
                  [--python PATH | --project DIR]

Installs borril and borrild for Linux on amd64 or arm64.

  --channel stable|main  stable is the newest release; main is the newest build of master
                         (env BORRIL_CHANNEL, default stable)
  --version TAG          install exactly this release, such as v1.2.0, v1.1.1 or v1.1.85f1279
                         (env BORRIL_VERSION; overrides --channel)
  --repo OWNER/NAME      the GitHub repository (env BORRIL_REPO, default Tsurgcom/borril)
  --prefix DIR           where the binaries go (env BORRIL_PREFIX, default ~/.local/bin)
  --python PATH          install the matching SDK into this virtual environment's Python
  --project DIR          pin the SDK to this release in a uv project and sync it
  -h, --help             show this help

Public releases download anonymously. For a private repository the token comes from
GITHUB_TOKEN, GH_TOKEN, `gh auth token`, or git's credential helper for github.com.
The installed files are recorded in ${XDG_DATA_HOME:-~/.local/share}/borril/install-manifest
for uninstall.sh.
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

http_get() {
	url=$1
	out=$2
	accept=$3
	if [ -n "$token" ]; then
		code=$(printf 'header = "Authorization: Bearer %s"\n' "$token" |
			curl -sSL --config - -H "Accept: $accept" -H "X-GitHub-Api-Version: 2022-11-28" \
				-o "$out" -w '%{http_code}' "$url") || code=000
	else
		code=$(curl -sSL -H "Accept: $accept" -H "X-GitHub-Api-Version: 2022-11-28" \
			-o "$out" -w '%{http_code}' "$url") || code=000
	fi
}

find_token() {
	if [ -n "${GITHUB_TOKEN:-}" ]; then
		token=$GITHUB_TOKEN
		token_source=GITHUB_TOKEN
	elif [ -n "${GH_TOKEN:-}" ]; then
		token=$GH_TOKEN
		token_source=GH_TOKEN
	fi
	if [ -z "$token" ] && command -v gh >/dev/null 2>&1; then
		token=$(gh auth token 2>/dev/null </dev/null) || token=
		[ -n "$token" ] && token_source="gh auth token"
	fi
	if [ -z "$token" ] && command -v git >/dev/null 2>&1; then
		token=$(printf 'protocol=https\nhost=github.com\n\n' |
			GIT_TERMINAL_PROMPT=0 git -C / credential fill 2>/dev/null |
			sed -n 's/^password=//p' | head -n 1) || token=
		[ -n "$token" ] && token_source="git credential helper"
	fi
	tried_token=1
	[ -n "$token" ]
}

fetch() {
	http_get "$1" "$2" "$3"
	case $code in
	2??) return 0 ;;
	401 | 403 | 404)
		if [ -z "$token" ] && [ "$tried_token" = 0 ]; then
			if find_token; then
				say "Anonymous access got HTTP $code; retrying with a token from $token_source."
				http_get "$1" "$2" "$3"
				case $code in 2??) return 0 ;; esac
			fi
		fi
		;;
	esac
	return 1
}

fetch_or_die() {
	fetch "$1" "$2" "$3" && return 0
	case $code in
	401 | 403 | 404)
		if [ -n "$token" ]; then
			die "$4: HTTP $code with a token from $token_source; check it can read $repo"
		fi
		die "$4: HTTP $code. For a private repository, log in with 'gh auth login', set GITHUB_TOKEN, or store github.com credentials in git"
		;;
	000) die "$4: could not connect to $api" ;;
	*) die "$4: HTTP $code" ;;
	esac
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
	fetch_or_die "$api/repos/$repo/releases/assets/$id" "$2" application/octet-stream "downloading $1"
}

resolve_release() {
	if [ -n "$version" ]; then
		fetch_or_die "$api/repos/$repo/releases/tags/$version" "$tmp/release.json" \
			application/vnd.github+json "release $version in $repo"
	elif [ "$channel" = stable ]; then
		if ! fetch "$api/repos/$repo/releases/latest" "$tmp/release.json" application/vnd.github+json; then
			if [ "$code" = 404 ] && [ -n "$token" ]; then
				die "$repo has no stable release yet; install the newest master build with --channel main"
			fi
			if [ "$code" = 404 ]; then
				die "found no stable release of $repo. If it has none yet, use --channel main; if it is private, log in with 'gh auth login', set GITHUB_TOKEN, or store github.com credentials in git"
			fi
			fetch_or_die "$api/repos/$repo/releases/latest" "$tmp/release.json" \
				application/vnd.github+json "latest stable release of $repo"
		fi
	else
		fetch_or_die "$api/repos/$repo/releases?per_page=100" "$tmp/releases.json" \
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
					if (pre[r] == "true" && draft[r] != "true" && tagof[r] ~ /^v[0-9]+\.[0-9]+\.[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]$/) {
						if (best == "" || published[r] > published[best]) best = r
					}
				}
				if (best != "") print tagof[best]
			}' "$tmp/releases.tsv")
		[ -n "$pick" ] || die "$repo has no master pre-release"
		fetch_or_die "$api/repos/$repo/releases/tags/$pick" "$tmp/release.json" \
			application/vnd.github+json "release $pick in $repo"
	fi
	json_flatten <"$tmp/release.json" >"$tmp/release.tsv"
	tag=$(json_get "$tmp/release.tsv" .tag_name)
	[ -n "$tag" ] || die "the release response from $api has no tag_name"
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
	source_spec="borril @ git+https://github.com/$repo.git@$ref#subdirectory=sdk/python"
	if [ -n "$project" ]; then
		need uv
		[ -f "$project/pyproject.toml" ] || die "no pyproject.toml in $project"
		uv add --project "$project" "$source_spec" ||
			die "could not update the uv project. Check Git access with gh auth setup-git"
		return
	fi
	wheel="borril-${tag#v}-py3-none-any.whl"
	if [ -z "$(asset_id "$tmp/release.tsv" "$wheel")" ]; then
		check_venv
		say "No release wheel for $tag. Installing the SDK from Git at $ref."
		if command -v uv >/dev/null 2>&1; then
			uv pip install --python "$python" --no-deps --reinstall-package borril "$source_spec"
		else
			"$python" -I -m pip install --disable-pip-version-check --no-deps --force-reinstall "$source_spec"
		fi
		"$python" -I -c 'from borril import Agent'
		say "  installed Python SDK $tag for $python"
		return
	fi
	download_asset "$wheel" "$tmp/$wheel"
	verify_asset "$wheel"
	check_venv
	if command -v uv >/dev/null 2>&1; then
		uv pip install --python "$python" --no-index --no-deps "$tmp/$wheel"
	else
		"$python" -I -m pip install --disable-pip-version-check --no-index --no-deps "$tmp/$wheel"
	fi
	"$python" -I -c 'import sys, importlib.metadata, borril; sys.exit(importlib.metadata.version("borril") != sys.argv[1])' "${tag#v}" ||
		die "could not verify the SDK in $python"
	say "  installed Python SDK $tag for $python"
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
	version=${BORRIL_VERSION:-}
	repo=${BORRIL_REPO:-$DEFAULT_REPO}
	prefix=${BORRIL_PREFIX:-}
	api=${BORRIL_GITHUB_API:-https://api.github.com}
	while [ $# -gt 0 ]; do
		case $1 in
		--channel) [ $# -ge 2 ] || die "--channel needs a value"; channel=$2; shift 2 ;;
		--channel=*) channel=${1#*=}; shift ;;
		--version) [ $# -ge 2 ] || die "--version needs a value"; version=$2; shift 2 ;;
		--version=*) version=${1#*=}; shift ;;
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
	stable | main) ;;
	*) die "--channel must be stable or main, not '$channel'" ;;
	esac
	if [ -n "$version" ]; then
		case $version in v*) ;; *) version=v$version ;; esac
		printf '%s\n' "$version" | grep -Eq '^v[0-9]+\.[0-9]+(\.([0-9]+|[0-9a-f]{7}))?$' ||
			die "--version must look like v1.2.0, v1.1.1 or v1.1.85f1279, got '$version'"
	fi
	printf '%s\n' "$repo" | grep -Eq '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$' ||
		die "--repo must be OWNER/NAME, not '$repo'"
	[ -n "${HOME:-}" ] || die "HOME is not set"
	[ -n "$prefix" ] || prefix=$HOME/.local/bin
	api=${api%/}

	case $(uname -s) in
	Linux) ;;
	*) die "Borril publishes Linux builds only; build from source on $(uname -s)" ;;
	esac
	case $(uname -m) in
	x86_64 | amd64) arch=amd64 ;;
	aarch64 | arm64) arch=arm64 ;;
	*) die "no Borril build for $(uname -m); Linux builds exist for amd64 and arm64" ;;
	esac

	need curl
	need tar
	need awk
	need mktemp

	token=
	token_source=
	tried_token=0
	tmp=$(mktemp -d "${TMPDIR:-/tmp}/borril-install.XXXXXX")
	trap 'rm -rf "$tmp"' EXIT
	trap 'exit 1' INT TERM

	resolve_release
	printf '%s\n' "$tag" | grep -Eq '^v[0-9]+\.[0-9]+(\.([0-9]+|[0-9a-f]{7}))?$' || die "invalid release tag"
	archive=borril-$tag-linux-$arch.tar.gz
	say "Installing Borril $tag for linux-$arch from $repo"
	download_asset SHA256SUMS "$tmp/SHA256SUMS"
	download_asset "$archive" "$tmp/$archive"

	verify_asset "$archive"

	mkdir "$tmp/x"
	tar -xzf "$tmp/$archive" -C "$tmp/x"
	bindir=$tmp/x/borril-$tag-linux-$arch/bin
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
	[ -s "$tmp/files" ] || die "$archive contains no binaries"

	if [ -f "$record" ]; then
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

	if [ -x "$prefix/borril" ]; then
		say "$("$prefix/borril" --version 2>/dev/null || printf 'borril (could not run --version)')"
	fi
	case :${PATH:-}: in
	*:"$prefix":*) ;;
	*) say "warning: $prefix is not on PATH; add it, for example: export PATH=\"$prefix:\$PATH\"" ;;
	esac
}

main "$@"

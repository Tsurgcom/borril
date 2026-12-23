#!/usr/bin/env bash
# Create, check and prune Borril's GitHub releases through the REST API.
#
#   github-release.sh absent TAG
#   github-release.sh publish TAG SHA TITLE release|prerelease DIR
#   github-release.sh prune
#   github-release.sh prerelease-tag VERSION SHA
#   github-release.sh passed
#   github-release.sh published TAG
#   github-release.sh visibility
#
# All but prerelease-tag need GH_TOKEN and GITHUB_REPOSITORY; GITHUB_API_URL defaults to https://api.github.com.

set -euo pipefail

api="${GITHUB_API_URL:-https://api.github.com}"
uploads="${GITHUB_UPLOADS_URL:-https://uploads.github.com}"
prerelease_tag='^v[0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9a-f]{7}$'
legacy_prerelease_tag='^v[0-9]+\.[0-9]+\.[0-9a-f]{7}$'
prerelease_keep=10

need_api() {
	repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}"
	: "${GH_TOKEN:?GH_TOKEN is not set}"
}

prerelease_tag_for() {
	local version="$1" sha="$2" major minor patch tag
	if ! [[ "$version" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
		echo "::error::$version is not a MAJOR.MINOR.PATCH version" >&2
		return 1
	fi
	major="${BASH_REMATCH[1]}" minor="${BASH_REMATCH[2]}" patch="${BASH_REMATCH[3]}"
	tag="v$major.$minor.$((10#$patch + 1))-nightly.${sha:0:7}"
	if ! [[ "$tag" =~ $prerelease_tag ]]; then
		echo "::error::$tag is not a pre-release tag" >&2
		return 1
	fi
	echo "$tag"
}

request() {
	local method="$1" url="$2"
	shift 2
	printf 'header = "Authorization: Bearer %s"\n' "$GH_TOKEN" |
		curl -sS --config - -X "$method" \
			-H "Accept: application/vnd.github+json" \
			-H "X-GitHub-Api-Version: 2022-11-28" \
			-w '\n%{http_code}' "$@" "$url"
}

status_of() {
	request GET "$1" -o /dev/null | tail -n 1
}

tag_exists() {
	[ "$(status_of "$api/repos/$repo/git/ref/tags/$1")" = 200 ]
}

release_exists() {
	[ "$(status_of "$api/repos/$repo/releases/tags/$1")" = 200 ]
}

call() {
	local out code
	out="$(request "$@")"
	code="$(tail -n 1 <<<"$out")"
	if [[ "$code" != 2?? ]]; then
		echo "::error::$1 $2 returned HTTP $code: $(sed '$d' <<<"$out")" >&2
		return 1
	fi
	sed '$d' <<<"$out"
}

absent() {
	local tag="$1" found=()
	tag_exists "$tag" && found+=("tag")
	release_exists "$tag" && found+=("release")
	if [ "${#found[@]}" -gt 0 ]; then
		echo "::error::$tag already exists (${found[*]}). Releases are immutable: bump the version in Cargo.toml and the files .github/scripts/check-versions.sh compares with it, and push again."
		return 1
	fi
	echo "$tag is free"
}

passed() {
	local sha
	sha="$(call GET "$api/repos/$repo/actions/workflows/ci.yml/runs?branch=master&event=push&status=success&per_page=1" |
		jq -r '.workflow_runs[0].head_sha // empty')"
	if [ -z "$sha" ]; then
		echo "::error::no commit on master has passed CI" >&2
		return 1
	fi
	echo "$sha"
}

published() {
	local code
	code="$(status_of "$api/repos/$repo/releases/tags/$1")"
	case "$code" in
	200) echo true ;;
	404) echo false ;;
	*) echo "::error::looking up release $1 returned HTTP $code" >&2; return 1 ;;
	esac
}

visibility() {
	call GET "$api/repos/$repo" | jq -r 'if .private == false then "public" else "private" end'
}

publish() {
	local tag="$1" sha="$2" title="$3" kind="$4" dir="$5" pre latest body id file
	case "$kind" in
	release) pre=false latest=true ;;
	prerelease) pre=true latest=false ;;
	*) echo "::error::kind must be release or prerelease, not $kind" >&2; return 2 ;;
	esac
	if tag_exists "$tag" || release_exists "$tag"; then
		if [ "$kind" = prerelease ]; then
			echo "$tag is already published; nothing to do"
			return 0
		fi
		absent "$tag"
	fi
	body="$(jq -n --arg tag "$tag" --arg sha "$sha" --arg title "$title" --argjson pre "$pre" \
		'{tag_name: $tag, target_commitish: $sha, name: $title, draft: true, prerelease: $pre,
		  generate_release_notes: true}')"
	id="$(call POST "$api/repos/$repo/releases" --data "$body" | jq -r .id)"
	echo "created draft release $id for $tag"
	for file in "$dir"/*; do
		call POST "$uploads/repos/$repo/releases/$id/assets?name=$(basename "$file")" \
			-H "Content-Type: application/octet-stream" --data-binary "@$file" >/dev/null
		echo "uploaded $(basename "$file")"
	done
	if tag_exists "$tag"; then
		call DELETE "$api/repos/$repo/releases/$id" >/dev/null
		echo "::error::$tag appeared while the release was being prepared; the draft was deleted"
		return 1
	fi
	call PATCH "$api/repos/$repo/releases/$id" \
		--data "$(jq -n --arg latest "$latest" '{draft: false, make_latest: $latest}')" >/dev/null
	echo "published $tag at $sha"
}

prune() {
	local keep="$1" page=1 batch all='[]' tag id
	while :; do
		batch="$(call GET "$api/repos/$repo/releases?per_page=100&page=$page")"
		[ "$(jq length <<<"$batch")" -gt 0 ] || break
		all="$(jq -s 'add' <(echo "$all") <(echo "$batch"))"
		page=$((page + 1))
	done
	jq -r --arg re "$prerelease_tag" --arg legacy "$legacy_prerelease_tag" --argjson keep "$keep" '
		[.[] | select(.prerelease == true and .draft == false
			and (.tag_name | test($re) or test($legacy)))]
		| sort_by(.published_at) | reverse | .[$keep:][] | "\(.id) \(.tag_name)"' <<<"$all" |
		while read -r id tag; do
			call DELETE "$api/repos/$repo/releases/$id" >/dev/null
			call DELETE "$api/repos/$repo/git/refs/tags/$tag" >/dev/null || true
			echo "pruned $tag"
		done
}

command="${1:-}"
shift || true
case "$command" in
absent) [ $# -eq 1 ] && need_api && absent "$@" ;;
publish) [ $# -eq 5 ] && need_api && publish "$@" ;;
prune) [ $# -eq 0 ] && need_api && prune "$prerelease_keep" ;;
prerelease-tag) [ $# -eq 2 ] && prerelease_tag_for "$@" ;;
passed) [ $# -eq 0 ] && need_api && passed ;;
published) [ $# -eq 1 ] && need_api && published "$@" ;;
visibility) [ $# -eq 0 ] && need_api && visibility ;;
*)
	sed -n '2,12p' "$0" >&2
	exit 2
	;;
esac

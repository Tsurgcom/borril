#!/bin/sh
# Remove the Borril commands that install.sh installed.
#
#   sh uninstall.sh
#   sh uninstall.sh --purge
#   sh uninstall.sh --help

set -eu

usage() {
	cat <<'EOF'
Usage: uninstall.sh [--prefix DIR] [--purge [--yes]]

Removes the files listed in ${XDG_DATA_HOME:-~/.local/share}/borril/install-manifest.
Without that record it removes borril and borrild from the prefix, only when their
--version output shows they are Borril's.

  --prefix DIR  where to look when there is no install record
                (env BORRIL_PREFIX, default ~/.local/bin)
  --purge       also delete Borril's data: $BORRIL_HOME, ${XDG_DATA_HOME:-~/.local/share}/borril
                and ${XDG_CONFIG_HOME:-~/.config}/borril, after asking
  --yes         with --purge, delete without asking
  -h, --help    show this help

User data is kept unless --purge is given. Databases given with --db, and databases
beside agent files (NAME.borril.db) outside the directories above, are never touched.
When BORRIL_HOME is set, agent files keep their databases in it, so --purge deletes
them; it lists each one before asking.
EOF
}

say() {
	printf '%s\n' "$*" >&2
}

die() {
	printf 'uninstall.sh: %s\n' "$*" >&2
	exit 1
}

is_borril() {
	[ -f "$1" ] && [ -x "$1" ] || return 1
	out=$("$1" --version 2>/dev/null </dev/null | head -n 1) || return 1
	case $out in
	"$2 "[0-9]*) return 0 ;;
	esac
	return 1
}

confirm() {
	if ! (: </dev/tty) 2>/dev/null; then
		die "no terminal to confirm on; pass --yes to delete without asking. Nothing was deleted"
	fi
	printf 'Delete these? [y/N] ' >/dev/tty
	read -r answer </dev/tty || answer=
	case $answer in
	y | Y | yes | YES | Yes) return 0 ;;
	esac
	return 1
}

main() {
	prefix=${BORRIL_PREFIX:-}
	purge=0
	yes=0
	while [ $# -gt 0 ]; do
		case $1 in
		--prefix) [ $# -ge 2 ] || die "--prefix needs a value"; prefix=$2; shift 2 ;;
		--prefix=*) prefix=${1#*=}; shift ;;
		--purge) purge=1; shift ;;
		--yes | -y) yes=1; shift ;;
		-h | --help) usage; exit 0 ;;
		*) usage >&2; die "unknown argument: $1" ;;
		esac
	done
	[ -n "${HOME:-}" ] || die "HOME is not set"
	[ -n "$prefix" ] || prefix=$HOME/.local/bin

	datadir=${XDG_DATA_HOME:-$HOME/.local/share}/borril
	configdir=${XDG_CONFIG_HOME:-$HOME/.config}/borril
	record=$datadir/install-manifest

	if [ -f "$record" ]; then
		sed -n 's/^file //p' "$record" | while IFS= read -r file; do
			if [ -e "$file" ] || [ -L "$file" ]; then
				rm -f "$file"
				say "removed $file"
			else
				say "already gone: $file"
			fi
		done
		rm -f "$record"
	else
		say "No install record at $record; looking for Borril commands in $prefix."
		for name in borril borrild; do
			file=$prefix/$name
			if is_borril "$file" "$name"; then
				rm -f "$file"
				say "removed $file"
			elif [ -e "$file" ]; then
				say "left $file in place: its --version output is not Borril's"
			fi
		done
	fi

	data_dirs=
	if [ -n "${BORRIL_HOME:-}" ] && [ -n "$(printf '%s' "$BORRIL_HOME" | tr -d ' ')" ]; then
		data_dirs=$BORRIL_HOME
	fi
	data_dirs="$data_dirs
$datadir
$configdir"

	if [ "$purge" = 0 ]; then
		printf '%s\n' "$data_dirs" | while IFS= read -r dir; do
			if [ -n "$dir" ] && [ -d "$dir" ]; then
				say "kept data in $dir (run with --purge to delete it)"
			fi
		done
		say "Databases beside agent files (NAME.borril.db) and --db paths are left in place."
		return 0
	fi

	list=$(mktemp "${TMPDIR:-/tmp}/borril-purge.XXXXXX")
	trap 'rm -f "$list"' EXIT
	printf '%s\n' "$data_dirs" | while IFS= read -r dir; do
		[ -n "$dir" ] || continue
		[ -d "$dir" ] || continue
		real=$(cd "$dir" && pwd -P)
		home=$(cd "$HOME" && pwd -P)
		case $real in
		/ | "$home") say "refusing to delete $dir: it is / or your home directory" ;;
		*) grep -Fxq "$real" "$list" || printf '%s\n' "$real" >>"$list" ;;
		esac
	done

	if [ ! -s "$list" ]; then
		say "No Borril data directories found."
		return 0
	fi
	say "--purge will delete:"
	while IFS= read -r dir; do
		say "  $dir"
		for db in "$dir"/*.borril.db; do
			if [ -f "$db" ]; then
				say "    with the agent database $db"
			fi
		done
	done <"$list"
	say "Left in place: databases beside agent files (NAME.borril.db) outside these directories, and --db paths."
	if [ "$yes" = 0 ] && ! confirm; then
		say "Nothing was deleted."
		return 0
	fi
	while IFS= read -r dir; do
		rm -rf "$dir"
		say "deleted $dir"
	done <"$list"
}

main "$@"

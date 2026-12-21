#!/usr/bin/env bash
# Check that the Cargo workspace, its internal dependencies and the Python SDK share one
# version, and that the shared wire, handshake, hook, dialog, skill, builtin-tool and notification
# constants duplicated in Rust and Python agree, and that scripts/install.sh uses the pre-release
# tag pattern of .github/scripts/github-release.sh; print the version.
#
#   .github/scripts/check-versions.sh

set -euo pipefail

cd "$(dirname "$0")/../.."

cargo_version="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)"
python_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' sdk/python/pyproject.toml | head -n 1)"
lock_version="$(sed -n '/^name = "borril"$/{n;s/^version = "\(.*\)"$/\1/p;}' sdk/python/uv.lock)"

website_version="$(sed -n 's/^  "version": "\([^"]*\)",$/\1/p' website/package.json)"

failed=0
fail() {
	echo "::error::$1" >&2
	failed=1
}

[[ "$cargo_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "the workspace version in Cargo.toml is '$cargo_version', not X.Y.Z"
[ "$website_version" = "$cargo_version" ] || fail "website/package.json is $website_version but Cargo.toml is $cargo_version"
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

wire_rust="crates/borrild/src/wire.rs"
wire_py="sdk/python/borril/wire.py"

rust_wire_string() {
	sed -n "s/^pub const $2: &str = \"\(.*\)\";$/\1/p" "$1" | head -n 1
}

python_string() {
	sed -n "s/^$2 = \"\(.*\)\"$/\1/p" "$1" | head -n 1
}

rust_wire_expr() {
	sed -n "s/^pub const $2: [^=]*= \(.*\);$/\1/p" "$1" | head -n 1
}

python_expr() {
	sed -n "s/^$2 = \(.*\)$/\1/p" "$1" | head -n 1
}

arithmetic_value() {
	local expr=${1//[[:space:]]/}
	expr=${expr//_/}
	[[ "$expr" =~ ^[0-9+*()-]+$ ]] || return 1
	printf '%s\n' "$(( expr ))"
}

check_wire_string() {
	local name="$1" rust_value python_value
	rust_value="$(rust_wire_string "$wire_rust" "$name")"
	python_value="$(python_string "$wire_py" "$name")"
	if [ -z "$rust_value" ]; then
		fail "$wire_rust has no $name"
	elif [ -z "$python_value" ]; then
		fail "$wire_py has no $name"
	elif [ "$rust_value" != "$python_value" ]; then
		fail "$name is '$rust_value' in $wire_rust but '$python_value' in $wire_py"
	fi
}

check_wire_number() {
	local name="$1" rust_expr python_expr rust_value python_value
	rust_expr="$(rust_wire_expr "$wire_rust" "$name")"
	python_expr="$(python_expr "$wire_py" "$name")"
	if [ -z "$rust_expr" ]; then
		fail "$wire_rust has no $name"
	elif [ -z "$python_expr" ]; then
		fail "$wire_py has no $name"
	elif ! rust_value="$(arithmetic_value "$rust_expr")"; then
		fail "$name in $wire_rust is not a plain number: $rust_expr"
	elif ! python_value="$(arithmetic_value "$python_expr")"; then
		fail "$name in $wire_py is not a plain number: $python_expr"
	elif [ "$rust_value" != "$python_value" ]; then
		fail "$name is $rust_value in $wire_rust but $python_value in $wire_py"
	fi
}

check_min_protocol_version() {
	local rust_value python_value
	rust_value="$(rust_wire_string "$wire_rust" MIN_PROTOCOL_VERSION)"
	python_value="$(python_string "$wire_py" MIN_PROTOCOL_VERSION)"
	if [ -z "$rust_value" ]; then
		fail "$wire_rust has no MIN_PROTOCOL_VERSION"
	elif [ -z "$python_value" ]; then
		fail "$wire_py has no MIN_PROTOCOL_VERSION"
	elif [ "$(printf '%s\n%s\n' "$rust_value" "$python_value" | sort -V | head -n 1)" != "$rust_value" ]; then
		fail "MIN_PROTOCOL_VERSION is '$python_value' in $wire_py, below the daemon's '$rust_value' in $wire_rust; the SDK may require a newer protocol than the daemon accepts, never an older one"
	fi
	local current
	current="$(python_string "$wire_py" PROTOCOL_VERSION)"
	if [ -n "$python_value" ] && [ -n "$current" ] &&
		[ "$(printf '%s\n%s\n' "$python_value" "$current" | sort -V | tail -n 1)" != "$current" ]; then
		fail "MIN_PROTOCOL_VERSION is '$python_value' in $wire_py, above its PROTOCOL_VERSION '$current'; the SDK would refuse every version it speaks"
	fi
}

check_wire_string PROTOCOL_VERSION
check_min_protocol_version
check_wire_number MAX_FRAME_BYTES
check_wire_number MAX_PRINCIPAL_CHARS

duration_seconds() {
	local expr=${1//[[:space:]]/}
	if [[ "$expr" =~ ^Duration::from_secs\(([0-9]+)\)$ ]]; then
		printf '%s\n' "${BASH_REMATCH[1]}"
	elif [[ "$expr" =~ ^([0-9]+)(\.0+)?$ ]]; then
		printf '%s\n' "${BASH_REMATCH[1]}"
	else
		return 1
	fi
}

check_timeout() {
	local name="$1" rust_expr python_expr rust_value python_value
	rust_expr="$(rust_wire_expr "$wire_rust" "$name")"
	python_expr="$(python_expr "$wire_py" "$name")"
	if [ -z "$rust_expr" ]; then
		fail "$wire_rust has no $name"
	elif [ -z "$python_expr" ]; then
		fail "$wire_py has no $name"
	elif ! rust_value="$(duration_seconds "$rust_expr")"; then
		fail "$name in $wire_rust is not a Duration::from_secs value: $rust_expr"
	elif ! python_value="$(duration_seconds "$python_expr")"; then
		fail "$name in $wire_py is not a number of seconds: $python_expr"
	elif [ "$rust_value" != "$python_value" ]; then
		fail "$name is $rust_value seconds in $wire_rust but $python_value in $wire_py"
	fi
}

check_timeout DEFAULT_FRAME_BODY_TIMEOUT

check_constant_number() {
	local rust_file="$1" rust_name="$2" python_file="$3" python_name="$4"
	local rust_expr python_expr rust_value python_value
	rust_expr="$(rust_wire_expr "$rust_file" "$rust_name")"
	python_expr="$(python_expr "$python_file" "$python_name")"
	if [ -z "$rust_expr" ]; then
		fail "$rust_file has no $rust_name"
	elif [ -z "$python_expr" ]; then
		fail "$python_file has no $python_name"
	elif ! rust_value="$(arithmetic_value "$rust_expr")"; then
		fail "$rust_name in $rust_file is not a plain number: $rust_expr"
	elif ! python_value="$(arithmetic_value "$python_expr")"; then
		fail "$python_name in $python_file is not a plain number: $python_expr"
	elif [ "$rust_value" != "$python_value" ]; then
		fail "$rust_name is $rust_value in $rust_file but $python_name is $python_value in $python_file"
	fi
}

check_constant_string() {
	local rust_file="$1" rust_name="$2" python_file="$3" python_name="$4"
	local rust_value python_value
	rust_value="$(rust_wire_string "$rust_file" "$rust_name")"
	python_value="$(python_string "$python_file" "$python_name")"
	if [ -z "$rust_value" ]; then
		fail "$rust_file has no $rust_name"
	elif [ -z "$python_value" ]; then
		fail "$python_file has no $python_name"
	elif [ "$rust_value" != "$python_value" ]; then
		fail "$rust_name is '$rust_value' in $rust_file but $python_name is '$python_value' in $python_file"
	fi
}

rust_string_list() {
	awk -v name="$2" '
		$0 ~ "^pub const " name ": &\\[&str\\] = &\\[" { inside = 1 }
		inside { print }
		inside && /];$/ { exit }
	' "$1" | grep -o '"[^"]*"' | tr -d '"' | sort || true
}

python_string_list() {
	awk -v name="$2" '
		$0 ~ "^" name "(: [^=]+)? = (frozenset\\(|\\(|\\[|\\{)" {
			inside = 1
			depth = 0
		}
		inside {
			print
			for (i = 1; i <= length($0); i++) {
				c = substr($0, i, 1)
				if (c == "(" || c == "[" || c == "{") depth++
				else if (c == ")" || c == "]" || c == "}") depth--
			}
			if (depth <= 0) exit
		}
	' "$1" | grep -o '"[^"]*"' | tr -d '"' | sort || true
}

check_string_list() {
	local rust_file="$1" rust_name="$2" python_file="$3" python_name="$4"
	local rust_list python_list
	rust_list="$(rust_string_list "$rust_file" "$rust_name")"
	python_list="$(python_string_list "$python_file" "$python_name")"
	if [ -z "$rust_list" ]; then
		fail "$rust_file has no $rust_name list"
	elif [ -z "$python_list" ]; then
		fail "$python_file has no $python_name list"
	elif [ "$rust_list" != "$python_list" ]; then
		fail "$rust_name in $rust_file and $python_name in $python_file differ"
	fi
}

check_constant_number \
	crates/borril-cli/src/host.rs HANDSHAKE_VERSION \
	sdk/python/borril/_clihost.py HANDSHAKE_VERSION
python_set_values() {
	local python_file="$1" python_name="$2"
	sed -n "/^$python_name\(: .*\)\? = frozenset(/,/^)/p" "$python_file" |
		grep -o '"[^"]*"' | tr -d '"' | sort || true
}

check_notification_set() {
	local rust_file="$1" pattern="$2" python_file="$3" python_name="$4"
	local rust_list python_list
	rust_list="$(sed -n '/^pub const NOTIFICATIONS: &\[NotificationSpec\] = &\[/,/^\];/p' "$rust_file" |
		sed -n 's/.*"\([^"]*\)".*/\1/p' | grep -E "$pattern" | sort || true)"
	python_list="$(python_set_values "$python_file" "$python_name")"
	if [ -z "$rust_list" ]; then
		fail "$rust_file NOTIFICATIONS has no entries matching '$pattern'"
	elif [ -z "$python_list" ]; then
		fail "$python_file has no $python_name list"
	elif [ "$rust_list" != "$python_list" ]; then
		fail "$python_name in $python_file does not match the notifications matching '$pattern' in $rust_file"
	fi
}

check_string_list \
	crates/borrild/src/bridge.rs VALID_HOOK_NAMES \
	sdk/python/borril/client.py VALID_HOOK_NAMES
check_notification_set \
	crates/borrild/src/methods.rs '^(proactive|schedule)\.turn_(suspended|finished)$' \
	sdk/python/borril/client.py _REPLY_METHODS
check_notification_set \
	crates/borrild/src/methods.rs '^(stream\.(delta|reasoning_delta)|tool\.(args_delta|progress))$' \
	sdk/python/borril/client.py _EPHEMERAL_EVENT_TYPES
check_constant_string \
	crates/borril-runtime/src/builtins.rs ASK_USER_TOOL \
	sdk/python/borril/dialogs.py ASK_USER_TOOL
check_constant_string \
	crates/borril-runtime/src/builtins.rs PROPOSE_PLAN_TOOL \
	sdk/python/borril/types.py PROPOSE_PLAN_TOOL
check_constant_string \
	crates/borril-kernel/src/dialog.rs ASK_USER_KIND \
	sdk/python/borril/dialogs.py ASK_USER_KIND
check_constant_string \
	crates/borril-kernel/src/dialog.rs TOOL_APPROVAL_KIND \
	sdk/python/borril/dialogs.py TOOL_APPROVAL_KIND
check_constant_string \
	crates/borril-kernel/src/dialog.rs PLAN_APPROVAL_KIND \
	sdk/python/borril/dialogs.py PLAN_APPROVAL_KIND
check_constant_string \
	crates/borril-kernel/src/dialog.rs APPROVAL_QUESTION \
	sdk/python/borril/dialogs.py APPROVAL_QUESTION
check_constant_string \
	crates/borril-kernel/src/dialog.rs APPROVE_OPTION \
	sdk/python/borril/dialogs.py APPROVE_OPTION
check_constant_string \
	crates/borril-kernel/src/dialog.rs ALWAYS_OPTION \
	sdk/python/borril/dialogs.py ALWAYS_OPTION
check_constant_string \
	crates/borril-kernel/src/dialog.rs REJECT_OPTION \
	sdk/python/borril/dialogs.py REJECT_OPTION
check_constant_number \
	crates/borril-kernel/src/dialog.rs MAX_DIALOG_TITLE_CHARS \
	sdk/python/borril/dialogs.py _MAX_TITLE_CHARS
check_constant_number \
	crates/borril-kernel/src/dialog.rs MAX_DIALOG_BODY_CHARS \
	sdk/python/borril/dialogs.py _MAX_BODY_CHARS
check_constant_number \
	crates/borril-kernel/src/dialog.rs MAX_QUESTION_TEXT_CHARS \
	sdk/python/borril/dialogs.py _MAX_QUESTION_CHARS
check_constant_number \
	crates/borril-runtime/src/skills.rs MAX_SKILL_BYTES \
	sdk/python/borril/skills.py _MAX_SKILL_BYTES
check_constant_number \
	crates/borril-runtime/src/skills.rs MAX_RESOURCE_BYTES \
	sdk/python/borril/skills.py _MAX_RESOURCE_BYTES
check_constant_number \
	crates/borril-runtime/src/skills.rs MAX_RESOURCE_FILES \
	sdk/python/borril/skills.py _MAX_RESOURCE_FILES
check_constant_number \
	crates/borril-runtime/src/skills.rs MAX_RESOURCE_DEPTH \
	sdk/python/borril/skills.py _MAX_RESOURCE_DEPTH
check_constant_number \
	crates/borril-runtime/src/skills.rs MAX_CATALOG_BYTES \
	sdk/python/borril/skills.py _MAX_RESOURCES_TOTAL
check_string_list \
	crates/borril-runtime/src/skills.rs RESOURCE_DIRS \
	sdk/python/borril/skills.py _RESOURCE_DIRS
check_string_list \
	crates/borril-runtime/src/skills.rs RESOURCE_SUFFIXES \
	sdk/python/borril/skills.py _RESOURCE_SUFFIXES

# Rust keeps these JSON-RPC error codes in named constants or WireError
# constructors; the Python SDK duplicates them in wire.py.
rust_error_code() {
	local function="$1" name="$2" value code_field
	value="$(sed -n "s/^pub const $name: i32 = \(-*[0-9][0-9]*\);$/\1/p" "$wire_rust" | head -n 1)"
	if [ -z "$value" ]; then
		value="$(sed -n "/pub fn $function(/,/^[[:space:]]*}/p" "$wire_rust" |
			sed -n 's/^[[:space:]]*code: \(-*[0-9][0-9]*\),$/\1/p' | head -n 1)"
	fi
	if [ -z "$value" ]; then
		code_field="$(sed -n "/pub fn $function(/,/^[[:space:]]*}/p" "$wire_rust" |
			sed -n 's/^[[:space:]]*code: \([A-Za-z_][A-Za-z0-9_]*\),$/\1/p' | head -n 1)"
		if [ -n "$code_field" ]; then
			value="$(sed -n "s/^pub const $code_field: i32 = \(-*[0-9][0-9]*\);$/\1/p" "$wire_rust" | head -n 1)"
		fi
	fi
	printf '%s\n' "$value"
}

check_python_code() {
	local rust_code="$1" name="$2" python_code
	python_code="$(python_expr "$wire_py" "$name")"
	if [ -z "$rust_code" ]; then
		fail "cannot find the Rust JSON-RPC error code for $name in $wire_rust"
	elif [ -z "$python_code" ]; then
		fail "$wire_py has no $name"
	elif [ "$rust_code" != "$python_code" ]; then
		fail "$name is $rust_code in $wire_rust but $python_code in $wire_py"
	fi
}

check_error_code() {
	local function="$1" name="$2"
	check_python_code "$(rust_error_code "$function" "$name")" "$name"
}

check_error_code parse_error RPC_PARSE_ERROR
check_error_code invalid_request RPC_INVALID_REQUEST
check_error_code method_not_found RPC_METHOD_NOT_FOUND
check_error_code invalid_params RPC_INVALID_PARAMS
check_error_code internal RPC_INTERNAL_ERROR
check_error_code daily_spend_limit DAILY_SPEND_LIMIT_CODE
check_error_code confirmation_required CONFIRMATION_REQUIRED_CODE
check_error_code - OVERLOADED_CODE
check_error_code - IDEMPOTENCY_CONFLICT_CODE
check_error_code - ALREADY_ANSWERED_CODE
check_error_code - INTERACTION_NOT_PENDING_CODE
check_error_code - ROLE_FORBIDDEN_CODE
check_error_code - OUT_OF_SCOPE_CODE
check_error_code - CURSOR_INVALID_CODE
check_error_code - CURSOR_EXPIRED_CODE

docs_dirs=(website/content skills)
protocol_version="$(rust_wire_string "$wire_rust" PROTOCOL_VERSION)"
min_protocol_version="$(rust_wire_string "$wire_rust" MIN_PROTOCOL_VERSION)"

check_docs_samples() {
	local pattern="$1" expected="$2" what="$3" line
	while IFS= read -r line; do
		fail "the docs show $what other than '$expected': $line"
	done < <(grep -rnoE "$pattern" "${docs_dirs[@]}" | grep -vF "$expected" || true)
}

check_docs_samples "daemon supports '[0-9.]+'\.\.='[0-9.]+'" \
	"daemon supports '$min_protocol_version'..='$protocol_version'" "a daemon protocol range"
check_docs_samples "borril [0-9]+\.[0-9]+\.[0-9]+ \(protocol [0-9.]+\)" \
	"borril $cargo_version (protocol $protocol_version)" "a borril version line"
check_docs_samples "borrild [0-9]+\.[0-9]+\.[0-9]+" "borrild $cargo_version" "a borrild version"
check_docs_samples "ghcr\.io/tsurgcom/borrild:[0-9.]+" "ghcr.io/tsurgcom/borrild:$cargo_version" "an image tag"

check_prerelease_tag_pattern() {
	local release_script=.github/scripts/github-release.sh installer=scripts/install.sh
	local pattern head hex count awk_pattern grep_pattern
	pattern="$(sed -n "s/^prerelease_tag='\(.*\)'$/\1/p" "$release_script" | head -n 1)"
	if ! [[ "$pattern" =~ ^\^(.*)\\\.\[0-9a-f\]\{([0-9]+)\}\$$ ]]; then
		fail "$release_script has no prerelease_tag pattern ending in \\.[0-9a-f]{N}\$: '$pattern'"
		return
	fi
	head="${BASH_REMATCH[1]}"
	count="${BASH_REMATCH[2]}"
	hex="$(printf '[0-9a-f]%.0s' $(seq "$count"))"
	awk_pattern="/^$head\\.$hex\$/"
	grep_pattern="'^$head(\\.([0-9]+|[0-9a-f]{$count}))?\$'"
	grep -qF -- "$awk_pattern" "$installer" ||
		fail "$installer does not pick main pre-releases with $awk_pattern, the tag pattern in $release_script"
	grep -qF -- "$grep_pattern" "$installer" ||
		fail "$installer does not check --version with $grep_pattern, the tag pattern in $release_script"
}

check_prerelease_tag_pattern

[ "$failed" = 0 ] || exit 1
echo "$cargo_version"

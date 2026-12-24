#!/usr/bin/env bash
# Check that the Cargo workspace, its internal dependencies and the Python and TypeScript SDKs
# share one version, and that the shared wire, handshake, hook, dialog, skill, builtin-tool and
# notification constants the SDKs duplicate from Rust agree, and that scripts/install.sh uses the
# pre-release tag pattern of .github/scripts/github-release.sh; print the version.
#
#   .github/scripts/check-versions.sh

set -euo pipefail

cd "$(dirname "$0")/../.."

cargo_version="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)"
python_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' sdk/python/pyproject.toml | head -n 1)"
lock_version="$(sed -n '/^name = "borril"$/{n;s/^version = "\(.*\)"$/\1/p;}' sdk/python/uv.lock)"

website_version="$(sed -n 's/^  "version": "\([^"]*\)",$/\1/p' website/package.json)"
npm_version="$(sed -n 's/^  "version": "\([^"]*\)",$/\1/p' sdk/typescript/package.json)"
npm_lock_versions="$(sed -n -e 's/^  "version": "\([^"]*\)",$/\1/p' \
	-e '/^    "": {$/,/^    }/s/^      "version": "\([^"]*\)",$/\1/p' sdk/typescript/package-lock.json | paste -sd ' ')"

failed=0
fail() {
	echo "::error::$1" >&2
	failed=1
}

[[ "$cargo_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "the workspace version in Cargo.toml is '$cargo_version', not X.Y.Z"
[ "$website_version" = "$cargo_version" ] || fail "website/package.json is $website_version but Cargo.toml is $cargo_version"
[ "$python_version" = "$cargo_version" ] || fail "sdk/python/pyproject.toml is $python_version but Cargo.toml is $cargo_version"
[ "$lock_version" = "$cargo_version" ] || fail "sdk/python/uv.lock records borril $lock_version but Cargo.toml is $cargo_version"
[ "$npm_version" = "$cargo_version" ] || fail "sdk/typescript/package.json is $npm_version but Cargo.toml is $cargo_version"
[ "$npm_lock_versions" = "$cargo_version $cargo_version" ] || fail "sdk/typescript/package-lock.json records borril '$npm_lock_versions' but Cargo.toml is $cargo_version; run npm install in sdk/typescript"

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

rust_wire_string() {
	sed -n "s/^pub const $2: &str = \"\(.*\)\";$/\1/p" "$1" | head -n 1
}

rust_wire_expr() {
	sed -n "s/^pub const $2: [^=]*= \(.*\);$/\1/p" "$1" | head -n 1
}

# Reads `NAME = value` from Python or `export const NAME = value;` from TypeScript.
sdk_expr() {
	sed -n -E "s/^(export )?(const )?$2(: [^=]+)? = (.*[^;]);?$/\4/p" "$1" | head -n 1
}

sdk_string() {
	sdk_expr "$1" "$2" | sed -n 's/^"\(.*\)"$/\1/p'
}

arithmetic_value() {
	local expr=${1//[[:space:]]/}
	expr=${expr//_/}
	[[ "$expr" =~ ^[0-9+*()-]+$ ]] || return 1
	printf '%s\n' "$(( expr ))"
}

check_min_protocol_version() {
	local sdk_file="$1" rust_value sdk_value current
	rust_value="$(rust_wire_string "$wire_rust" MIN_PROTOCOL_VERSION)"
	sdk_value="$(sdk_string "$sdk_file" MIN_PROTOCOL_VERSION)"
	if [ -z "$rust_value" ]; then
		fail "$wire_rust has no MIN_PROTOCOL_VERSION"
	elif [ -z "$sdk_value" ]; then
		fail "$sdk_file has no MIN_PROTOCOL_VERSION"
	elif [ "$(printf '%s\n%s\n' "$rust_value" "$sdk_value" | sort -V | head -n 1)" != "$rust_value" ]; then
		fail "MIN_PROTOCOL_VERSION is '$sdk_value' in $sdk_file, below the daemon's '$rust_value' in $wire_rust; the SDK may require a newer protocol than the daemon accepts, never an older one"
	fi
	current="$(sdk_string "$sdk_file" PROTOCOL_VERSION)"
	if [ -n "$sdk_value" ] && [ -n "$current" ] &&
		[ "$(printf '%s\n%s\n' "$sdk_value" "$current" | sort -V | tail -n 1)" != "$current" ]; then
		fail "MIN_PROTOCOL_VERSION is '$sdk_value' in $sdk_file, above its PROTOCOL_VERSION '$current'; the SDK would refuse every version it speaks"
	fi
}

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

# The TypeScript SDK counts in milliseconds and says so in the name.
duration_milliseconds() {
	local name="$1" value
	if [[ "$name" == *_MS ]]; then
		arithmetic_value "$2"
	else
		value="$(duration_seconds "$2")" && printf '%s\n' "$((value * 1000))"
	fi
}

check_timeout() {
	local rust_name="$1" sdk_file="$2" sdk_name="$3" rust_expr sdk_expr rust_value sdk_value
	rust_expr="$(rust_wire_expr "$wire_rust" "$rust_name")"
	sdk_expr="$(sdk_expr "$sdk_file" "$sdk_name")"
	if [ -z "$rust_expr" ]; then
		fail "$wire_rust has no $rust_name"
	elif [ -z "$sdk_expr" ]; then
		fail "$sdk_file has no $sdk_name"
	elif ! rust_value="$(duration_milliseconds "$rust_name" "$rust_expr")"; then
		fail "$rust_name in $wire_rust is not a Duration::from_secs value: $rust_expr"
	elif ! sdk_value="$(duration_milliseconds "$sdk_name" "$sdk_expr")"; then
		fail "$sdk_name in $sdk_file is not a plain duration: $sdk_expr"
	elif [ "$rust_value" != "$sdk_value" ]; then
		fail "$rust_name is $rust_value ms in $wire_rust but $sdk_name is $sdk_value ms in $sdk_file"
	fi
}

check_constant_number() {
	local rust_file="$1" rust_name="$2" sdk_file="$3" sdk_name="$4"
	local rust_expr sdk_expr rust_value sdk_value
	rust_expr="$(rust_wire_expr "$rust_file" "$rust_name")"
	sdk_expr="$(sdk_expr "$sdk_file" "$sdk_name")"
	if [ -z "$rust_expr" ]; then
		fail "$rust_file has no $rust_name"
	elif [ -z "$sdk_expr" ]; then
		fail "$sdk_file has no $sdk_name"
	elif ! rust_value="$(arithmetic_value "$rust_expr")"; then
		fail "$rust_name in $rust_file is not a plain number: $rust_expr"
	elif ! sdk_value="$(arithmetic_value "$sdk_expr")"; then
		fail "$sdk_name in $sdk_file is not a plain number: $sdk_expr"
	elif [ "$rust_value" != "$sdk_value" ]; then
		fail "$rust_name is $rust_value in $rust_file but $sdk_name is $sdk_value in $sdk_file"
	fi
}

check_constant_string() {
	local rust_file="$1" rust_name="$2" sdk_file="$3" sdk_name="$4"
	local rust_value sdk_value
	rust_value="$(rust_wire_string "$rust_file" "$rust_name")"
	sdk_value="$(sdk_string "$sdk_file" "$sdk_name")"
	if [ -z "$rust_value" ]; then
		fail "$rust_file has no $rust_name"
	elif [ -z "$sdk_value" ]; then
		fail "$sdk_file has no $sdk_name"
	elif [ "$rust_value" != "$sdk_value" ]; then
		fail "$rust_name is '$rust_value' in $rust_file but $sdk_name is '$sdk_value' in $sdk_file"
	fi
}

rust_string_list() {
	awk -v name="$2" '
		$0 ~ "^pub const " name ": &\\[&str\\] = &\\[" { inside = 1 }
		inside { print }
		inside && /];$/ { exit }
	' "$1" | grep -o '"[^"]*"' | tr -d '"' | sort || true
}

sdk_string_list() {
	awk -v name="$2" '
		$0 ~ "^(export )?(const )?" name "(: [^=]+)? =" { inside = 1 }
		inside {
			print
			for (i = 1; i <= length($0); i++) {
				c = substr($0, i, 1)
				if (c == "(" || c == "[" || c == "{") { depth++; opened = 1 }
				else if (c == ")" || c == "]" || c == "}") depth--
			}
			if (opened && depth <= 0) exit
		}
	' "$1" | grep -o '"[^"]*"' | tr -d '"' | sort || true
}

check_string_list() {
	local rust_file="$1" rust_name="$2" sdk_file="$3" sdk_name="$4"
	local rust_list sdk_list
	rust_list="$(rust_string_list "$rust_file" "$rust_name")"
	sdk_list="$(sdk_string_list "$sdk_file" "$sdk_name")"
	if [ -z "$rust_list" ]; then
		fail "$rust_file has no $rust_name list"
	elif [ -z "$sdk_list" ]; then
		fail "$sdk_file has no $sdk_name list"
	elif [ "$rust_list" != "$sdk_list" ]; then
		fail "$rust_name in $rust_file and $sdk_name in $sdk_file differ"
	fi
}

check_notification_set() {
	local rust_file="$1" pattern="$2" sdk_file="$3" sdk_name="$4"
	local rust_list sdk_list
	rust_list="$(sed -n '/^pub const NOTIFICATIONS: &\[NotificationSpec\] = &\[/,/^\];/p' "$rust_file" |
		sed -n 's/.*"\([^"]*\)".*/\1/p' | grep -E "$pattern" | sort || true)"
	sdk_list="$(sdk_string_list "$sdk_file" "$sdk_name")"
	if [ -z "$rust_list" ]; then
		fail "$rust_file NOTIFICATIONS has no entries matching '$pattern'"
	elif [ -z "$sdk_list" ]; then
		fail "$sdk_file has no $sdk_name list"
	elif [ "$rust_list" != "$sdk_list" ]; then
		fail "$sdk_name in $sdk_file does not match the notifications matching '$pattern' in $rust_file"
	fi
}

# Rust keeps these JSON-RPC error codes in named constants or WireError
# constructors; each SDK duplicates them in its wire module.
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

check_error_code() {
	local sdk_file="$1" function="$2" name="$3" rust_code sdk_code
	rust_code="$(rust_error_code "$function" "$name")"
	sdk_code="$(sdk_expr "$sdk_file" "$name")"
	if [ -z "$rust_code" ]; then
		fail "cannot find the Rust JSON-RPC error code for $name in $wire_rust"
	elif [ -z "$sdk_code" ]; then
		fail "$sdk_file has no $name"
	elif [ "$rust_code" != "$sdk_code" ]; then
		fail "$name is $rust_code in $wire_rust but $sdk_code in $sdk_file"
	fi
}

# check_sdk DIR EXTENSION PRIVATE CLIENT CLIHOST: PRIVATE prefixes the names the
# SDK keeps to itself; CLIENT and CLIHOST are the modules that differ by SDK.
check_sdk() {
	local dir="$1" ext="$2" private="$3" client="$1/$4.$2" clihost="$1/$5.$2"
	local wire="$dir/wire.$ext" dialogs="$dir/dialogs.$ext" skills="$dir/skills.$ext" name
	local dialog_rust=crates/borril-kernel/src/dialog.rs skills_rust=crates/borril-runtime/src/skills.rs
	local builtins_rust=crates/borril-runtime/src/builtins.rs methods_rust=crates/borrild/src/methods.rs

	check_constant_string "$wire_rust" PROTOCOL_VERSION "$wire" PROTOCOL_VERSION
	check_min_protocol_version "$wire"
	check_constant_number "$wire_rust" MAX_FRAME_BYTES "$wire" MAX_FRAME_BYTES
	check_constant_number "$wire_rust" MAX_PRINCIPAL_CHARS "$wire" MAX_PRINCIPAL_CHARS
	if [ "$ext" = ts ]; then
		check_timeout DEFAULT_FRAME_BODY_TIMEOUT "$wire" DEFAULT_FRAME_BODY_TIMEOUT_MS
	else
		check_timeout DEFAULT_FRAME_BODY_TIMEOUT "$wire" DEFAULT_FRAME_BODY_TIMEOUT
	fi

	check_error_code "$wire" parse_error RPC_PARSE_ERROR
	check_error_code "$wire" invalid_request RPC_INVALID_REQUEST
	check_error_code "$wire" method_not_found RPC_METHOD_NOT_FOUND
	check_error_code "$wire" invalid_params RPC_INVALID_PARAMS
	check_error_code "$wire" internal RPC_INTERNAL_ERROR
	check_error_code "$wire" daily_spend_limit DAILY_SPEND_LIMIT_CODE
	check_error_code "$wire" confirmation_required CONFIRMATION_REQUIRED_CODE
	for name in OVERLOADED_CODE IDEMPOTENCY_CONFLICT_CODE ALREADY_ANSWERED_CODE \
		INTERACTION_NOT_PENDING_CODE ROLE_FORBIDDEN_CODE OUT_OF_SCOPE_CODE CURSOR_INVALID_CODE \
		CURSOR_EXPIRED_CODE; do
		check_error_code "$wire" - "$name"
	done

	check_constant_number crates/borril-cli/src/host.rs HANDSHAKE_VERSION "$clihost" HANDSHAKE_VERSION
	check_string_list crates/borrild/src/bridge.rs VALID_HOOK_NAMES "$client" VALID_HOOK_NAMES
	check_notification_set "$methods_rust" '^(proactive|schedule)\.turn_(suspended|finished)$' \
		"$client" "${private}REPLY_METHODS"
	check_notification_set "$methods_rust" '^(stream\.(delta|reasoning_delta)|tool\.(args_delta|progress))$' \
		"$client" "${private}EPHEMERAL_EVENT_TYPES"

	check_constant_string "$builtins_rust" ASK_USER_TOOL "$dialogs" ASK_USER_TOOL
	check_constant_string "$builtins_rust" PROPOSE_PLAN_TOOL "$dir/types.$ext" PROPOSE_PLAN_TOOL
	for name in ASK_USER_KIND TOOL_APPROVAL_KIND PLAN_APPROVAL_KIND APPROVAL_QUESTION APPROVE_OPTION \
		ALWAYS_OPTION REJECT_OPTION; do
		check_constant_string "$dialog_rust" "$name" "$dialogs" "$name"
	done
	check_constant_number "$dialog_rust" MAX_DIALOG_TITLE_CHARS "$dialogs" "${private}MAX_TITLE_CHARS"
	check_constant_number "$dialog_rust" MAX_DIALOG_BODY_CHARS "$dialogs" "${private}MAX_BODY_CHARS"
	check_constant_number "$dialog_rust" MAX_QUESTION_TEXT_CHARS "$dialogs" "${private}MAX_QUESTION_CHARS"

	for name in MAX_SKILL_BYTES MAX_RESOURCE_BYTES MAX_RESOURCE_FILES MAX_RESOURCE_DEPTH; do
		check_constant_number "$skills_rust" "$name" "$skills" "$private$name"
	done
	check_constant_number "$skills_rust" MAX_CATALOG_BYTES "$skills" "${private}MAX_RESOURCES_TOTAL"
	check_string_list "$skills_rust" RESOURCE_DIRS "$skills" "${private}RESOURCE_DIRS"
	check_string_list "$skills_rust" RESOURCE_SUFFIXES "$skills" "${private}RESOURCE_SUFFIXES"
}

check_sdk sdk/python/borril py _ client _clihost
check_sdk sdk/typescript/src ts "" connection clihost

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
	local name pattern hex awk_pattern tag_pattern sample tag
	hex="$(printf '[0-9a-f]%.0s' $(seq 7))"
	for name in prerelease_tag legacy_prerelease_tag; do
		pattern="$(sed -n "s/^$name='\(.*\)'$/\1/p" "$release_script" | head -n 1)"
		if [[ "$pattern" != ^*'\.[0-9a-f]{7}$' ]]; then
			fail "$release_script has no $name pattern ending in \\.[0-9a-f]{7}\$: '$pattern'"
			continue
		fi
		awk_pattern="/${pattern%'[0-9a-f]{7}$'}$hex\$/"
		grep -qF -- "$awk_pattern" "$installer" ||
			fail "$installer does not pick nightly builds with $awk_pattern, the $name pattern in $release_script"
	done
	tag_pattern="$(sed -n "s/^TAG_PATTERN='\(.*\)'$/\1/p" "$installer" | head -n 1)"
	if ! sample="$("$release_script" prerelease-tag "$cargo_version" "85f1279$(printf '0%.0s' $(seq 33))")"; then
		fail "$release_script prerelease-tag fails for version $cargo_version"
		return
	fi
	for tag in "v$cargo_version" "$sample" "v${cargo_version%.*}.85f1279"; do
		grep -Eq -- "$tag_pattern" <<<"$tag" ||
			fail "TAG_PATTERN in $installer does not accept $tag, so --release refuses it"
	done
}

check_prerelease_tag_pattern

python3 -IB - <<'EOF' ||
import runpy

prices = runpy.run_path("scripts/update-models.py")["tier_prices"]
tier = lambda size, input: {"tier": {"type": "context", "size": size}, "input": input}
last = {"tiers": [tier(256, 4), tier(32, 2), tier(128, 3)]}
assert prices(last) == {"above_input_tokens": 32, "input": 4}, prices(last)
assert prices({"tiers": [tier(200, 2)]}) == {"above_input_tokens": 200, "input": 2}
assert prices({}) is None
EOF
	fail "scripts/update-models.py doesn't take the first size and the last prices of long prompts"

python3 -I scripts/update-models.py --check ||
	fail "the model table in the docs does not match the built-in catalog"

python3 -IB - <<'EOF' ||
import sys

sys.path.insert(0, "sdk/python")
from borril.skills import Skill

skills = Skill.discover("skills")
assert skills, "no skills found under skills/"
EOF
	fail "skills under skills/ fail Borril's skill loader"

[ "$failed" = 0 ] || exit 1
echo "$cargo_version"

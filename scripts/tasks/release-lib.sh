#!/usr/bin/env bash

LIB_CRATE="ownpg-core"
BIN_CRATE="ownpg"
ROOT_MANIFEST="Cargo.toml"
CLI_MANIFEST="crates/ownpg/Cargo.toml"
CHANGELOG="CHANGELOG.md"
UPGRADE_NOTES="UPGRADING.md"
ATTRIBUTION="THIRD_PARTY_NOTICES"
MCPB_MANIFEST="mcpb/manifest.json"
REGISTRY_MANIFEST="server.json"
REMOTE="origin"
RELEASE_URL_BASE="https://github.com/devops-infinity/ownpg-releases/releases/tag"
CRATES_API="https://crates.io/api/v1/crates"
USER_AGENT="ownpg-release-script (+https://github.com/devops-infinity/ownpg-releases)"
MINISIGN_KEY="${OWNPG_MINISIGN_KEY:-$HOME/.minisign/minisign.key}"
JQ_FLOOR="1.6"
CURL_FLOOR="7.52.0"

BRANCH="main"
VERSION=""
BUMP=""
CURRENT_VERSION=""
STEP="startup"
STEP_NO=0
WORK_DIR=""
RESUME_REQUESTED=0
LIB_PUBLISHED=0
BIN_PUBLISHED=0
CRATE_HTTP_STATUS=""
CRATE_BODY_FILE=""

step() {
	STEP_NO=$((STEP_NO + 1))
	STEP="$1"
	say INFO "step $STEP_NO: $1"
}

on_error() {
	say FAILED "step '$STEP' failed with exit $1"
}

make_work_folder() {
	WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ownpg-release.XXXXXX")"
}

close_work_folder() {
	local status="$1"
	if [[ -n "$WORK_DIR" && -d "$WORK_DIR" ]]; then
		rm -f -- "$WORK_DIR/windows-sign.pass"
		if [[ $status -ne 0 ]]; then
			say INFO "full logs kept at: $(keep_failed_logs "$WORK_DIR" "$REPO/target/release-logs")"
		else
			rm -rf -- "$WORK_DIR"
		fi
	fi
}

resume_command() {
	printf 'scripts/release.sh resume --dry-run -- --version %s' "$VERSION"
	[[ "$BRANCH" == "main" ]] || printf ' --branch %s' "$BRANCH"
	printf '\n'
}

require_approval() {
	[[ "${DEVKIT_APPROVED:-0}" == "1" ]] ||
		die "this step reaches public registries, so it runs only from an approved plan: scripts/release.sh $1 prints the plan, and the command it gives with --approve runs it once"
}

read_release_words() {
	while [[ $# -gt 0 ]]; do
		case "$1" in
		--version)
			[[ $# -ge 2 ]] || die "--version needs X.Y.Z"
			VERSION="$2"
			shift 2
			;;
		--major | --minor | --patch)
			BUMP="${1#--}"
			shift
			;;
		--branch)
			[[ $# -ge 2 ]] || die "--branch needs a branch name"
			BRANCH="$2"
			shift 2
			;;
		-h | --help)
			usage
			exit 0
			;;
		*)
			usage
			die "unknown option: $1"
			;;
		esac
	done
	if [[ -n "$BUMP" && -n "$VERSION" ]]; then
		die "give either --$BUMP or --version, not both"
	fi
	if [[ -z "$BUMP" && -z "$VERSION" ]]; then
		usage
		die "say which release: --major, --minor, --patch, or --version X.Y.Z"
	fi
	if [[ -n "$VERSION" ]]; then
		valid_version "$VERSION" || die "not a semver triple: $VERSION"
	fi
}

log_path_for() {
	printf '%s/%s.log' "$WORK_DIR" "$(printf '%s' "$1" | tr -c 'A-Za-z0-9' '-')"
}

run() {
	local label="$1"
	shift
	STEP="$label"
	local log code=0
	log="$(log_path_for "$label")"
	"$@" >"$log" 2>&1 || code=$?
	if [[ $code -ne 0 ]]; then
		report_failed_log "$log"
		say FAILED "$label (exit $code)"
		exit "$code"
	fi
	say SUCCESS "$label"
}

require_tools() {
	local tool
	for tool in "$@"; do
		command -v "$tool" >/dev/null 2>&1 || die "$tool is not on PATH"
	done
}

require_tool_version() {
	local tool="$1" reported="$2" floor="$3" hint="$4" found=""
	if [[ "$reported" =~ ([0-9]+\.[0-9]+(\.[0-9]+)?) ]]; then
		found="${BASH_REMATCH[1]}"
	fi
	[[ -n "$found" ]] || die "could not read a version number for $tool from: $reported"
	version_at_least "$found" "$floor" ||
		die "$tool $found is first on PATH, but this script needs $tool $floor or newer; $hint"
	say SUCCESS "$tool $found"
}

require_credentials() {
	if [[ -f "$HOME/.cargo/credentials.toml" ]]; then
		return 0
	fi
	if [[ -n "${CARGO_REGISTRY_TOKEN:-}" ]]; then
		say INFO "using CARGO_REGISTRY_TOKEN from the environment"
		return 0
	fi
	die "no crates.io credentials: run 'cargo login' or set CARGO_REGISTRY_TOKEN"
}

require_npm_auth() {
	[[ "${OWNPG_SKIP_NPM:-0}" == "1" ]] && return 0
	require_tools npm
	npm whoami >/dev/null 2>&1 ||
		die "npm is not logged in; put a publish token that bypasses 2FA in ~/.npmrc, or set OWNPG_SKIP_NPM=1"
	say SUCCESS "npm is logged in"
}

require_gh_auth() {
	gh auth status >/dev/null 2>&1 || die "gh is not authenticated: run 'gh auth login'"
}

require_minisign_key() {
	[[ -f "$MINISIGN_KEY" ]] || die "no minisign secret key at $MINISIGN_KEY; run 'minisign -G' once, or point OWNPG_MINISIGN_KEY at the key"
}

require_llvm_tools() {
	local sysroot
	sysroot="$(rustc --print sysroot)" || die "rustc could not report its sysroot"
	[[ -x "$sysroot/lib/rustlib/$(host_triple)/bin/llvm-ar" ]] ||
		die "the llvm-tools component is missing, and cargo-xwin needs its llvm-lib for the Windows ARM64 build; run: rustup component add llvm-tools"
}

check_distribution_version() {
	local declared installed
	declared="$(awk '
		/^\[workspace\.metadata\.dist\]/ { in_section = 1; next }
		/^\[/ { in_section = 0 }
		in_section && /^cargo-dist-version[[:space:]]*=/ {
			if (match($0, /"[^"]*"/)) {
				print substr($0, RSTART + 1, RLENGTH - 2)
				exit
			}
		}
	' "$ROOT_MANIFEST")"
	[[ -n "$declared" ]] || die "no cargo-dist-version in [workspace.metadata.dist] of $ROOT_MANIFEST"
	installed="$(dist --version | awk '{print $2}')"
	[[ "$installed" == "$declared" ]] ||
		die "dist $installed is on PATH but $ROOT_MANIFEST declares cargo-dist-version = \"$declared\"; install $declared or update the manifest"
}

valid_version() {
	[[ "$1" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]
}

next_version() {
	local current="$1" kind="$2" major minor patch
	IFS=. read -r major minor patch <<<"$current"
	case "$kind" in
	major) printf '%d.0.0\n' "$((major + 1))" ;;
	minor) printf '%d.%d.0\n' "$major" "$((minor + 1))" ;;
	patch) printf '%d.%d.%d\n' "$major" "$minor" "$((patch + 1))" ;;
	*) return 1 ;;
	esac
}

version_greater() {
	local -a new old
	IFS=. read -r -a new <<<"$1"
	IFS=. read -r -a old <<<"$2"
	local i
	for i in 0 1 2; do
		if ((10#${new[i]} > 10#${old[i]})); then
			return 0
		fi
		if ((10#${new[i]} < 10#${old[i]})); then
			return 1
		fi
	done
	return 1
}

load_current_version() {
	CURRENT_VERSION="$(workspace_version "$ROOT_MANIFEST")"
	[[ -n "$CURRENT_VERSION" ]] || die "could not read the version from $ROOT_MANIFEST"
	valid_version "$CURRENT_VERSION" || die "the version in $ROOT_MANIFEST is not a semver triple: $CURRENT_VERSION"
	if [[ -n "$BUMP" ]]; then
		VERSION="$(next_version "$CURRENT_VERSION" "$BUMP")" || die "unknown bump: $BUMP"
		say INFO "$BUMP release: $CURRENT_VERSION -> $VERSION"
	fi
}

require_level_branch() {
	local current behind
	current="$(git rev-parse --abbrev-ref HEAD)"
	[[ "$current" == "$BRANCH" ]] || die "on branch $current; a release is cut from $BRANCH"
	say SUCCESS "on $BRANCH"
	git fetch --quiet "$REMOTE" "$BRANCH" || die "could not fetch $REMOTE/$BRANCH"
	behind="$(git rev-list --count "HEAD..$REMOTE/$BRANCH")"
	[[ "$behind" -eq 0 ]] || die "$BRANCH is $behind commit(s) behind $REMOTE/$BRANCH; pull first"
	say SUCCESS "$BRANCH is level with $REMOTE/$BRANCH"
}

require_release_tools() {
	require_tools "$@"
	require_tool_version jq "$(jq --version)" "$JQ_FLOOR" "install it with: brew install jq"
	require_tool_version curl "$(curl --version | awk 'NR == 1 { print $2 }')" "$CURL_FLOOR" \
		"install it with: brew install curl, then put \$(brew --prefix curl)/bin ahead of /usr/bin on PATH"
}

require_release_accounts() {
	require_credentials
	require_gh_auth
	require_npm_auth
	require_minisign_key
}

fetch_crate() {
	local name="$1"
	CRATE_BODY_FILE="$WORK_DIR/crate-$name.json"
	CRATE_HTTP_STATUS="$(curl -sS -A "$USER_AGENT" --connect-timeout 10 --max-time 30 \
		--retry 3 --retry-delay 2 --retry-max-time 60 -o "$CRATE_BODY_FILE" \
		-w '%{http_code}' "$CRATES_API/$name" 2>/dev/null)" || CRATE_HTTP_STATUS="000"
}

crate_has_version() {
	jq -e --arg want "$1" '[.versions[].num] | index($want) != null' "$CRATE_BODY_FILE" >/dev/null 2>&1
}

published_already() {
	local name="$1"
	fetch_crate "$name"
	case "$CRATE_HTTP_STATUS" in
	404)
		say INFO "$name is not on crates.io yet; this would be its first release"
		return 1
		;;
	200)
		crate_has_version "$VERSION"
		;;
	000)
		die "could not reach crates.io for $name (network error); check the connection and try again"
		;;
	*)
		die "crates.io answered $CRATE_HTTP_STATUS for $name"
		;;
	esac
}

check_registry_state() {
	if published_already "$LIB_CRATE"; then LIB_PUBLISHED=1; fi
	if published_already "$BIN_CRATE"; then BIN_PUBLISHED=1; fi

	if [[ $BIN_PUBLISHED -eq 1 && $LIB_PUBLISHED -eq 0 ]]; then
		die "$BIN_CRATE $VERSION is on crates.io but $LIB_CRATE $VERSION is not; sort that out by hand"
	fi
	if [[ $LIB_PUBLISHED -eq 1 ]]; then
		[[ $RESUME_REQUESTED -eq 1 ]] ||
			die "$VERSION is already on crates.io for $LIB_CRATE$([[ $BIN_PUBLISHED -eq 1 ]] && printf ' and %s' "$BIN_CRATE"); a published version cannot be replaced, so finish it with: $(resume_command)"
		say WARNING "this run resumes a part-finished $VERSION release; steps that already happened are skipped"
		return 0
	fi
	say SUCCESS "$VERSION is free on crates.io for both crates"
}

write_attribution() {
	run "generate third-party notices" python3 scripts/tasks/third-party-notices.py "$ATTRIBUTION"
	[[ -s "$ATTRIBUTION" ]] || die "$ATTRIBUTION came out empty"
}

replace_atomically() {
	local target="$1" source="$2" directory temporary_file
	directory="$(dirname -- "$target")"
	temporary_file="$(mktemp "$directory/.replace.XXXXXX")" || die "could not create a temp file for $target"
	cat -- "$source" >"$temporary_file"
	mv -f -- "$temporary_file" "$target"
}

rewrite_file() {
	local target="$1" program="$2"
	shift 2
	local temporary_file="$WORK_DIR/rewrite.tmp" code=0
	awk "$@" -f "$program" "$target" >"$temporary_file" || code=$?
	if [[ $code -ne 0 ]]; then
		rm -f -- "$temporary_file"
		return "$code"
	fi
	if cmp -s -- "$temporary_file" "$target"; then
		rm -f -- "$temporary_file"
		return 0
	fi
	replace_atomically "$target" "$temporary_file"
	rm -f -- "$temporary_file"
}

bump_workspace_version() {
	local workspace_program="$WORK_DIR/bump-workspace.awk"
	cat >"$workspace_program" <<-'AWK'
		/^\[/ { section = $0 }
		{
			if (!done && section == "[workspace.package]" && $0 ~ /^version[[:space:]]*=/) {
				sub(/"[^"]*"/, "\"" new "\"")
				done = 1
			}
			print
		}
		END { if (!done) exit 3 }
	AWK
	rewrite_file "$ROOT_MANIFEST" "$workspace_program" -v new="$VERSION" ||
		die "no version line under [workspace.package] in $ROOT_MANIFEST"
	say SUCCESS "$ROOT_MANIFEST [workspace.package] version is $VERSION"

	local dependency_program="$WORK_DIR/bump-dependency.awk"
	cat >"$dependency_program" <<-'AWK'
		{
			if (!done && $0 ~ /^ownpg-core[[:space:]]*=/) {
				if (sub(/version[[:space:]]*=[[:space:]]*"[^"]*"/, "version = \"" new "\"")) done = 1
			}
			print
		}
		END { if (!done) exit 3 }
	AWK
	rewrite_file "$CLI_MANIFEST" "$dependency_program" -v new="$VERSION" ||
		die "no ownpg-core dependency version in $CLI_MANIFEST"
	say SUCCESS "$CLI_MANIFEST ownpg-core dependency is $VERSION"

	bump_json_manifest "$MCPB_MANIFEST" '.version'
	bump_json_manifest "$REGISTRY_MANIFEST" '.version' '.packages[] | select(.registryType == "cargo") | .version'
}

bump_json_manifest() {
	local file="$1" staged="$WORK_DIR/json-bump.tmp"
	shift
	if json_versions_match "$file" "$VERSION" "$@"; then
		say INFO "$file already carries $VERSION, left as it is"
		return 0
	fi
	set_json_versions "$file" "$VERSION" "$staged" "$@" ||
		die "could not change only the version fields of $file to $VERSION; set them by hand"
	replace_atomically "$file" "$staged"
	rm -f -- "$staged"
	say SUCCESS "$file version is $VERSION"
}

move_changelog_section() {
	local today program="$WORK_DIR/changelog.awk"
	if [[ ! -f "$CHANGELOG" ]]; then
		say WARNING "$CHANGELOG does not exist; the release notes come from the commit subjects since the previous tag"
		return 0
	fi
	if grep -qF "## [$VERSION]" "$CHANGELOG"; then
		say INFO "$CHANGELOG already has a $VERSION section"
		add_changelog_link
		advance_unreleased_link
		return 0
	fi
	today="$(date +%F)"
	cat >"$program" <<-'AWK'
		!done && /^## \[Unreleased\]/ {
			print "## [Unreleased]"
			print ""
			print "## [" new "] - " today
			done = 1
			next
		}
		{ print }
		END { if (!done) exit 3 }
	AWK
	if rewrite_file "$CHANGELOG" "$program" -v new="$VERSION" -v today="$today"; then
		say SUCCESS "$CHANGELOG now records $VERSION on $today"
	else
		say WARNING "$CHANGELOG has no [Unreleased] section; write the $VERSION entry by hand"
		return 0
	fi
	add_changelog_link
	advance_unreleased_link
}

name_the_release_in_upgrade_notes() {
	local program="$WORK_DIR/upgrade-notes.awk"
	[[ -f "$UPGRADE_NOTES" ]] || return 0
	printf '{ gsub(/the next release/, new); print }\n' >"$program"
	rewrite_file "$UPGRADE_NOTES" "$program" -v new="$VERSION" ||
		die "could not name $VERSION in $UPGRADE_NOTES"
	say SUCCESS "$UPGRADE_NOTES names $VERSION"
}

advance_unreleased_link() {
	local program="$WORK_DIR/changelog-unreleased.awk"
	cat >"$program" <<-'AWK'
		/^\[Unreleased\]: / { sub(/\/compare\/v[0-9]+\.[0-9]+\.[0-9]+\.\.\.HEAD$/, "/compare/v" new "...HEAD") }
		{ print }
	AWK
	rewrite_file "$CHANGELOG" "$program" -v new="$VERSION" ||
		die "could not point the [Unreleased] link of $CHANGELOG at v$VERSION"
}

add_changelog_link() {
	local link="[$VERSION]: $RELEASE_URL_BASE/v$VERSION" program="$WORK_DIR/changelog-link.awk"
	if grep -qF "[$VERSION]: " "$CHANGELOG"; then
		say INFO "$CHANGELOG already carries a link reference for $VERSION"
		return 0
	fi
	cat >"$program" <<-'AWK'
		{ print }
		!done && /^\[Unreleased\]: / { print link; done = 1 }
		END { if (!done) print link }
	AWK
	rewrite_file "$CHANGELOG" "$program" -v link="$link" ||
		die "could not add the link reference for $VERSION to $CHANGELOG"
	say SUCCESS "$CHANGELOG links $VERSION to $RELEASE_URL_BASE/v$VERSION"
}

distribution_targets() {
	local plan="$WORK_DIR/dist-plan.json" log="$WORK_DIR/dist-plan.log" code=0
	dist plan --tag="v$VERSION" --output-format=json >"$plan" 2>"$log" || code=$?
	if [[ $code -ne 0 ]]; then
		report_failed_log "$log"
		die "dist plan failed (exit $code) for v$VERSION"
	fi
	jq -er '.ci.github.artifacts_matrix.include[].targets[]' "$plan" ||
		die "dist plan produced JSON without .ci.github.artifacts_matrix.include[].targets[]; the dist output schema may have changed"
}

host_triple() {
	rustc -vV | awk '/^host:/ { print $2 }'
}

changelog_section() {
	awk -v want="$VERSION" '
		BEGIN { gsub(/[.]/, "\\.", want) }
		/^## \[/ {
			if (printing) exit
			printing = ($0 ~ ("\\[" want "\\]"))
			next
		}
		printing && /^\[[^]]*\]:/ { exit }
		printing { print }
	' "$CHANGELOG"
}

changelog_section_problem() {
	local heading_count
	heading_count="$(grep -cF "## [$VERSION]" "$CHANGELOG" || true)"
	if [[ "$heading_count" -ne 1 ]]; then
		printf '%s headings for [%s], expected exactly one' "$heading_count" "$VERSION"
		return 0
	fi
	if ! grep -q '[^[:space:]]' < <(changelog_section); then
		printf 'the [%s] section is empty' "$VERSION"
		return 0
	fi
	return 1
}

check_semver() {
	fetch_crate "$LIB_CRATE"
	if [[ "$CRATE_HTTP_STATUS" != "200" ]]; then
		say INFO "cargo semver-checks skipped: $LIB_CRATE is not on crates.io yet"
		return 0
	fi
	run "cargo semver-checks" cargo semver-checks check-release -p "$LIB_CRATE" --color never
}

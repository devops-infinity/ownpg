#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/release-rehearsal.sh" "$@"
shopt -s inherit_errexit
source "$REPO/scripts/tasks/release-lib.sh"

LOCK_FILE="Cargo.lock"
PUBLIC_RELEASE_REPO="devops-infinity/ownpg-releases"
MUTATED=0

usage() {
	cat <<'USAGE'
Usage: scripts/release.sh rehearsal -- --patch | --minor | --major | --version X.Y.Z [--branch NAME]

Run every check of a release and the version bump, publish nothing, and revert
the bump. It installs nothing and builds no prebuilt binaries:
scripts/rehearse.sh builds and tests those.

  --major          rehearse the next major version, worked out from the current one
  --minor          rehearse the next minor version
  --patch          rehearse the next patch version
  --version X.Y.Z  rehearse this exact version instead of a computed one
  --branch NAME    rehearse from this branch instead of main
  -h, --help       show this
USAGE
}

tracked_release_files() {
	local file
	for file in "$ROOT_MANIFEST" "$CLI_MANIFEST" "$LOCK_FILE" "$CHANGELOG" "$UPGRADE_NOTES" "$MCPB_MANIFEST" "$REGISTRY_MANIFEST"; do
		[[ -f "$file" ]] && printf '%s\n' "$file"
	done
	return 0
}

snapshot_tree() {
	local file
	while IFS= read -r file; do
		mkdir -p -- "$WORK_DIR/backup/$(dirname -- "$file")"
		cp -p -- "$file" "$WORK_DIR/backup/$file"
	done < <(tracked_release_files)
	MUTATED=1
}

restore_tree() {
	local file
	while IFS= read -r file; do
		if [[ -f "$WORK_DIR/backup/$file" ]]; then
			cp -p -- "$WORK_DIR/backup/$file" "$file"
		fi
	done < <(tracked_release_files)
	MUTATED=0
}

on_exit() {
	local status=$?
	if [[ $MUTATED -eq 1 ]]; then
		restore_tree
		say WARNING "the version bump was reverted; the tree is back on $CURRENT_VERSION and nothing was published"
	fi
	close_work_folder "$status"
}

report_public_release() {
	local where="$1"
	shift
	if gh release view "v$VERSION" "$@" >/dev/null 2>&1; then
		say WARNING "a GitHub release v$VERSION already exists on $where"
	else
		say SUCCESS "no GitHub release v$VERSION exists yet on $where"
	fi
}

read_release_words "$@"
cd "$REPO"
trap 'on_error $?' ERR
trap on_exit EXIT
make_work_folder
say INFO "repository $REPO"

step "pre-flight"
require_release_tools git cargo curl jq awk shasum unzip tar python3 cargo-about cargo-auditable cargo-cyclonedx cargo-semver-checks dist gh minisign mcpb
require_level_branch
require_release_accounts
check_distribution_version
require_llvm_tools
load_current_version
check_registry_state
if [[ "$VERSION" == "$CURRENT_VERSION" ]]; then
	say INFO "the manifests already carry $VERSION, so the bump step changes nothing"
else
	version_greater "$VERSION" "$CURRENT_VERSION" || die "$VERSION is not greater than the current $CURRENT_VERSION"
	say SUCCESS "$CURRENT_VERSION -> $VERSION"
fi

step "public API and notices"
check_semver
write_attribution

step "packaging proof"
run "cargo publish --dry-run -p $LIB_CRATE" cargo publish --dry-run -p "$LIB_CRATE" --locked --color=never

step "version bump"
snapshot_tree
bump_workspace_version
run "cargo check after the bump" cargo check --workspace --all-targets --all-features --color=never
run "cargo check --locked" cargo check --workspace --all-targets --all-features --locked --color=never
say SUCCESS "$LOCK_FILE records $VERSION"

step "changelog and upgrade notes"
move_changelog_section
name_the_release_in_upgrade_notes

step "release-profile rebuild"
run "cargo build --release" cargo build --release --locked --color=never
PRINTED="$("${CARGO_TARGET_DIR:-$REPO/target}/release/$BIN_CRATE" version --format json 2>&1 || true)"
[[ "$(jq -r '.version' <<<"$PRINTED" 2>/dev/null || true)" == "$VERSION" ]] ||
	die "the release build prints '$PRINTED', expected JSON with the version $VERSION"
say SUCCESS "the release build runs and reports $VERSION; the rehearsal installs nothing"

step "dist rehearsal"
mapfile -t TARGETS < <(distribution_targets)
if [[ ${#TARGETS[@]} -gt 0 ]]; then
	say SUCCESS "dist plan recognizes ${#TARGETS[@]} targets: ${TARGETS[*]}"
else
	say WARNING "dist plan returned no targets for v$VERSION"
fi
if PROBLEM="$(changelog_section_problem)"; then
	say WARNING "$CHANGELOG: $PROBLEM; the GitHub Release step would refuse to publish"
else
	say SUCCESS "$CHANGELOG has one non-empty [$VERSION] section"
fi
report_public_release "this repository"
report_public_release "$PUBLIC_RELEASE_REPO" --repo "$PUBLIC_RELEASE_REPO"

restore_tree
say INFO "the bump was written to disk, built without installing, and then reverted"
say INFO "$ROOT_MANIFEST, $CLI_MANIFEST, $LOCK_FILE, and $CHANGELOG are back on $CURRENT_VERSION"
say SUCCESS "rehearsal finished; nothing was published, tagged, or pushed"

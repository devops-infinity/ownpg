#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/release-prepare.sh" "$@"
shopt -s inherit_errexit
source "$REPO/scripts/tasks/release-lib.sh"

usage() {
	cat <<'USAGE'
Usage: scripts/release.sh prepare -- --patch | --minor | --major | --version X.Y.Z [--branch NAME]

Write the version bump and the changelog heading into the working tree and
stop. Nothing is published, committed, or pushed, so the bump reaches the
branch the release is cut from through a pull request or a commit of yours.

  --major          release the next major version, worked out from the current one
  --minor          release the next minor version
  --patch          release the next patch version
  --version X.Y.Z  release this exact version instead of a computed one
  --branch NAME    the branch the release is cut from, main when left out
  -h, --help       show this
USAGE
}

on_exit() {
	close_work_folder "$?"
}

read_release_words "$@"
cd "$REPO"
trap 'on_error $?' ERR
trap on_exit EXIT
make_work_folder
say INFO "repository $REPO"

require_tools git cargo jq awk cmp
load_current_version
version_greater "$VERSION" "$CURRENT_VERSION" || die "$VERSION is not greater than the current $CURRENT_VERSION"
step "version bump"
bump_workspace_version
run "cargo check after the bump" cargo check --workspace --all-targets --all-features --color=never
say SUCCESS "Cargo.lock records $VERSION"
step "changelog and upgrade notes"
move_changelog_section
name_the_release_in_upgrade_notes
say SUCCESS "the $CURRENT_VERSION -> $VERSION bump is in the working tree; write the changelog entries, commit it, and bring it to $BRANCH, then run scripts/verify.sh and scripts/rehearse.sh there, and make the plan with scripts/release.sh cut --dry-run -- --version $VERSION"

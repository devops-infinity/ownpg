#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/release-yank.sh" "$@"
shopt -s inherit_errexit
source "$REPO/scripts/tasks/release-lib.sh"

ACTION=""

usage() {
	cat <<'USAGE'
Usage: scripts/release.sh yank --dry-run -- X.Y.Z
       scripts/release.sh unyank --dry-run -- X.Y.Z

Both reach crates.io, so --dry-run prints a plan first, and the command it
gives with --approve runs that plan once.

  --yank X.Y.Z     yank that version from both crates, binary first
  --unyank X.Y.Z   put a yanked version back, library first
  -h, --help       show this
USAGE
}

on_exit() {
	close_work_folder "$?"
}

yank_crates() {
	local action_word="$1"
	local action="yank"
	local -a order=("$BIN_CRATE" "$LIB_CRATE")
	if [[ "$action_word" == "unyank" ]]; then
		action="unyank"
		order=("$LIB_CRATE" "$BIN_CRATE")
	fi

	require_tools cargo
	require_credentials

	say INFO "$action $VERSION from ${order[0]} then ${order[1]}"
	if [[ "$action" == "yank" ]]; then
		say WARNING "a yank does not delete anything"
		say WARNING "it stops new resolution; a lockfile that already names $VERSION still fetches it"
		say WARNING "the source stays downloadable from crates.io"
	fi

	local name code
	local -a command
	for name in "${order[@]}"; do
		code=0
		command=(cargo yank "$name" --version "$VERSION")
		if [[ "$action_word" == "unyank" ]]; then
			command+=(--undo)
		fi
		"${command[@]}" >"$WORK_DIR/$action-$name.log" 2>&1 || code=$?
		if [[ $code -ne 0 ]]; then
			report_failed_log "$WORK_DIR/$action-$name.log"
			die "$action of $name $VERSION failed (exit $code)"
		fi
		say SUCCESS "$action $name $VERSION"
	done
}

while [[ $# -gt 0 ]]; do
	case "$1" in
	--yank | --unyank)
		[[ $# -ge 2 ]] || die "$1 needs X.Y.Z"
		[[ -z "$ACTION" ]] || die "give --yank or --unyank once"
		ACTION="${1#--}"
		VERSION="$2"
		shift 2
		;;
	--major | --minor | --patch)
		die "$1 names a new version, so it cannot be combined with --yank or --unyank"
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
[[ -n "$ACTION" ]] || {
	usage
	die "say which: --yank X.Y.Z or --unyank X.Y.Z"
}
valid_version "$VERSION" || die "not a semver triple: $VERSION"
require_approval "$ACTION --dry-run -- $VERSION"

cd "$REPO"
trap 'on_error $?' ERR
trap on_exit EXIT
make_work_folder
say INFO "repository $REPO"
yank_crates "$ACTION"

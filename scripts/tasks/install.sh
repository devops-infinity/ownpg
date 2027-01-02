#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/install.sh" "$@"
shopt -s inherit_errexit
log_line() { say "$@"; }
INSTALL_PROGRAM="ownpg"
RELEASES_URL="https://github.com/devops-infinity/ownpg-releases/releases"
source "$REPO/scripts/tasks/install-lib.sh"
PROFILE="release"
INSTALL_DIR="${OWNPG_INSTALL_DIR:-$HOME/.local/bin}"
INSTALL_DIR_EXPLICIT=0
[[ -z "${OWNPG_INSTALL_DIR:-}" ]] || INSTALL_DIR_EXPLICIT=1
RUN_GATE=0
CHECK_ONLY=0
KEEP_BREW=0
RUN_SETUP=1
HAS_BREW_FORMULA=0
INSTALL_STAGE=""
RELEASE_FOLDER=""
ORIGINAL_ARGUMENTS=("$@")
REMOVED_FOLDERS=()
FULL_CLEAN=0
KEEP_BUILD=0
PRUNE_ONLY=0
STALE_DAYS="${OWNPG_STALE_DAYS:-7}"

usage() {
	cat <<'USAGE'
Usage: scripts/install.sh [-- options]

Install OwnPG on this machine. The system, the CPU, and the C library are
detected. With Rust, a C compiler, and libclang, this checkout is built and
installed. Without one of them, the released file for this machine is
downloaded, checked against its signature and checksum, and installed. Linux
and macOS are supported; on Windows, Git Bash builds this checkout with Rust.
The new program must start before it replaces the old one, and the old one
comes back when it does not. A copy of ownpg in /usr/local/bin,
/opt/homebrew/bin, or the bin folder of cargo is removed, so that one program
answers; --dir keeps them all, and --check lists them. No running server is stopped: the last lines name
each one that still runs the old program, and how to load the new one. No step
uses sudo.

  --debug           build the debug profile instead of release
  --dir <path>      install into this directory instead of ~/.local/bin, and leave every copy in a system directory alone
  --gate            run the verification gate, scripts/verify.sh, before building
  --skip-gate       install without the gate, which is the default
  --keep-brew       keep an existing Homebrew ownpg formula
  --skip-setup      install the program only; leave out the agent skill, the
                    shell completions, and the manual page
  --check           print what was detected and the plan, then exit
  --dry-run         same as --check
  --full-clean      empty target/ first, so the next build starts cold
  --keep-build      leave target/ alone this run, in the gate too
  --stale-days <n>  drop build data unused for this many days (default 7)
  --prune-only      drop old build data and exit without building
  -h, --help        show this

Every build first drops what target/ no longer needs and says how much that
gave back: raw coverage files, files of versions older than the newest release
tag, builds that a newer one replaced, and the oldest builds over 40 GB. What
the next build reuses is kept, and so are the rehearsed release files in
target/distrib. Nothing is dropped while cargo works in this project. Use
--full-clean to reclaim all of it and pay for one cold build.

Environment:
  OWNPG_INSTALL_DIR   same as --dir
  OWNPG_STALE_DAYS    same as --stale-days
USAGE
}

usage_error() {
	usage >&2
	say FAILED "$1"
	exit 2
}

while [[ $# -gt 0 ]]; do
	case "$1" in
	--debug)
		PROFILE="debug"
		shift
		;;
	--dir)
		[[ $# -ge 2 && -n "$2" ]] || usage_error "--dir needs a path"
		INSTALL_DIR="$2"
		INSTALL_DIR_EXPLICIT=1
		shift 2
		;;
	--gate)
		RUN_GATE=1
		shift
		;;
	--skip-gate)
		RUN_GATE=0
		shift
		;;
	--keep-brew)
		KEEP_BREW=1
		shift
		;;
	--skip-setup)
		RUN_SETUP=0
		shift
		;;
	--check | --dry-run)
		CHECK_ONLY=1
		shift
		;;
	--full-clean)
		FULL_CLEAN=1
		shift
		;;
	--keep-build)
		KEEP_BUILD=1
		shift
		;;
	--stale-days)
		[[ $# -ge 2 ]] || usage_error "--stale-days needs a whole number of days"
		STALE_DAYS="$2"
		shift 2
		;;
	--prune-only)
		PRUNE_ONLY=1
		shift
		;;
	-h | --help)
		usage
		exit 0
		;;
	*)
		usage_error "unknown option: $1"
		;;
	esac
done

[[ "$STALE_DAYS" =~ ^[0-9]{1,5}$ ]] || die "stale days must be a whole number, got: $STALE_DAYS"
if [[ $FULL_CLEAN -eq 1 && $KEEP_BUILD -eq 1 ]]; then
	say WARNING "--full-clean and --keep-build were both given; --full-clean wins"
fi

[[ "$INSTALL_DIR" == /* ]] || INSTALL_DIR="$PWD/${INSTALL_DIR#./}"
cd "$REPO"

clean_up() {
	discard_staged_binary
	discard_staged_file
	[[ -z "$RELEASE_FOLDER" ]] || rm -rf -- "$RELEASE_FOLDER"
}
on_signal() {
	local -a rerun=("$REPO/scripts/install.sh")
	local line
	((${#ORIGINAL_ARGUMENTS[@]} == 0)) || rerun+=(-- "${ORIGINAL_ARGUMENTS[@]}")
	printf -v line '%q ' "${rerun[@]}"
	say FAILED "interrupted${INSTALL_STAGE:+ during: $INSTALL_STAGE}; to finish the install, run: ${line% }"
	clean_up
	trap - "$1" EXIT
	kill -s "$1" "$$"
}
trap clean_up EXIT
trap 'on_signal INT' INT
trap 'on_signal TERM' TERM

prune_build_data() {
	if [[ $FULL_CLEAN -eq 1 ]]; then
		clean_build_data "$REPO" --everything
	elif [[ $KEEP_BUILD -eq 1 ]]; then
		say INFO "leaving target/ alone"
	else
		clean_build_data "$REPO" --stale-days "$STALE_DAYS"
	fi
}

detect_brew_formula() {
	if command -v brew >/dev/null 2>&1 && brew list --formula ownpg >/dev/null 2>&1; then
		HAS_BREW_FORMULA=1
	fi
}

brew_plan() {
	if [[ $HAS_BREW_FORMULA -eq 0 || $PRUNE_ONLY -eq 1 ]]; then
		printf 'none\n'
	elif [[ $KEEP_BREW -eq 1 || $INSTALL_DIR_EXPLICIT -eq 1 ]]; then
		printf 'keep\n'
	else
		printf 'remove\n'
	fi
}

report_plan() {
	local action="build and install" gate="skipped" setup="agent skill, shell completions, manual page" removed=""
	if [[ $PRUNE_ONLY -eq 1 ]]; then
		action="prune stale build data only"
	elif [[ "$INSTALL_METHOD" == release ]]; then
		action="download and install $INSTALL_VERSION for $INSTALL_TARGET"
	elif [[ $RUN_GATE -eq 1 ]]; then
		gate="scripts/verify.sh"
	fi
	[[ $RUN_SETUP -eq 1 && $PRUNE_ONLY -eq 0 ]] || setup="skipped"
	[[ $PRUNE_ONLY -eq 1 || $INSTALL_DIR_EXPLICIT -eq 1 ]] || removed="$(other_copies | tr '\n' ' ')"
	printf 'platform: %s\narchitecture: %s\nlibc: %s\ntoolchain: %s\nprofile: %s\ninstalled: %s\ninstall_dir: %s\naction: %s\ngate: %s\nsetup: %s\nbrew: %s\nother_copies_removed: %s\nstale_days: %s\n' \
		"$MACHINE_SYSTEM" "$MACHINE_ARCH" "${MACHINE_LIBC:-none}${MACHINE_LIBC_VERSION:+ $MACHINE_LIBC_VERSION}" "${BUILD_RUST:-missing}" "$PROFILE" \
		"${INSTALLED_VERSION:-none}" "$INSTALL_DIR" "$action" "$gate" "$setup" "$(brew_plan)" "${removed:-none}" "$STALE_DAYS"
}

target_directory() {
	local folder
	folder="$(cargo metadata --no-deps --format-version 1 2>/dev/null | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')" || true
	printf '%s\n' "${folder:-${CARGO_TARGET_DIR:-$REPO/target}}"
}

install_this_checkout() {
	local built
	local -a flags=() gate_flags=()
	[[ -z "${CARGO_BUILD_TARGET:-}" ]] || die "CARGO_BUILD_TARGET is set, so the binary would not land where this script looks; unset it for a native install"
	prune_build_data
	require_install_directory "$INSTALL_DIR"
	if [[ $RUN_GATE -eq 1 ]]; then
		INSTALL_STAGE="gate"
		[[ $FULL_CLEAN -eq 1 || $KEEP_BUILD -eq 0 ]] || gate_flags+=(--keep-build)
		"$BASH" "$REPO/scripts/tasks/verify.sh" "${gate_flags[@]}" || die "the verification gate failed, so $INSTALL_DIR/$INSTALL_PROGRAM was left as it was"
	fi
	INSTALL_STAGE="build"
	[[ "$BUILD_RUST" != *"rustup installs first"* ]] || rustup toolchain install >&2 ||
		die "rustup could not install the Rust version that rust-toolchain.toml names, so $INSTALL_DIR/$INSTALL_PROGRAM was left as it was; check the network, then run this again"
	[[ "$PROFILE" == debug ]] || flags+=(--release)
	say INFO "building the $PROFILE profile"
	cargo build "${flags[@]}" --locked --color=never -p ownpg || die "the build failed, so $INSTALL_DIR/$INSTALL_PROGRAM was left as it was; fix what cargo reports above, then run this again"
	built="$(target_directory)/$PROFILE/$INSTALL_PROGRAM"
	INSTALL_STAGE="install"
	install_binary "$built" "$INSTALL_DIR"
}

install_the_release() {
	[[ $RUN_GATE -eq 0 ]] || say WARNING "nothing is built, so --gate does not run"
	INSTALL_STAGE="download"
	RELEASE_FOLDER="$(mktemp -d "${DEVKIT_TMP:-${TMPDIR:-/tmp}}/ownpg-release.XXXXXX")" || die "could not make a temporary folder"
	install_released_file "$REPO" "$INSTALL_DIR" "$RELEASE_FOLDER"
}

other_copies() {
	local candidate
	for candidate in /usr/local/bin /opt/homebrew/bin "${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin"; do
		if [[ -e "$candidate/$INSTALL_PROGRAM" && ! "$candidate/$INSTALL_PROGRAM" -ef "$INSTALL_DIR/$INSTALL_PROGRAM" ]]; then
			printf '%s\n' "$candidate/$INSTALL_PROGRAM"
		fi
	done
}

remove_other_copies() {
	local copy cargo_bin="${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin"
	case "$(brew_plan)" in
	keep) say INFO "keeping the Homebrew ownpg formula" ;;
	remove)
		say INFO "removing the Homebrew ownpg formula"
		REMOVED_FOLDERS+=("$(brew --prefix)/bin")
		with_timeout 300 brew uninstall ownpg || say WARNING "Homebrew could not remove its ownpg formula; run: brew uninstall ownpg"
		hash -r
		;;
	esac
	while IFS= read -r copy; do
		[[ -n "$copy" ]] || continue
		if [[ $INSTALL_DIR_EXPLICIT -eq 1 ]]; then
			say INFO "left $copy alone, because this install went into a chosen directory"
		elif [[ -L "$copy" && "$(readlink "$copy")" == *node_modules* ]]; then
			say WARNING "left $copy alone, because npm owns it; remove it with: npm uninstall -g @devops-infinity/ownpg"
		elif [[ "$copy" == "$cargo_bin/"* ]] && command -v cargo >/dev/null 2>&1 && cargo uninstall ownpg >/dev/null 2>&1; then
			REMOVED_FOLDERS+=("${copy%/*}")
			say INFO "removed the cargo-installed copy $copy"
		elif [[ $HAS_BREW_FORMULA -eq 1 && "$copy" != "$cargo_bin/"* ]]; then
			say INFO "left $copy alone, because Homebrew owns it"
		elif rm -f -- "$copy" 2>/dev/null; then
			REMOVED_FOLDERS+=("${copy%/*}")
			say INFO "removed $copy"
		else
			say WARNING "could not remove $copy"
		fi
	done <<<"$(other_copies)"
}

list_servers_of_every_copy() {
	local folder none="no running server uses an old" elsewhere=""
	for folder in "${REMOVED_FOLDERS[@]}"; do
		elsewhere+="$(list_old_servers "$folder" 2>&1 | grep -vF "$none" || true)"
	done
	if [[ ${#REMOVED_FOLDERS[@]} -gt 0 ]]; then
		say HINT "an AI client whose entry names ownpg in ${REMOVED_FOLDERS[*]} has to name $INSTALL_DIR/$INSTALL_PROGRAM now"
	fi
	if [[ -z "$elsewhere" ]]; then
		list_old_servers "$INSTALL_DIR"
		return 0
	fi
	printf '%s\n' "$elsewhere" >&2
	list_old_servers "$INSTALL_DIR" 2>&1 | grep -vF "$none" >&2 || true
}

install_agent_skill() {
	local binary="$INSTALL_DIR/$INSTALL_PROGRAM" state
	state="$("$binary" skill auto-install status --format json 2>/dev/null || true)"
	if [[ "$state" =~ \"auto_install\":[[:space:]]*\"off\" ]]; then
		say INFO "the agent skill was left alone, because ownpg skill auto-install is off"
		return 0
	fi
	"$binary" skill install --to auto >&2 ||
		say WARNING "ownpg is installed, but the agent skill was not installed for every AI tool; fix what is listed above, then run: $(printf '%q' "$binary") skill install --to auto"
}

install_shell_help() {
	local old_folder
	write_shell_help "$INSTALL_DIR/$INSTALL_PROGRAM" || {
		say WARNING "ownpg is installed, but its shell completions and manual page are not complete; run: scripts/setup.sh -- --binary $(printf '%q' "$INSTALL_DIR/$INSTALL_PROGRAM")"
		return 0
	}
	old_folder="$(data_home)/ownpg"
	rm -f -- "$old_folder/man/ownpg.1" "$old_folder/completions/ownpg.bash" "$old_folder/completions/_ownpg" "$old_folder/completions/ownpg.fish"
	rmdir -- "$old_folder/man" "$old_folder/completions" 2>/dev/null || true
}

main() {
	detect_machine
	[[ "$MACHINE_SYSTEM" != windows ]] || INSTALL_PROGRAM="ownpg.exe"
	if [[ $PRUNE_ONLY -eq 1 && $CHECK_ONLY -eq 0 ]]; then
		INSTALL_STAGE="prune"
		prune_build_data
		return 0
	fi
	find_build_problem "$REPO" cargo cc libclang
	detect_brew_formula
	if [[ -n "$BUILD_PROBLEM" && "$MACHINE_SYSTEM" == windows ]]; then
		die "this machine is $MACHINE_NAME, and $BUILD_PROBLEM; install the released OwnPG with: npm install -g @devops-infinity/ownpg, or in PowerShell with: irm $RELEASES_URL/latest/download/ownpg-installer.ps1 | iex"
	fi
	if [[ -n "$BUILD_PROBLEM" && "$PROFILE" == debug ]]; then
		die "this machine is $MACHINE_NAME, and $BUILD_PROBLEM; --debug needs a build, and no release holds a debug file"
	fi
	[[ $PRUNE_ONLY -eq 1 ]] || plan_install "$REPO" "$INSTALL_DIR"
	if [[ $CHECK_ONLY -eq 1 ]]; then
		report_plan
		return 0
	fi
	if [[ "$INSTALL_METHOD" == build ]]; then
		install_this_checkout
	else
		install_the_release
	fi
	INSTALL_STAGE="other copies"
	remove_other_copies
	if [[ $RUN_SETUP -eq 1 ]]; then
		INSTALL_STAGE="agent skill"
		install_agent_skill
		INSTALL_STAGE="shell help"
		install_shell_help
	else
		say INFO "--skip-setup was given, so the agent skill, the shell completions, and the manual page were left out"
	fi
	INSTALL_STAGE=""
	warn_unless_first_on_path "$INSTALL_DIR"
	list_servers_of_every_copy
	say SUCCESS "the install finished"
}

main

#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/setup.sh" "$@"
shopt -s inherit_errexit
log_line() { say "$@"; }
INSTALL_PROGRAM="ownpg"
source "$REPO/scripts/tasks/install-lib.sh"

BINARY="${HOME:+$HOME/.local/bin/ownpg}"
CHECK_ONLY=0
INSTALL_TOOLS=0
MISSING=0

usage() {
	cat <<'USAGE'
Usage: scripts/setup.sh -- [options]
Prepare this machine to build, verify, and run OwnPG from a checkout. Every
step is safe to run again.
  git hooks        point git at .githooks, so a commit is scanned and a push runs
                   the gate
  shell help       write the manual page and the bash, zsh, and fish completions
                   where the shells look for them, as scripts/install.sh does
  tools            report every command the gate needs, with the install line for
                   each one that is missing, and the optional ones
Options:
  --binary <path>   the installed ownpg (default ~/.local/bin/ownpg)
  --check           report the tools and the shell help, change nothing
  --install-tools   install the missing tools with Homebrew or cargo
  -h, --help        show this
USAGE
}

usage_error() {
	usage >&2
	say FAILED "$1"
	exit 2
}

while [[ $# -gt 0 ]]; do
	case "$1" in
	--binary)
		[[ $# -ge 2 ]] || usage_error "--binary needs a path"
		BINARY="$2"
		shift 2
		;;
	--check)
		CHECK_ONLY=1
		shift
		;;
	--install-tools)
		INSTALL_TOOLS=1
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

tool_install_line() {
	case "$1" in
	cargo) printf '%s' "install Rust from https://rustup.rs or: brew install rustup" ;;
	rustfmt | clippy) printf '%s' "rustup component add $1" ;;
	shellcheck | shfmt | gitleaks | python3 | jq) printf '%s' "brew install $1" ;;
	bats) printf '%s' "brew install bats-core" ;;
	cargo-nextest | cargo-machete | cargo-audit | cargo-deny | cargo-llvm-cov | cargo-about)
		printf '%s' "cargo install --locked $1"
		;;
	*) printf '%s' "install $1" ;;
	esac
}

tool_present() {
	case "$1" in
	rustfmt) cargo fmt --version >/dev/null 2>&1 ;;
	clippy) cargo clippy --version >/dev/null 2>&1 ;;
	*) command -v "$1" >/dev/null 2>&1 ;;
	esac
}

TOOLS=(cargo rustfmt clippy shellcheck shfmt bats gitleaks python3 jq cargo-machete cargo-audit cargo-deny)
OPTIONAL_TOOLS=(cargo-nextest cargo-llvm-cov)
RELEASE_TOOLS=(cargo-about)

report_tools() {
	local tool msrv
	MISSING=0
	for tool in "${TOOLS[@]}"; do
		if tool_present "$tool"; then
			say SUCCESS "$tool"
		else
			say WARNING "$tool is missing; $(tool_install_line "$tool")"
			MISSING=$((MISSING + 1))
		fi
	done
	msrv="$(declared_rust_version "$REPO/Cargo.toml")"
	if [[ -n "$(installed_toolchain "$msrv")" ]]; then
		say SUCCESS "Rust $msrv, the declared minimum"
	else
		say WARNING "Rust $msrv, the declared minimum, is missing; rustup toolchain install $msrv --profile minimal"
		MISSING=$((MISSING + 1))
	fi
	for tool in "${OPTIONAL_TOOLS[@]}"; do
		if tool_present "$tool"; then
			say SUCCESS "$tool (optional)"
		else
			say INFO "$tool is missing and the gate falls back without it; $(tool_install_line "$tool")"
		fi
	done
	for tool in "${RELEASE_TOOLS[@]}"; do
		if tool_present "$tool"; then
			say SUCCESS "$tool (release only)"
		else
			say INFO "$tool is missing and is needed only to cut a release; $(tool_install_line "$tool")"
		fi
	done
}

install_tools() {
	local tool
	for tool in "${TOOLS[@]}" "${OPTIONAL_TOOLS[@]}"; do
		tool_present "$tool" && continue
		case "$tool" in
		cargo | rustfmt | clippy)
			say WARNING "$tool cannot be installed by this script; $(tool_install_line "$tool")"
			;;
		bats)
			if command -v brew >/dev/null 2>&1; then
				brew install bats-core || say WARNING "$(tool_install_line bats)"
			else
				say WARNING "$(tool_install_line bats)"
			fi
			;;
		shellcheck | shfmt | gitleaks | python3 | jq)
			if command -v brew >/dev/null 2>&1; then
				brew install "$tool" || say WARNING "$(tool_install_line "$tool")"
			else
				say WARNING "$(tool_install_line "$tool")"
			fi
			;;
		*)
			cargo install --locked "$tool" || say WARNING "$(tool_install_line "$tool")"
			;;
		esac
	done
}

shell_help() {
	if [[ ! -x "$BINARY" ]]; then
		say INFO "the shell completions and the manual page come with scripts/install.sh"
		return 0
	fi
	trap discard_staged_file EXIT
	write_shell_help "$BINARY" || die "the shell completions and the manual page are not complete; fix what is listed above, then run this again"
}

if [[ -n "$BINARY" && ! -x "$BINARY" && "$CHECK_ONLY" -eq 0 ]]; then
	say WARNING "$BINARY is not installed; run scripts/install.sh, or pass --binary"
fi
report_tools
if [[ "$CHECK_ONLY" -eq 1 ]]; then
	[[ "$MISSING" -eq 0 ]] || die "$MISSING tool(s) are missing"
	say SUCCESS "every tool the gate needs is present"
	exit 0
fi
if [[ "$INSTALL_TOOLS" -eq 1 ]]; then
	install_tools
	report_tools
fi
"$REPO/scripts/tasks/install-hooks.sh"
shell_help
if [[ -n "$BINARY" && -x "$BINARY" ]]; then
	warn_unless_first_on_path "$(dirname -- "$BINARY")"
fi
if [[ "$MISSING" -gt 0 ]]; then
	say WARNING "$MISSING tool(s) of the gate are missing, so a push stops at the gate; run: scripts/setup.sh -- --install-tools"
else
	say SUCCESS "machine ready"
fi

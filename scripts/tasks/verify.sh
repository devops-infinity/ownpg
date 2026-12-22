#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
cd "$REPO"

source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/verify.sh" "$@"
shopt -s inherit_errexit

SHELL_FILES=(scripts/tasks/*.sh .githooks/pre-commit .githooks/pre-push)
LOG="$(mktemp)"
STEP="startup"

on_signal() {
	say FAILED "interrupted during: $STEP"
	rm -f "$LOG"
	trap - "$1"
	kill -s "$1" "$$"
}
trap 'on_signal INT' INT
trap 'on_signal TERM' TERM
trap 'rm -f "$LOG"' EXIT

run_check() {
	STEP=$1
	local hint=$2
	shift 2
	if ! "$@" >"$LOG" 2>&1; then
		say FAILED "$STEP"
		tail -n 40 "$LOG" >&2
		die "$hint"
	fi
}

bash -n "${SHELL_FILES[@]}" || die "a shell script has a syntax error"
say SUCCESS "syntax"

command -v cargo >/dev/null 2>&1 || die "cargo is not on PATH"
for tool in shellcheck shfmt bats gitleaks python3 jq; do
	command -v "$tool" >/dev/null 2>&1 && continue
	case "$tool" in
	bats) die "bats is not installed; install it with: brew install bats-core" ;;
	gitleaks) die "gitleaks is not installed; install it with: brew install gitleaks" ;;
	python3) die "python3 is not installed; install it with: brew install python3" ;;
	jq) die "jq is not installed; install it with: brew install jq" ;;
	*) die "$tool is not installed; install it with: brew install $tool" ;;
	esac
done
LIVE_TESTS=1
live_tests_enabled || LIVE_TESTS=0

say INFO "running the verification gate"
run_check "formatting" "formatting is not clean; run: cargo fmt --all" \
	cargo fmt --all -- --check
say SUCCESS "formatting"
run_check "check" "the check failed; run: cargo check --workspace --all-targets --all-features" \
	cargo check --workspace --all-targets --all-features --locked --color=never
say SUCCESS "check"
run_check "lint" "clippy found problems; run: cargo clippy --workspace --all-targets --all-features -- -D warnings" \
	cargo clippy --workspace --all-targets --all-features --locked --color=never -- -D warnings
say SUCCESS "lint"
if command -v cargo-nextest >/dev/null 2>&1; then
	run_check "tests" "tests failed; run: cargo nextest run --workspace --all-features" \
		cargo nextest run --workspace --all-features --locked --no-tests=warn --color=never
else
	run_check "tests" "tests failed; run: cargo test --workspace --all-features" \
		cargo test --workspace --all-features --locked
fi
test_summary_lines "$LOG"
say SUCCESS "tests"
if [[ $LIVE_TESTS -eq 0 ]]; then
	say WARNING "OWNPG_SKIP_LIVE_TESTS=1, so the live database tests were skipped"
fi
run_check "doc tests" "doc tests failed; run: cargo test --workspace --all-features --doc" \
	cargo test --workspace --all-features --locked --doc
say SUCCESS "doc tests"
MSRV_TOOLCHAIN="$(rustup toolchain list 2>/dev/null | sed -n 's/^\(1\.89[^[:space:]]*\).*/\1/p' | head -1)"
if [[ -n "$MSRV_TOOLCHAIN" ]]; then
	run_check "msrv" "the declared minimum Rust version does not build; fix the code or raise rust-version" \
		rustup run "$MSRV_TOOLCHAIN" cargo check --workspace --all-targets --all-features --locked --color=never
	say SUCCESS "msrv"
else
	say WARNING "Rust 1.89 is not installed, so the MSRV check was skipped"
fi
run_check "docs" "the docs do not build; run: RUSTDOCFLAGS=\"-D warnings\" cargo doc --workspace --all-features --no-deps" \
	env RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
say SUCCESS "docs"
for tool in cargo-audit cargo-deny cargo-machete; do
	command -v "$tool" >/dev/null 2>&1 ||
		die "$tool is not installed; install it with: cargo install --locked $tool"
done
run_check "advisories" "cargo audit found an advisory; run: cargo audit --deny warnings" \
	cargo audit --deny warnings --ignore RUSTSEC-2026-0370 --ignore RUSTSEC-2026-0371 --ignore RUSTSEC-2026-0372
say SUCCESS "advisories"
STEP="dependency policy"
DENY_CODE=0
cargo deny check >"$LOG" 2>&1 || DENY_CODE=$?
if [[ $DENY_CODE -ne 0 ]]; then
	tail -n 40 "$LOG" >&2
	DENY_FAILED_CHECKS=""
	((DENY_CODE & 1)) && DENY_FAILED_CHECKS="$DENY_FAILED_CHECKS advisories"
	((DENY_CODE & 2)) && DENY_FAILED_CHECKS="$DENY_FAILED_CHECKS bans"
	((DENY_CODE & 4)) && DENY_FAILED_CHECKS="$DENY_FAILED_CHECKS licenses"
	((DENY_CODE & 8)) && DENY_FAILED_CHECKS="$DENY_FAILED_CHECKS sources"
	die "cargo deny found a policy violation in:${DENY_FAILED_CHECKS:- an unrecognized check (exit $DENY_CODE)}; run: cargo deny check"
fi
say SUCCESS "dependency policy"
run_check "suppression dates" "a deny.toml suppression is past its recheck date" \
	python3 scripts/tasks/check-suppressions.py
say SUCCESS "suppression dates"
run_check "no unused dependency" "cargo machete found an unused dependency; run: cargo machete" \
	cargo machete
say SUCCESS "no unused dependency"

read_workspace_version() {
	awk '
		/^\[/ { section = $0 }
		section == "[workspace.package]" && /^version[[:space:]]*=/ {
			if (match($0, /"[^"]*"/)) {
				print substr($0, RSTART + 1, RLENGTH - 2)
				exit
			}
		}
	' Cargo.toml
}
STEP="manifest versions"
WORKSPACE_VERSION="$(read_workspace_version)"
[[ -n "$WORKSPACE_VERSION" ]] || die "no version in [workspace.package] of Cargo.toml"
json_versions_match mcpb/manifest.json "$WORKSPACE_VERSION" '.version' ||
	die "mcpb/manifest.json does not carry $WORKSPACE_VERSION; set its version to $WORKSPACE_VERSION by hand, because scripts/release.sh prepare needs a passing gate"
json_versions_match server.json "$WORKSPACE_VERSION" '.version' '.packages[] | select(.registryType == "cargo") | .version' ||
	die "server.json does not carry $WORKSPACE_VERSION; set its versions to $WORKSPACE_VERSION by hand, because scripts/release.sh prepare needs a passing gate"
say SUCCESS "manifest versions"

run_check "shell scripts" "shellcheck found a problem; run: shellcheck -x -P . ${SHELL_FILES[*]}" \
	shellcheck -x -P . "${SHELL_FILES[@]}"
run_check "shell scripts" "shfmt found unformatted shell; run: shfmt -w ${SHELL_FILES[*]}" \
	shfmt -d "${SHELL_FILES[@]}"
say SUCCESS "shell scripts"

run_check "shell script tests" "the bats suite failed; run: bats scripts/tests/toolset.bats" \
	bats scripts/tests/toolset.bats
say SUCCESS "shell script tests"

hits=$(git ls-files -z -- crates scripts ':(top,glob)*.md' ':(exclude)**/LICENSE-*' |
	xargs -0 grep -niIE 'legacy|backward.compat|inspired by|based on|ported from|fork of' 2>/dev/null |
	grep -v '^scripts/tasks/verify\.sh:' |
	grep -v -i 'with_legacy_session_mode' || true)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "banned wording found"
fi
say SUCCESS "no banned wording"

if [[ -f "$HOME/.claude/rules/banned-words-checked.md" ]]; then
	banned_terms=$(awk '/MACHINE-CHECKED LIST BEGIN/,/MACHINE-CHECKED LIST END/' "$HOME/.claude/rules/banned-words-checked.md" |
		sed -n 's/^- \([^(]*\) (.*)$/\1/p' | sed 's/[[:space:]]*$//')
	[[ -n "$banned_terms" ]] || die "no terms were read from \$HOME/.claude/rules/banned-words-checked.md; its list markers changed"
	hits=$(git ls-files -z -- ':(top,glob)*.md' |
		xargs -0 grep -nwiIF -f <(printf '%s\n' "$banned_terms") 2>/dev/null || true)
	if [[ -n "$hits" ]]; then
		printf '%s\n' "$hits"
		die "AI-footprint wording found in a markdown file; see \$HOME/.claude/rules/banned-words-checked.md"
	fi
	say SUCCESS "no AI-footprint wording"
else
	say WARNING "\$HOME/.claude/rules/banned-words-checked.md is not present, so AI-footprint wording was not checked"
fi

em_dash="$(printf '\342\200\224')"
hits=$(git ls-files -z -- crates scripts ':(top,glob)*.md' | xargs -0 grep -lI -- "$em_dash" 2>/dev/null || true)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "an em dash was found"
fi
say SUCCESS "no em dash"

hits=$(git ls-files -z -- ':(top,glob)*.md' | xargs -0 grep -nE '^\s*\|.*\|\s*$' 2>/dev/null || true)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "a markdown table was found"
fi
say SUCCESS "no markdown table"

hits=$(git ls-files -z -- '*.rs' | rust_comment_lines)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "a code comment was found in Rust source"
fi
hits=$(git ls-files -z -- 'scripts/tasks/*.sh' '.githooks/*' '*.toml' '*.yml' '*.yaml' ':(glob).github/**/*.yml' Dockerfile |
	hash_comment_lines)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "a code comment was found in a shell, TOML, YAML, or Docker file"
fi
say SUCCESS "no code comment"

run_check "secret scan" "a credential pattern is in the tree" \
	gitleaks detect --source . --no-git --redact --exit-code 1 --config .gitleaks.toml
say SUCCESS "secret scan"
run_check "secret scan (history)" "a credential pattern is in the commit history" \
	gitleaks git --redact --exit-code 1 --config .gitleaks.toml
say SUCCESS "secret scan (history)"

if command -v cargo-llvm-cov >/dev/null 2>&1; then
	if [[ $LIVE_TESTS -eq 1 ]]; then
		run_check "coverage" "line coverage is below the 80 percent floor; add a test for the changed code" \
			cargo llvm-cov --workspace --all-features --locked --fail-under-lines 80 --summary-only
		say SUCCESS "coverage"
	else
		run_check "coverage" "the coverage run failed" \
			cargo llvm-cov --workspace --all-features --locked --summary-only
		say WARNING "the live tests were skipped, so the 80 percent floor was reported, not enforced; run the gate with OWNPG_TEST_DSN set to enforce it"
	fi
else
	say WARNING "cargo-llvm-cov is not installed, so the coverage floor was skipped"
fi

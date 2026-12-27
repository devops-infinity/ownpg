#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
cd "$REPO"

source "$REPO/scripts/tasks/lib.sh"
source "$REPO/scripts/tasks/release-build-env.sh"
require_bash 4.4 "$REPO/scripts/tasks/verify.sh" "$@"
shopt -s inherit_errexit

KEEP_BUILD=0
case "${1:-}" in
"") ;;
--keep-build) KEEP_BUILD=1 ;;
*) die "unknown option: $1; scripts/tasks/verify.sh takes only --keep-build" ;;
esac

SHELL_FILES=(scripts/tasks/*.sh .githooks/pre-commit .githooks/pre-push)
LOG="$(mktemp)"
STEP="startup"

on_signal() {
	say FAILED "interrupted during: $STEP"
	rm -f "$LOG"
	clean_build_data "$REPO" --coverage-only
	trap - "$1" EXIT
	kill -s "$1" "$$"
}
on_exit() {
	local code="$1"
	rm -f "$LOG"
	if [[ $code -eq 0 && $KEEP_BUILD -eq 0 ]]; then
		clean_build_data "$REPO"
	else
		clean_build_data "$REPO" --coverage-only
	fi
}
trap 'on_signal INT' INT
trap 'on_signal TERM' TERM
trap 'on_exit "$?"' EXIT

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

run_unless_passed() {
	local name=$1 step=$2 hint=$3
	shift 3
	run_check "$step" "$hint" python3 "$REPO/scripts/tasks/gate_cache.py" --name "$name" "$@"
	say INFO "$(sed -n 's/^\[INFO\] //p' "$LOG" | head -n 1)"
}

NOT_READ_BY_RUST='^(?:scripts|\.githooks|\.github|\.claude)/|^[^/]+\.md$'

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

[[ $KEEP_BUILD -eq 1 ]] || clean_build_data "$REPO"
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
OTHER_SYSTEMS_KEY=(--exclude "$NOT_READ_BY_RUST" --env RUSTFLAGS --key-command "rustc -V" --key-command "cargo clippy -V")
WINDOWS_TARGET=x86_64-pc-windows-msvc
if command -v cargo-xwin >/dev/null 2>&1 && target_installed "$WINDOWS_TARGET"; then
	run_unless_passed windows "lint for Windows" "clippy found problems in the Windows build; the log above names them" \
		"${OTHER_SYSTEMS_KEY[@]}" --key-command "cargo xwin --version" -- \
		env CFLAGS="$(c_flags_for "$WINDOWS_TARGET")" XWIN_CROSS_COMPILER="$(xwin_compiler_for "$WINDOWS_TARGET")" \
		cargo xwin clippy --workspace --all-targets --all-features --locked --color=never --target "$WINDOWS_TARGET" -- -D warnings
	say SUCCESS "lint for Windows"
else
	say WARNING "the Windows build was not checked; install it with: cargo install --locked cargo-xwin, then: rustup target add $WINDOWS_TARGET"
fi
MACOS_TARGET=aarch64-apple-darwin
if [[ "$(uname -s)" == Darwin ]]; then
	say INFO "this machine is a Mac, so the lint above covers macOS"
elif command -v cargo-zigbuild >/dev/null 2>&1 && command -v zig >/dev/null 2>&1 && target_installed "$MACOS_TARGET"; then
	run_unless_passed macos "lint for macOS" "clippy found problems in the macOS build; the log above names them" \
		"${OTHER_SYSTEMS_KEY[@]}" --key-command "zig version" -- \
		cargo-zigbuild clippy --workspace --all-targets --all-features --locked --color=never --target "$MACOS_TARGET" -- -D warnings
	say SUCCESS "lint for macOS"
else
	say WARNING "the macOS build was not checked; install it with: brew install zig && cargo install --locked cargo-zigbuild, then: rustup target add $MACOS_TARGET"
fi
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
run_unless_passed doctest "doc tests" "doc tests failed; run: cargo test --workspace --all-features --doc" \
	--exclude "$NOT_READ_BY_RUST" --env RUSTFLAGS --env RUSTDOCFLAGS --key-command "rustc -V" -- \
	cargo test --workspace --all-features --locked --doc
say SUCCESS "doc tests"
STEP="msrv"
MSRV="$(declared_rust_version Cargo.toml)"
[[ -n "$MSRV" ]] || die "no rust-version in [workspace.package] of Cargo.toml"
MSRV_TOOLCHAIN="$(installed_toolchain "$MSRV")"
[[ -n "$MSRV_TOOLCHAIN" ]] ||
	die "Rust $MSRV, the declared minimum, is not installed; run: rustup toolchain install $MSRV --profile minimal"
run_check "msrv" "the declared minimum Rust version $MSRV does not build; fix the code or raise rust-version" \
	rustup run "$MSRV_TOOLCHAIN" cargo check --workspace --all-targets --all-features --locked --color=never
say SUCCESS "msrv"
run_check "docs" "the docs do not build; run: RUSTDOCFLAGS=\"-D warnings\" cargo doc --workspace --all-features --no-deps" \
	env RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
say SUCCESS "docs"
for tool in cargo-audit cargo-deny cargo-machete; do
	command -v "$tool" >/dev/null 2>&1 ||
		die "$tool is not installed; install it with: cargo install --locked $tool"
done
mapfile -t ADVISORY_IGNORES < <(advisory_ignores)
run_check "advisories" "cargo audit found an advisory; run: cargo audit --deny warnings ${ADVISORY_IGNORES[*]}" \
	cargo audit --deny warnings "${ADVISORY_IGNORES[@]}"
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
run_check "minimum versions" "Cargo.toml allows an older dependency than the one that was tested" \
	python3 scripts/tasks/check-minimum-versions.py
say SUCCESS "minimum versions"
run_check "no unused dependency" "cargo machete found an unused dependency; run: cargo machete" \
	cargo machete
say SUCCESS "no unused dependency"

STEP="manifest versions"
WORKSPACE_VERSION="$(workspace_version Cargo.toml)"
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

run_check "shell script tests" "the bats suite failed; run: bats scripts/tests" \
	bats scripts/tests
say SUCCESS "shell script tests"

hits=$(project_files crates scripts ':(top,glob)*.md' ':(exclude)**/LICENSE-*' |
	xargs -0 grep -niIE 'legacy|backward.compat|inspired by|based on|ported from|fork of' 2>/dev/null |
	grep -v '^scripts/tasks/verify\.sh:' |
	grep -v -i 'with_legacy_session_mode' || true)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "banned wording found"
fi
say SUCCESS "no banned wording"

word_checker="$HOME/.claude/scripts/check_banned_words.py"
if [[ -f "$word_checker" ]]; then
	mapfile -d '' -t markdown_files < <(project_files ':(top,glob)*.md')
	run_check "AI-footprint wording" "AI-footprint wording found in a markdown file; run: python3 \$HOME/.claude/scripts/check_banned_words.py ${markdown_files[*]}" \
		check_banned_words "$word_checker" "${markdown_files[@]}"
	say SUCCESS "no AI-footprint wording"
else
	say WARNING "\$HOME/.claude/scripts/check_banned_words.py is not present, so AI-footprint wording was not checked"
fi

em_dash="$(printf '\342\200\224')"
hits=$(project_files crates scripts ':(top,glob)*.md' | xargs -0 grep -lI -- "$em_dash" 2>/dev/null || true)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "an em dash was found"
fi
say SUCCESS "no em dash"

hits=$(project_files ':(top,glob)*.md' | xargs -0 grep -nE '^\s*\|.*\|\s*$' 2>/dev/null || true)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "a markdown table was found"
fi
say SUCCESS "no markdown table"

hits=$(orphaned_snapshots)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "a snapshot file belongs to no test; remove it, or correct the name in the test"
fi
say SUCCESS "no orphaned snapshot"

hits=$(project_files '*.rs' | rust_comment_lines)
if [[ -n "$hits" ]]; then
	printf '%s\n' "$hits"
	die "a code comment was found in Rust source"
fi
hits=$(project_files 'scripts/tasks/*.sh' '.githooks/*' '*.toml' '*.yml' '*.yaml' ':(glob).github/**/*.yml' Dockerfile |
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
	COVERAGE_KEY=(--exclude "$NOT_READ_BY_RUST" --max-age-days 1 --env RUSTFLAGS --env OWNPG_TEST_DSN --env OWNPG_TEST_PG_BINDIR
		--key-command "rustc -V" --key-command "cargo llvm-cov --version" --key-command "pg_dump --version || true")
	if [[ $LIVE_TESTS -eq 1 ]]; then
		run_unless_passed coverage "coverage" "a test failed in the coverage run, as the log above names, or line coverage is below the 80 percent floor" \
			"${COVERAGE_KEY[@]}" -- \
			cargo llvm-cov --workspace --all-features --locked --fail-under-lines 80 --summary-only
		say SUCCESS "coverage"
	else
		run_unless_passed coverage "coverage" "the coverage run failed" \
			"${COVERAGE_KEY[@]}" -- \
			cargo llvm-cov --workspace --all-features --locked --summary-only
		say WARNING "the live tests were skipped, so the 80 percent floor was reported, not enforced; run the gate with OWNPG_TEST_DSN set to enforce it"
	fi
else
	say WARNING "cargo-llvm-cov is not installed, so the coverage floor was skipped"
fi

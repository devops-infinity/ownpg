#!/usr/bin/env bats

bats_require_minimum_version 1.5.0

setup() {
	unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_PREFIX DEVKIT_ROOT DEVKIT_TMP DEVKIT_VERB DEVKIT_YES DEVKIT_STRICT DEVKIT_APPROVED DEVKIT_APPROVAL_ID GATE_FRESH VERIFY_FRESH NO_COLOR CLICOLOR_FORCE COLUMNS
	unset OWNPG_ALLOW_PARTIAL OWNPG_SKIP_TAP OWNPG_SKIP_NPM OWNPG_SKIP_CONTAINER OWNPG_HOMEBREW_TAP OWNPG_CODESIGN_IDENTITY OWNPG_NOTARY_PROFILE OWNPG_MINISIGN_KEY OWNPG_MINISIGN_PUB OWNPG_WINDOWS_SIGN_CERT OWNPG_WINDOWS_SIGN_PASS OWNPG_REHEARSE_DATABASE OWNPG_REHEARSE_USER OWNPG_INSTALL_DIR OWNPG_STALE_DAYS
	export TERM=dumb
	REPO_ROOT="$(cd -- "$BATS_TEST_DIRNAME/../.." && pwd)"
	TEST_REPO="$BATS_TEST_TMPDIR/repo"
	mkdir -p "$TEST_REPO/scripts/tasks" "$TEST_REPO/.githooks"
	cp "$REPO_ROOT/scripts/tasks/lib.sh" "$TEST_REPO/scripts/tasks/lib.sh"
	cp "$REPO_ROOT/scripts/tasks/install-hooks.sh" "$TEST_REPO/scripts/tasks/install-hooks.sh"
	cp "$REPO_ROOT/.githooks/pre-commit" "$TEST_REPO/.githooks/pre-commit"
	cp "$REPO_ROOT/.githooks/pre-push" "$TEST_REPO/.githooks/pre-push"
	chmod +x "$TEST_REPO/scripts/tasks/install-hooks.sh" "$TEST_REPO/.githooks/pre-commit" "$TEST_REPO/.githooks/pre-push"
	cd "$TEST_REPO" || exit
	git init -q
	git config user.email "test@example.com"
	git config user.name "test"
	TIMESTAMP='[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z'
}

@test "every test works in its own scratch repository, even under a git hook that exports GIT_DIR" {
	[ "$(git rev-parse --absolute-git-dir)" = "$(pwd -P)/.git" ]
	[ "$(git rev-parse --show-toplevel)" = "$(pwd -P)" ]
}

@test "lib.sh say() writes a UTC timestamp, the level, and the message to stderr, not stdout" {
	run --separate-stderr bash -c 'source scripts/tasks/lib.sh; say SUCCESS "hello"'
	[ "$status" -eq 0 ]
	[ -z "$output" ]
	[[ "$stderr" =~ ^${TIMESTAMP}\ \[SUCCESS\]\ hello$ ]]
}

@test "lib.sh die() prints a timestamped FAILED line to stderr and exits 1" {
	run --separate-stderr bash -c 'source scripts/tasks/lib.sh; die "went wrong"'
	[ "$status" -eq 1 ]
	[[ "$stderr" =~ ^${TIMESTAMP}\ \[FAILED\]\ went\ wrong$ ]]
}

@test "lib.sh say() starts the line with the tag inside a kit step, so the kit reads warnings, hints, and resume commands" {
	run --separate-stderr env DEVKIT_VERB=verify bash -c 'source scripts/tasks/lib.sh; say WARNING "the live tests were skipped"'
	[ "$status" -eq 0 ]
	[ "$stderr" = "[WARNING] the live tests were skipped" ]
}

@test "check_banned_words fails on a hit, on an empty word list, and without a file, and passes on clean text" {
	printf '%s\n' 'import os, sys' 'if sys.argv[1:] == ["--list"]:' '    print(os.environ.get("TERMS", ""), end="")' '    sys.exit(0)' 'found = [name for name in sys.argv[1:] if os.environ["TERMS"] in open(name).read()]' 'print(*found)' 'sys.exit(1 if found else 0)' >checker.py
	printf 'plain text\n' >clean.md
	printf 'a zebra of text\n' >hit.md
	check=(bash -c 'set -Eeuo pipefail; source scripts/tasks/lib.sh; check_banned_words "$@"' check checker.py)
	TERMS=zebra run "${check[@]}" clean.md
	[ "$status" -eq 0 ]
	TERMS=zebra run "${check[@]}" clean.md hit.md
	[ "$status" -eq 1 ]
	[[ "$output" == *"hit.md"* ]]
	TERMS="" run "${check[@]}" clean.md
	[ "$status" -eq 1 ]
	[[ "$output" == *"no banned term came back from checker.py --list"* ]]
	TERMS=zebra run "${check[@]}"
	[ "$status" -eq 1 ]
	[[ "$output" == *"no file was named"* ]]
}

@test "the gate prints a test summary that the count pattern of the kit reads" {
	printf '   Compiling ownpg\n     Summary [  12.345s] 1204 tests run: 1204 passed (3 slow), 2 skipped\n' >nextest.log
	printf 'running 2 tests\ntest result: ok. 31 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\ntest result: ok. 4 passed; 0 failed\n' >cargo.log
	run bash -c 'source scripts/tasks/lib.sh; test_summary_lines nextest.log; test_summary_lines cargo.log'
	[ "$status" -eq 0 ]
	[ "${#lines[@]}" -eq 3 ]
	printf '%s\n' "$output" >summary.txt
	run python3 -c 'import re, sys, tomllib; pattern = tomllib.load(open(sys.argv[1], "rb"))["verify"][0]["count"]; print(sum(int(found.group(1)) for line in open(sys.argv[2]) if (found := re.search(pattern, line))))' "$REPO_ROOT/scripts/devkit.toml" summary.txt
	[ "$status" -eq 0 ]
	[ "$output" = "1239" ]
	printf 'error: nothing ran\n' >empty.log
	run bash -c 'set -Eeuo pipefail; source scripts/tasks/lib.sh; test_summary_lines empty.log'
	[ "$status" -eq 0 ]
	[ -z "$output" ]
}

@test "version_at_least accepts equal and newer versions and rejects older ones" {
	run bash -c 'source scripts/tasks/lib.sh; version_at_least 1.8.2 1.8.2 && version_at_least 8.22.0 8.7.1 && version_at_least 5.3 4.4 && version_at_least 1.10 1.9.9'
	[ "$status" -eq 0 ]
	run bash -c 'source scripts/tasks/lib.sh; version_at_least 8.7.1 8.22.0'
	[ "$status" -eq 1 ]
	run bash -c 'source scripts/tasks/lib.sh; version_at_least 1.7 1.8.2'
	[ "$status" -eq 1 ]
	run bash -c 'source scripts/tasks/lib.sh; version_at_least 1.8.x 1.8.2'
	[ "$status" -eq 1 ]
}

@test "require_bash passes on this bash and names the floor when bash is too old" {
	run bash -c 'source scripts/tasks/lib.sh; require_bash 4.4'
	[ "$status" -eq 0 ]
	run --separate-stderr bash -c 'source scripts/tasks/lib.sh; require_bash 99.0'
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"bash 99.0 or newer is required"* ]]
	run --separate-stderr bash -c 'source scripts/tasks/lib.sh; require_bash 99.0 /dev/null'
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"brew install bash"* ]]
}

@test "require_bash hands an old bash over to a newer one when one is installed" {
	/bin/bash -c '[[ ${BASH_VERSINFO[0]} -lt 4 ]]' || skip "/bin/bash is already new enough"
	local newer="" candidate
	for candidate in /opt/homebrew/bin/bash /usr/local/bin/bash; do
		if [[ -x "$candidate" ]]; then
			newer="$candidate"
			break
		fi
	done
	[[ -n "$newer" ]] || skip "no newer bash is installed"
	local script="$BATS_TEST_TMPDIR/probe.sh"
	printf '%s\n' '#!/bin/bash' 'source "$1/scripts/tasks/lib.sh"' 'require_bash 4.4 "$0" "$@"' 'printf "%s.%s\n" "${BASH_VERSINFO[0]}" "${BASH_VERSINFO[1]}"' >"$script"
	run /bin/bash "$script" "$PWD"
	[ "$status" -eq 0 ]
	[[ "$output" =~ ^([5-9]|4\.[4-9]) ]]
}

@test "live_tests_enabled succeeds when OWNPG_TEST_DSN is set" {
	run env OWNPG_TEST_DSN="postgresql://tester@127.0.0.1:5432/postgres" bash -c 'source scripts/tasks/lib.sh; live_tests_enabled'
	[ "$status" -eq 0 ]
}

@test "live_tests_enabled refuses to run without OWNPG_TEST_DSN" {
	run --separate-stderr env -u OWNPG_TEST_DSN -u OWNPG_SKIP_LIVE_TESTS bash -c 'source scripts/tasks/lib.sh; live_tests_enabled; echo "continued"'
	[ "$status" -eq 1 ]
	[ -z "$output" ]
	[[ "$stderr" == *"OWNPG_TEST_DSN is not set"* ]]
	[[ "$stderr" == *"OWNPG_SKIP_LIVE_TESTS=1"* ]]
}

@test "live_tests_enabled treats a blank OWNPG_TEST_DSN as unset" {
	run --separate-stderr env -u OWNPG_SKIP_LIVE_TESTS OWNPG_TEST_DSN="   " bash -c 'source scripts/tasks/lib.sh; live_tests_enabled; echo "continued"'
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"OWNPG_TEST_DSN is not set"* ]]
}

@test "live_tests_enabled reports a skip without stopping when OWNPG_SKIP_LIVE_TESTS=1" {
	run env -u OWNPG_TEST_DSN OWNPG_SKIP_LIVE_TESTS=1 bash -c 'source scripts/tasks/lib.sh; live_tests_enabled || echo "skipped"'
	[ "$status" -eq 0 ]
	[ "$output" = "skipped" ]
}

@test "install.sh --prune-only drops old build folders and keeps the rehearsed release files" {
	cp "$REPO_ROOT"/scripts/tasks/{install,install-lib}.sh "$REPO_ROOT/scripts/tasks/clean-build-data.py" scripts/tasks/
	touch Cargo.toml
	mkdir -p target/distrib target/abandoned
	touch -t 202001010000 target/distrib/sha256.sum target/abandoned/file
	run env -u CARGO_TARGET_DIR HOME="$BATS_TEST_TMPDIR" bash scripts/tasks/install.sh --prune-only --keep-build
	[ "$status" -eq 0 ]
	[[ "$output" == *"leaving target/ alone"* ]]
	[ -e target/abandoned ]
	run env -u CARGO_TARGET_DIR HOME="$BATS_TEST_TMPDIR" bash scripts/tasks/install.sh --prune-only
	[ "$status" -eq 0 ]
	[[ "$output" == *"cleaned target/: old builds"* ]]
	[ -f target/distrib/sha256.sum ]
	[ ! -e target/abandoned ]
	run env -u CARGO_TARGET_DIR HOME="$BATS_TEST_TMPDIR" bash scripts/tasks/install.sh --prune-only --full-clean
	[ "$status" -eq 0 ]
	[ -z "$(ls -A target)" ]
}

@test "a gate that fails removes the raw coverage files and keeps the builds" {
	cp "$REPO_ROOT"/scripts/tasks/{verify,release-build-env}.sh "$REPO_ROOT/scripts/tasks/clean-build-data.py" scripts/tasks/
	touch Cargo.toml
	mkdir -p target/llvm-cov-target target/abandoned
	touch target/llvm-cov-target/ownpg-1.profraw
	touch -t 202001010000 target/abandoned/file
	printf 'if\n' >scripts/tasks/broken.sh
	run env -u CARGO_TARGET_DIR bash scripts/tasks/verify.sh
	[ "$status" -ne 0 ]
	[ ! -e target/llvm-cov-target/ownpg-1.profraw ]
	[ -e target/abandoned/file ]
	run bash scripts/tasks/verify.sh --nope
	[ "$status" -eq 1 ]
	[[ "$output" == *"unknown option: --nope"* ]]
}

@test "the gate skips a step only after a pass on the same files, and GATE_FRESH=1 runs it again" {
	local runs="$BATS_TEST_TMPDIR/runs"
	cp "$REPO_ROOT/scripts/tasks/gate_cache.py" scripts/tasks/
	printf 'one\n' >input.txt
	printf 'one\n' >notes.md
	step=(python3 scripts/tasks/gate_cache.py --name demo --exclude '^[^/]+\.md$' -- sh -c 'echo ran >>"$0"; [ ! -e broken ]' "$runs")
	"${step[@]}"
	"${step[@]}"
	printf 'two\n' >notes.md
	"${step[@]}"
	[ "$(grep -c ran "$runs")" -eq 1 ]
	printf 'two\n' >input.txt
	"${step[@]}"
	[ "$(grep -c ran "$runs")" -eq 2 ]
	GATE_FRESH=1 "${step[@]}"
	[ "$(grep -c ran "$runs")" -eq 3 ]
	touch broken
	run "${step[@]}"
	[ "$status" -eq 1 ]
	run "${step[@]}"
	[ "$status" -eq 1 ]
	[ "$(grep -c ran "$runs")" -eq 5 ]
}

install_sandbox() {
	local tool
	cp "$REPO_ROOT"/scripts/tasks/{install,setup,install-lib}.sh "$REPO_ROOT/scripts/tasks/fetch-release.py" scripts/tasks/
	cp "$REPO_ROOT/Cargo.toml" "$REPO_ROOT/rust-toolchain.toml" .
	export HOME="$BATS_TEST_TMPDIR/home" CARGO_HOME="$BATS_TEST_TMPDIR/home/.cargo" CALLS="$BATS_TEST_TMPDIR/calls" SHELL=/bin/bash
	unset XDG_DATA_HOME XDG_CONFIG_HOME CARGO_TARGET_DIR CARGO_BUILD_TARGET CARGO_INSTALL_ROOT LIBCLANG_PATH PROCESSOR_IDENTIFIER
	MACHINE="$BATS_TEST_TMPDIR/machine"
	mkdir -p "$HOME" "$MACHINE"
	: >"$CALLS"
	for tool in awk bash cat chmod cmp cp cut date dirname du env find git grep head jq ln mkdir mktemp mv python3 rm rmdir sed sleep sort tail tr; do
		ln -s "$(type -aP "$tool" | grep -v '/devkit-guard/' | head -1)" "$MACHINE/$tool"
	done
	stub uname 'case "$1" in -m) echo "${CPU:-x86_64}" ;; *) echo "${SYSTEM:-Linux}" ;; esac'
	stub sysctl 'echo "${TRANSLATED:-0}"'
	stub ldd 'echo "${LDD:-ldd (Ubuntu GLIBC 2.43-2ubuntu2.8) 2.43}"'
	stub pgrep 'exit 1'
	stub cc 'exit 0'
	mkdir -p "$MACHINE/llvm/clang/21/include"
	touch "$MACHINE/llvm/libclang.so" "$MACHINE/llvm/clang/21/include/stdbool.h"
	stub llvm-config 'echo "${0%/*}/llvm"'
	stub xcode-select 'exit 0'
	stub rustc 'printf "host: %s\nrelease: 1.100.1\n" "${HOST:-x86_64-unknown-linux-gnu}"'
	stub cargo 'echo "cargo $*" >>"$CALLS"
case "$1" in
metadata) printf "{\"target_directory\":\"%s\"}\n" "$PWD/target" ;;
build)
	[ -z "${BUILD_FAILS:-}" ] || exit 101
	mkdir -p target/release
	cp "$PROGRAM" target/release/ownpg
	;;
esac'
	PROGRAM="$BATS_TEST_TMPDIR/program"
	export PROGRAM
	program 5.0.0 "$PROGRAM"
}

stub() {
	printf '#!/bin/sh\n%s\n' "$2" >"$MACHINE/$1"
	chmod +x "$MACHINE/$1"
}

program() {
	local answer="echo 'OwnPG $1 (commit abc)'"
	mkdir -p "$(dirname -- "$2")"
	cat >"$2" <<STUB
#!/bin/sh
case "\$1 \$2" in
"--version ") ${3:-$answer} ;;
"skill auto-install") printf '{\n  "auto_install": "%s"\n}\n' "\${SKILL:-on}" ;;
*) echo "ownpg \$*" >>"\$CALLS"; echo "help for \$*" ;;
esac
STUB
	chmod +x "$2"
}

install_run() {
	PATH="$MACHINE" run "$BASH" scripts/tasks/install.sh "$@"
}

@test "install.sh builds this checkout, installs it, and adds the skill, the completions, and the manual page" {
	install_sandbox
	local version
	version="$(bash -c 'source scripts/tasks/lib.sh; workspace_version Cargo.toml')"
	[ -n "$version" ]
	program "$version" "$PROGRAM"
	mkdir -p "$HOME/.local/share/ownpg/man" "$HOME/.local/share/ownpg/completions"
	touch "$HOME/.local/share/ownpg/man/ownpg.1" "$HOME/.local/share/ownpg/completions/_ownpg" "$HOME/.local/share/ownpg/audit"
	install_run
	[ "$status" -eq 0 ]
	[[ "$output" == *"this machine is Linux on x86_64 with glibc 2.43, with Rust 1.100.1; building ownpg $version from this checkout and installing it in $HOME/.local/bin"* ]]
	[ "$("$HOME/.local/bin/ownpg" --version)" = "OwnPG $version (commit abc)" ]
	grep -qx 'cargo build --release --locked --color=never -p ownpg' "$CALLS"
	grep -qx 'ownpg skill install --to auto' "$CALLS"
	[ "$(cat "$HOME/.local/share/man/man1/ownpg.1")" = "help for man" ]
	[ "$(cat "$HOME/.local/share/bash-completion/completions/ownpg")" = "help for completions bash" ]
	[ ! -e "$HOME/.local/share/ownpg/man" ]
	[ ! -e "$HOME/.local/share/ownpg/completions" ]
	[ -e "$HOME/.local/share/ownpg/audit" ]
	[[ "$output" == *"$HOME/.local/bin is not on PATH; add this line to $HOME/.bashrc: export PATH=\"$HOME/.local/bin:\$PATH\""* ]]
	[[ "$output" == *"no running server uses an old ownpg"* ]]
	install_run
	[ "$status" -eq 0 ]
	[[ "$output" == *"in place of the same version"* ]]
	[[ "$output" == *"is already at $HOME/.local/bin/ownpg, so that file was left as it is"* ]]
}

@test "install.sh lists the other copies it removes, removes them, and names the new path for client entries" {
	install_sandbox
	local other="$CARGO_HOME/bin/ownpg"
	program 4.0.0 "$other"
	install_run --check
	[ "$status" -eq 0 ]
	[[ "$output" == *"other_copies_removed: "*"$other"* ]]
	[ -e "$other" ]
	install_run --skip-setup --dir "$HOME/chosen"
	[ "$status" -eq 0 ]
	[ -e "$other" ]
	stub cargo 'case "$1" in
metadata) printf "{\"target_directory\":\"%s\"}\n" "$PWD/target" ;;
build) mkdir -p target/release && cp "$PROGRAM" target/release/ownpg ;;
uninstall) exit 101 ;;
esac'
	install_run --skip-setup
	[ "$status" -eq 0 ]
	[ ! -e "$other" ]
	[[ "$output" == *"an AI client whose entry names ownpg in ${other%/*} has to name $HOME/.local/bin/ownpg now"* ]]
}

@test "install.sh leaves a running server alone and names it with the way to load the new program" {
	install_sandbox
	local folder="$HOME/.local/bin" tool server is_alive=0
	for tool in ps readlink; do
		ln -s "$(type -aP "$tool" | head -1)" "$MACHINE/$tool"
	done
	mkdir -p "$folder"
	cp "$BASH" "$folder/ownpg"
	printf 'while :; do sleep 0.1; done\n' >"$folder/serve"
	(cd "$folder" && exec "$folder/ownpg" serve) >/dev/null 2>&1 3>&- &
	server=$!
	sleep 0.5
	stub pgrep "case \"\$*\" in *ownpg) echo $server ;; *) exit 1 ;; esac"
	install_run --skip-setup
	kill -0 "$server" && is_alive=1
	kill -9 "$server"
	[ "$status" -eq 0 ]
	[ "$is_alive" -eq 1 ]
	[ "$("$folder/ownpg" --version)" = "OwnPG 5.0.0 (commit abc)" ]
	[[ "$output" == *"process $server still serves with the old ownpg "*", over stdio, since 20"*"; it was not stopped"* ]]
	[[ "$output" == *"each open session loads the new ownpg with /mcp, or by starting a new session"* ]]
}

@test "install.sh names what it finds on each system and what it will do, and --dry-run changes nothing" {
	install_sandbox
	local machine
	while IFS='|' read -r SYSTEM CPU TRANSLATED LDD HOST machine; do
		export SYSTEM CPU TRANSLATED LDD HOST
		install_run --dry-run
		[ "$status" -eq 0 ] || { echo "$machine: $output" && return 1; }
		[[ "$output" == *"this machine is $machine, with Rust 1.100.1; building"* ]] || { echo "$machine: $output" && return 1; }
		[[ "$output" == *"action: build and install"* ]]
	done <<'MACHINES'
Linux|aarch64|0|ldd (GNU libc) 2.36|aarch64-unknown-linux-gnu|Linux on arm64 with glibc 2.36
Linux|x86_64|0|musl libc (x86_64)|x86_64-alpine-linux-musl|Linux on x86_64 with musl
Darwin|arm64|0||aarch64-apple-darwin|macOS on arm64
Darwin|x86_64|0||x86_64-apple-darwin|macOS on x86_64
Darwin|x86_64|1||aarch64-apple-darwin|macOS on arm64 (this shell runs under Rosetta)
MINGW64_NT-10.0|x86_64|0||x86_64-pc-windows-msvc|Windows on x86_64
MACHINES
	[ ! -e "$HOME/.local" ]
	[ ! -e target ]
	run ! grep -q '^cargo build' "$CALLS"
}

@test "install.sh on Windows without Rust names the command that installs OwnPG there" {
	install_sandbox
	rm "$MACHINE/cargo"
	SYSTEM=MINGW64_NT-10.0 install_run
	[ "$status" -eq 1 ]
	[[ "$output" == *"this machine is Windows on x86_64, and it has no Rust toolchain; install the released OwnPG with: npm install -g @devops-infinity/ownpg"* ]]
}

@test "install.sh takes the released file when this machine cannot build, and says a step back in the same line" {
	install_sandbox
	cat >scripts/tasks/fetch-release.py <<'FETCH'
import os, shutil, sys
words = sys.argv[1:]
value = lambda name: words[words.index(name) + 1]
print(" ".join(words), file=open(os.environ["CALLS"], "a"))
if words[0] == "find":
    print("5.0.0", value("--target"))
else:
    target = os.path.join(value("--folder"), "ownpg")
    shutil.copy(os.environ["PROGRAM"], target)
    print(target)
FETCH
	program 6.0.0 "$HOME/.local/bin/ownpg"
	rm "$MACHINE/cc"
	install_run --skip-setup
	[ "$status" -eq 0 ]
	[[ "$output" == *"[PLAN] this machine is Linux on x86_64 with glibc 2.43, and it lacks what the build needs: a C compiler; installing the released ownpg 5.0.0 for x86_64-unknown-linux-gnu in $HOME/.local/bin, in place of 6.0.0, which is newer, so this is a step back"* ]]
	[ "$("$HOME/.local/bin/ownpg" --version)" = "OwnPG 5.0.0 (commit abc)" ]
	grep -q '^find --releases https://github.com/devops-infinity/ownpg-releases/releases --program ownpg --version .* --glibc 2.43 --target x86_64-unknown-linux-gnu --target x86_64-unknown-linux-musl$' "$CALLS"
	grep -q "^get .* --target x86_64-unknown-linux-gnu --public-key $TEST_REPO/minisign.pub --folder " "$CALLS"
	run ! grep -q '^cargo build' "$CALLS"
	rm "$MACHINE/cargo"
	SYSTEM=Darwin CPU=x86_64 TRANSLATED=1 install_run --check
	[ "$status" -eq 0 ]
	[[ "$output" == *"it has no Rust toolchain; installing the released ownpg 5.0.0 for aarch64-apple-darwin"* ]]
	[[ "$output" == *"action: download and install 5.0.0 for aarch64-apple-darwin"* ]]
	install_run --debug
	[ "$status" -eq 1 ]
	[[ "$output" == *"--debug needs a build"* ]]
}

@test "install.sh keeps the old program when the build fails or the new one does not start" {
	install_sandbox
	program 4.0.0 "$HOME/.local/bin/ownpg"
	BUILD_FAILS=1 install_run
	[ "$status" -eq 1 ]
	[[ "$output" == *"the build failed, so $HOME/.local/bin/ownpg was left as it was"* ]]
	program 5.0.0 "$PROGRAM" 'exit 3'
	install_run
	[ "$status" -eq 1 ]
	[[ "$output" == *"the new binary does not run, so $HOME/.local/bin/ownpg was left as it was"* ]]
	program 5.0.0 "$PROGRAM" 'case "$0" in *.new.*) echo OwnPG 5.0.0 ;; *) exit 1 ;; esac'
	install_run
	[ "$status" -eq 1 ]
	[[ "$output" == *"so the old one is back"* ]]
	[ "$("$HOME/.local/bin/ownpg" --version)" = "OwnPG 4.0.0 (commit abc)" ]
	[ "$(ls -A "$HOME/.local/bin")" = "ownpg" ]
}

@test "install.sh leaves the skill alone when auto-install is off, and other copies when a folder was chosen" {
	install_sandbox
	program 1.0.0 "$CARGO_HOME/bin/ownpg"
	SKILL=off install_run --dir "$BATS_TEST_TMPDIR/chosen"
	[ "$status" -eq 0 ]
	[[ "$output" == *"left $CARGO_HOME/bin/ownpg alone"* ]]
	[ -e "$CARGO_HOME/bin/ownpg" ]
	run ! grep -q '^ownpg skill install' "$CALLS"
	stub brew 'case "$1" in list) exit 0 ;; --prefix) echo /none ;; *) echo "brew $*" >>"$CALLS" ;; esac'
	install_run --keep-brew
	[[ "$output" == *"keeping the Homebrew ownpg formula"* ]]
	install_run
	[ "$status" -eq 0 ]
	grep -qx 'brew uninstall ownpg' "$CALLS"
	grep -qx 'cargo uninstall ownpg' "$CALLS"
}

@test "install.sh runs the gate only with --gate" {
	install_sandbox
	printf '#!/bin/sh\necho gate >>"$CALLS"\n' >scripts/tasks/verify.sh
	install_run --skip-gate
	run ! grep -qx gate "$CALLS"
	install_run --gate
	[ "$status" -eq 0 ]
	grep -qx gate "$CALLS"
}

@test "install.sh names the command that finishes a stopped install and keeps the old program" {
	install_sandbox
	program 4.0.0 "$HOME/.local/bin/ownpg"
	stub cargo 'case "$1" in metadata) ;; *) kill -TERM "$PPID" ;; esac'
	install_run --skip-setup
	[ "$status" -eq 143 ]
	[[ "$output" == *"interrupted during: build; to finish the install, run: $TEST_REPO/scripts/install.sh -- --skip-setup"* ]]
	[ "$("$HOME/.local/bin/ownpg" --version)" = "OwnPG 4.0.0 (commit abc)" ]
}

@test "isolate_home moves HOME and keeps the machine's rustup and cargo folders" {
	run bash -c 'source scripts/tasks/lib.sh; export HOME=/machine/home; unset RUSTUP_HOME CARGO_HOME; isolate_home /scratch/home; printf "%s\n%s\n%s\n" "$HOME" "$RUSTUP_HOME" "$CARGO_HOME"'
	[ "$status" -eq 0 ]
	[ "${lines[0]}" = "/scratch/home" ]
	[ "${lines[1]}" = "/machine/home/.rustup" ]
	[ "${lines[2]}" = "/machine/home/.cargo" ]
}

@test "isolate_home keeps rustup and cargo folders that are already set" {
	run bash -c 'source scripts/tasks/lib.sh; export HOME=/machine/home RUSTUP_HOME=/opt/rust CARGO_HOME=/opt/cargo; isolate_home /scratch/home; printf "%s\n%s\n" "$RUSTUP_HOME" "$CARGO_HOME"'
	[ "$status" -eq 0 ]
	[ "${lines[0]}" = "/opt/rust" ]
	[ "${lines[1]}" = "/opt/cargo" ]
}

@test "install-hooks.sh points core.hooksPath at .githooks and makes the hooks executable" {
	chmod -x .githooks/pre-commit .githooks/pre-push
	printf '#!/usr/bin/env bash\n' >scripts/verify.sh
	chmod +x scripts/verify.sh
	run scripts/tasks/install-hooks.sh
	[ "$status" -eq 0 ]
	run git config --get core.hooksPath
	[ "$output" = ".githooks" ]
	[ -x .githooks/pre-commit ]
	[ -x .githooks/pre-push ]
}

@test "pre-commit allows a commit with no secret" {
	if ! command -v gitleaks >/dev/null 2>&1; then
		skip "gitleaks is not installed"
	fi
	echo "hello world" >clean.txt
	git add clean.txt
	run git -c core.hooksPath=.githooks commit -m "clean"
	[ "$status" -eq 0 ]
}

@test "pre-commit blocks a commit containing an obvious secret" {
	if ! command -v gitleaks >/dev/null 2>&1; then
		skip "gitleaks is not installed"
	fi
	generated_suffix="$(head -c 4096 /dev/urandom | LC_ALL=C tr -dc 'A-Z2-7' | cut -c1-16)"
	[ "${#generated_suffix}" -eq 16 ]
	printf 'AWS_ACCESS_KEY_ID=AKIA%s\n' "$generated_suffix" >secret.txt
	git add secret.txt
	run git -c core.hooksPath=.githooks commit -m "secret"
	[ "$status" -ne 0 ]
}

@test "pre-push refuses to run when scripts/verify.sh is missing" {
	run .githooks/pre-push
	[ "$status" -eq 1 ]
	[[ "$output" == *"scripts/verify.sh is missing or not executable"* ]]
}

@test "pre-push passes on the exit code of scripts/verify.sh" {
	printf '#!/usr/bin/env bash\nexit 7\n' >scripts/verify.sh
	chmod +x scripts/verify.sh
	run .githooks/pre-push
	[ "$status" -eq 7 ]
}

@test "pre-push skips the gate only for a clean tree that already passed it" {
	printf '#!/usr/bin/env bash\nexit 7\n' >scripts/verify.sh
	chmod +x scripts/verify.sh
	git add -A
	git commit -qm "a tree"
	mkdir -p .git/devkit
	printf '{"tree": "%s"}' "$(git rev-parse 'HEAD^{tree}')" >.git/devkit/verify-passed.json
	run --separate-stderr .githooks/pre-push
	[ "$status" -eq 0 ]
	[[ "$stderr" == *"already passed on this exact tree"* ]]
	printf 'changed\n' >edited.txt
	run .githooks/pre-push
	[ "$status" -eq 7 ]
}

@test "the smoke test passes against a server that does not see the sample folder, and fails on another refusal" {
	cp "$REPO_ROOT/scripts/tasks/smoke.sh" scripts/tasks/smoke.sh
	mkdir -p "$BATS_TEST_TMPDIR/stubs"
	cat >"$BATS_TEST_TMPDIR/stubs/curl" <<'STUB'
#!/usr/bin/env bash
case "$*" in
*"/mcp "*)
	[[ "$*" == *initialize* ]] && echo '{"result": {"serverInfo": {"version": "1"}}}' || echo '{"result": {"tools": [{}]}}'
	;;
*/v1/tools) echo '{"tool_count": 2, "tools": [{"name": "pg_health"}, {"name": "pg_migration_status"}]}' ;;
*/openapi.json) echo '{"openapi": "3.1.0", "paths": {"/v1/tools/pg_health": {}}}' ;;
*/capabilities) echo '{"name": "ownpg"}' ;;
*/skill) echo '# OwnPG' ;;
*/metrics) echo '{"calls": 1}' ;;
*/prometheus) printf '# TYPE ownpg_calls_total counter\nownpg_calls_total 1\n' ;;
*/pg_migration_status) printf '{"code": "argument.invalid", "detail": "%s"}\n' "$REFUSAL" ;;
*/pg_health) echo '{"name": "pg_health", "structuredContent": {}}' ;;
esac
STUB
	chmod +x "$BATS_TEST_TMPDIR/stubs/curl"
	export PATH="$BATS_TEST_TMPDIR/stubs:$PATH"
	REFUSAL="an absolute path to an existing directory of .sql files is required" run bash scripts/tasks/smoke.sh http://db.example.com:8765
	[ "$status" -eq 0 ]
	[[ "$output" == *"does not see the sample folder"* ]]
	REFUSAL="something else" run bash scripts/tasks/smoke.sh http://db.example.com:8765
	[ "$status" -ne 0 ]
}

@test "pre-push exits 0 and reports success when scripts/verify.sh passes" {
	printf '#!/usr/bin/env bash\nexit 0\n' >scripts/verify.sh
	chmod +x scripts/verify.sh
	run --separate-stderr .githooks/pre-push
	[ "$status" -eq 0 ]
	[[ "$stderr" == *"pre-push checks passed"* ]]
}

@test "verify.sh's Rust comment detector catches a leading comment" {
	printf '// a leading comment\n' >sample.rs
	run bash -c 'source scripts/tasks/lib.sh; printf "sample.rs\0" | rust_comment_lines'
	[ "$output" = "sample.rs:1:// a leading comment" ]
}

@test "the text checks of verify.sh see a new file before git tracks it, and no ignored one" {
	git init -q .
	printf 'ignored.rs\n' >.gitignore
	printf 'let x = 1;\n' >tracked.rs
	git add tracked.rs
	printf '// a comment\n' | tee new.rs >ignored.rs
	run bash -c "source scripts/tasks/lib.sh; project_files '*.rs' | tr '\\0' '\\n' | sort"
	[ "$status" -eq 0 ]
	[ "$output" = "$(printf 'new.rs\ntracked.rs')" ]
	run bash -c "source scripts/tasks/lib.sh; project_files '*.rs' | rust_comment_lines"
	[ "$output" = "new.rs:1:// a comment" ]
}

@test "verify.sh's Rust comment detector catches a trailing comment" {
	printf 'let x = 5; // trailing comment\n' >sample.rs
	run bash -c 'source scripts/tasks/lib.sh; printf "sample.rs\0" | rust_comment_lines'
	[ "$output" = "sample.rs:1:let x = 5; // trailing comment" ]
}

@test "verify.sh's Rust comment detector catches a block comment" {
	printf 'let x = 5;\n/* a block comment */\nlet y = 6; /* trailing block */\n' >sample.rs
	run bash -c 'source scripts/tasks/lib.sh; printf "sample.rs\0" | rust_comment_lines'
	[ "${lines[0]}" = "sample.rs:2:/* a block comment */" ]
	[ "${lines[1]}" = "sample.rs:3:let y = 6; /* trailing block */" ]
	[ "${#lines[@]}" -eq 2 ]
}

@test "verify.sh's Rust comment detector does not flag a URL or a glob in a string literal" {
	printf 'let url = "https://example.com";\nlet glob = "/*";\n' >sample.rs
	run bash -c 'source scripts/tasks/lib.sh; printf "sample.rs\0" | rust_comment_lines'
	[ "$status" -eq 0 ]
	[ -z "$output" ]
}

@test "verify.sh's hash comment detector flags a comment line and skips the shebang" {
	printf '#!/usr/bin/env bash\necho hi\n  # an indented comment\nx=1\n' >sample.sh
	printf '# a first-line comment\nkey = 1\n' >sample.toml
	run bash -c 'source scripts/tasks/lib.sh; printf "sample.sh\0sample.toml\0" | hash_comment_lines'
	[ "${lines[0]}" = "sample.sh:3:  # an indented comment" ]
	[ "${lines[1]}" = "sample.toml:1:# a first-line comment" ]
	[ "${#lines[@]}" -eq 2 ]
}

@test "verify.sh's hash comment detector skips a tracked file that is gone from the working tree" {
	printf 'key = 1\n' >sample.toml
	run bash -c 'source scripts/tasks/lib.sh; printf "gone.toml\0sample.toml\0" | hash_comment_lines'
	[ "$status" -eq 0 ]
	[ -z "$output" ]
}

copy_release_tasks() {
	cp "$REPO_ROOT"/scripts/tasks/release*.sh "$TEST_REPO/scripts/tasks/"
}

@test "release.sh --resume needs the exact version it finishes" {
	copy_release_tasks
	run --separate-stderr scripts/tasks/release.sh --resume --patch
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"this step needs the exact version: --version X.Y.Z"* ]]
	run --separate-stderr scripts/tasks/release.sh --resume
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"say which release"* ]]
	run --separate-stderr scripts/tasks/release.sh --resume --dry-run --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"unknown option: --dry-run"* ]]
}

@test "release.sh documents --resume in its usage text" {
	copy_release_tasks
	run scripts/tasks/release.sh --help
	[ "$status" -eq 0 ]
	[[ "$output" == *"scripts/release.sh resume --dry-run -- --version X.Y.Z"* ]]
	[[ "$output" == *"--resume "* ]]
}

release_without_terminal() {
	local task="$1"
	shift
	copy_release_tasks
	mkdir -p "$TEST_REPO/stubs"
	printf '#!/usr/bin/env bash\nprintf "%%s\\n" "$*" >>"%s/cargo-calls"\n' "$TEST_REPO" >"$TEST_REPO/stubs/cargo"
	chmod +x "$TEST_REPO/stubs/cargo"
	CARGO_REGISTRY_TOKEN=unused PATH="$TEST_REPO/stubs:$PATH" python3 -c 'import subprocess, sys; sys.exit(subprocess.run(sys.argv[1:], stdin=subprocess.DEVNULL, start_new_session=True).returncode)' \
		"scripts/tasks/$task" "$@"
}

@test "the checksum list names every file a release sends, once, and fails on a changed one" {
	mkdir files
	printf 'archive' >files/a.tar.gz
	printf 'bundle' >files/b.mcpb
	printf 'x' >files/a.tar.gz.sha256
	printf '{}' >files/target-dist-manifest.json
	(cd files && shasum -a 256 -b a.tar.gz >sha256.sum)
	run bash "$REPO_ROOT/scripts/tasks/complete-checksums.sh" files
	[ "$status" -eq 0 ]
	run bash "$REPO_ROOT/scripts/tasks/complete-checksums.sh" files
	[ "$status" -eq 0 ]
	[ "$(sed 's/.*[ *]//' files/sha256.sum | tr '\n' ' ')" = "a.tar.gz b.mcpb " ]
	printf 'changed' >files/b.mcpb
	run bash "$REPO_ROOT/scripts/tasks/complete-checksums.sh" files
	[ "$status" -ne 0 ]
}

@test "the gate reads the minimum Rust version and the accepted advisories from the project files" {
	printf '[package]\nrust-version = "1.0"\n\n[workspace.package]\nrust-version = "1.89"\n' >Cargo.toml
	printf '[advisories]\nignore = [\n  { id = "RUSTSEC-2026-0001", reason = "RUSTSEC-2020-9999" },\n]\n[licenses]\nallow = []\n' >deny.toml
	mkdir stubs
	printf '#!/bin/sh\necho "stable-x (default)"\necho "1.890.0-x"\necho "1.89.0-x"\n' >stubs/rustup
	chmod +x stubs/rustup
	PATH="$PWD/stubs:$PATH" run bash -c 'source scripts/tasks/lib.sh; declared_rust_version Cargo.toml; installed_toolchain 1.89; installed_toolchain 1.90; advisory_ignores'
	[ "$status" -eq 0 ]
	[ "${lines[*]}" = "1.89 1.89.0-x --ignore RUSTSEC-2026-0001" ]
}

@test "an empty list of accepted advisories gives the audit no exception and no error" {
	printf '[advisories]\nignore = []\n[licenses]\nallow = [\n  "MIT",\n]\n' >deny.toml
	run bash -c 'set -Eeuo pipefail; trap "echo trapped" ERR; source '"$REPO_ROOT"'/scripts/tasks/lib.sh; mapfile -t found < <(advisory_ignores); echo "${#found[@]}"'
	[ "$status" -eq 0 ]
	[ "$output" = "0" ]
}

@test "a dependency that may be older than the tested one is named" {
	mkdir stubs
	cat >stubs/cargo <<'STUB'
#!/bin/sh
cat <<JSON
{"packages": [
  {"id": "app", "name": "app", "version": "1.0.0", "dependencies": [{"name": "serde", "req": "$WANTED"}]},
  {"id": "serde", "name": "serde", "version": "1.0.230", "dependencies": []}],
 "workspace_members": ["app"],
 "resolve": {"nodes": [{"id": "app", "deps": [{"pkg": "serde"}]}, {"id": "serde", "deps": []}]}}
JSON
STUB
	chmod +x stubs/cargo
	for wanted in '^1.0.0' '^1' '*'; do
		WANTED="$wanted" PATH="$PWD/stubs:$PATH" run python3 "$REPO_ROOT/scripts/tasks/check-minimum-versions.py"
		[ "$status" -eq 1 ]
		[[ "$output" == *"serde $wanted is locked at 1.0.230"* ]]
	done
	WANTED='^1.0.230' PATH="$PWD/stubs:$PATH" run python3 "$REPO_ROOT/scripts/tasks/check-minimum-versions.py"
	[ "$status" -eq 0 ]
}

@test "the help files hold every completion script and a page for each nested command" {
	cat >program <<'STUB'
#!/bin/sh
case "$*" in
"man") printf 'ownpg\\-config(1)\nownpg\\-serve(1)\n' ;;
"man config") printf 'ownpg\\-config\\-set\\-password(1)\n' ;;
*) echo "$*" ;;
esac
STUB
	chmod +x program
	mkdir man
	touch man/ownpg-gone.1
	run python3 "$REPO_ROOT/scripts/tasks/shell-help.py" "$PWD/program" "$PWD"
	[ "$status" -eq 0 ]
	[ "$(ls man | tr '\n' ' ')" = "ownpg-config-set-password.1 ownpg-config.1 ownpg-serve.1 ownpg.1 " ]
	[ "$(cat man/ownpg-config-set-password.1)" = "man config set-password" ]
	[ "$(ls completions | wc -l | tr -d ' ')" = "5" ]
	printf '#!/bin/sh\n' >program
	run python3 "$REPO_ROOT/scripts/tasks/shell-help.py" "$PWD/program" "$PWD"
	[ "$status" -ne 0 ]
	[[ "$output" == *"wrote nothing"* ]]
}

@test "the Homebrew formula gets its help files once, and a formula of another shape is refused" {
	printf '%s\n' '  def install' '    bin.install "ownpg"' '' "    # Homebrew will automatically install these, so we don't need to do that" '  end' >ownpg.rb
	python3 "$REPO_ROOT/scripts/tasks/complete-formula.py" ownpg.rb
	python3 "$REPO_ROOT/scripts/tasks/complete-formula.py" ownpg.rb
	[ "$(grep -c 'man1.install' ownpg.rb)" = "1" ]
	[ "$(grep -c 'completion.install' ownpg.rb)" = "3" ]
	echo 'class Other; end' >other.rb
	run python3 "$REPO_ROOT/scripts/tasks/complete-formula.py" other.rb
	[ "$status" -ne 0 ]
}

@test "the newest glibc that a program asks for is read from its bytes" {
	eval "$(sed -n '/^newest_glibc_in() {$/,/^}$/p' "$REPO_ROOT/scripts/tasks/rehearse-artifacts.sh")"
	printf 'x\0GLIBC_2.9\0GLIBC_2.34\0GLIBC_2.4\0' >program
	run newest_glibc_in program
	[ "$output" = "2.34" ]
}

@test "the gate names a snapshot file that belongs to no test" {
	mkdir -p src/snapshots
	touch src/snapshots/{demo__kept.snap,demo__sized-40.snap,demo__gone.snap}
	printf 'assert_snapshot!("kept", x); assert_snapshot!(format!("sized-{width}"), x);\n' >src/lib.rs
	git add -A
	run bash -c 'source scripts/tasks/lib.sh; orphaned_snapshots'
	[ "$status" -eq 0 ]
	[ "$output" = "src/snapshots/demo__gone.snap" ]
}

@test "each workflow job that runs dist build gets the folders that every archive includes" {
	run python3 - "$REPO_ROOT/.github/workflows/release-platforms.yml" <<'CHECK'
import re, sys
text = open(sys.argv[1]).read().split("\njobs:\n", 1)[1]
jobs = dict(zip(*[iter(re.split(r"^  ([a-z-]+):\n", text, flags=re.M)[1:])] * 2))
builds = [name for name, body in jobs.items() if "dist build" in body]
assert builds == ["build", "publish"], builds
for name in builds:
    before = jobs[name].split("dist build", 1)[0]
    assert re.search(r"download-artifact@\w+\n        with:\n          name: shell-help\n", before), name
    assert "third-party-notices.py" in before, name
CHECK
	[ "$status" -eq 0 ] || { echo "$output" && return 1; }
}

@test "every release step that reaches a registry is manual and remote" {
	run python3 -c 'import sys, tomllib; print(*sorted(step["name"] for step in tomllib.load(open(sys.argv[1], "rb"))["release"] if step.get("effect") == "remote" and step.get("manual")))' "$REPO_ROOT/scripts/devkit.toml"
	[ "$status" -eq 0 ]
	[ "$output" = "cut resume unyank yank" ]
}

@test "the steps that send built files name them, and need a clean tree, a gate pass, and a rehearsal" {
	run python3 -c 'import sys, tomllib; config = tomllib.load(open(sys.argv[1], "rb")); print(*sorted(step["name"] for step in config["release"] if step.get("artifacts") == ["target/distrib/*"] and step.get("clean_tree") and step.get("needs_verify"))); print(*(step["name"] for step in config["rehearse"] if not step.get("manual")))' "$REPO_ROOT/scripts/devkit.toml"
	[ "$status" -eq 0 ]
	[ "${lines[0]}" = "cut resume" ]
	[ "${lines[1]}" = "end-to-end artifacts" ]
}

@test "the local release tasks hold no command that publishes, pushes, or uploads" {
	run grep -nE 'git push|cargo publish|cargo yank|npm publish|gh release (create|upload)|notarytool submit|--push' "$REPO_ROOT"/scripts/tasks/release-lib.sh "$REPO_ROOT"/scripts/tasks/release-prepare.sh "$REPO_ROOT"/scripts/tasks/rehearse-artifacts.sh
	[ "$status" -eq 1 ]
	run grep -nE 'cargo publish|git push|gh release (create|upload)' "$REPO_ROOT/scripts/tasks/release-rehearsal.sh"
	[ "${#lines[@]}" -eq 1 ]
	[[ "$output" == *"cargo publish --dry-run -p"* ]]
}

@test "a release task stops before it touches a registry when no plan was approved" {
	run --separate-stderr release_without_terminal release-yank.sh --yank 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"runs only from an approved plan: scripts/release.sh yank --dry-run -- 1.2.3"* ]]
	run --separate-stderr release_without_terminal release.sh --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"runs only from an approved plan: scripts/release.sh cut --dry-run -- --version 1.2.3"* ]]
	export DEVKIT_YES=1
	run --separate-stderr release_without_terminal release.sh --resume --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"scripts/release.sh resume --dry-run -- --version 1.2.3"* ]]
	[ ! -e cargo-calls ]
}

@test "release-yank.sh runs from an approved plan of the kit with the exact version" {
	export DEVKIT_APPROVED=1
	run --separate-stderr release_without_terminal release-yank.sh --yank 1.2.3
	[ "$status" -eq 0 ]
	[ "$(cat cargo-calls)" = "$(printf 'yank ownpg --version 1.2.3\nyank ownpg-core --version 1.2.3')" ]
	rm cargo-calls
	run --separate-stderr release_without_terminal release-yank.sh --unyank 1.2.3
	[ "$status" -eq 0 ]
	[ "$(cat cargo-calls)" = "$(printf 'yank ownpg-core --version 1.2.3 --undo\nyank ownpg --version 1.2.3 --undo')" ]
}

@test "release.sh gives the resume command with the version and a branch that is not main" {
	copy_release_tasks
	run bash -c 'REPO="$PWD"; source scripts/tasks/lib.sh; source scripts/tasks/release-lib.sh; VERSION=1.2.3; resume_command; BRANCH=hotfix-one; resume_command'
	[ "$status" -eq 0 ]
	[ "${lines[0]}" = "scripts/release.sh resume --dry-run -- --version 1.2.3" ]
	[ "${lines[1]}" = "scripts/release.sh resume --dry-run -- --version 1.2.3 --branch hotfix-one" ]
}

release_with_stubbed_registries() {
	export GIT_CONFIG_GLOBAL=/dev/null DEVKIT_APPROVED=1 CARGO_REGISTRY_TOKEN=unused OWNPG_SKIP_TAP=1 OWNPG_SKIP_CONTAINER=1
	export OWNPG_MINISIGN_KEY="$BATS_TEST_TMPDIR/minisign.key" CALLS="$BATS_TEST_TMPDIR/calls"
	copy_release_tasks
	local stubs="$BATS_TEST_TMPDIR/stubs"
	mkdir -p "$stubs" target/distrib crates/ownpg mcpb
	: >"$OWNPG_MINISIGN_KEY"
	: >"$CALLS"
	printf '#!/usr/bin/env bash\nprintf "cargo %%s\\n" "$*" >>"$CALLS"\n' >"$stubs/cargo"
	cp "$stubs/cargo" "$stubs/cargo-semver-checks"
	cat >"$stubs/curl" <<'STUB'
#!/usr/bin/env bash
[[ "$1" != "--version" ]] || {
	echo "curl 8.20.0"
	exit 0
}
name="${*: -1}"
name="${name##*/}"
while [[ $# -gt 0 ]]; do
	[[ "$1" != "-o" ]] || body="$2"
	shift
done
if grep -qx "cargo publish -p $name --locked --color=never" "$CALLS"; then
	printf '{"versions": [{"num": "1.2.3"}]}' >"$body"
	printf '200'
else
	printf '404'
fi
STUB
	cat >"$stubs/dist" <<'STUB'
#!/usr/bin/env bash
[[ "$1" != "--version" ]] || echo "cargo-dist 0.34.0"
[[ "$1" != "plan" ]] || echo '{"ci": {"github": {"artifacts_matrix": {"include": [{"targets": ["target-one"]}, {"targets": ["target-two"]}]}}}}'
STUB
	cat >"$stubs/gh" <<'STUB'
#!/usr/bin/env bash
case "$1 $2" in
"release view")
	echo "release not found" >&2
	exit 1
	;;
"release create")
	[[ ! -e "$CALLS.gh-is-down" ]] || exit 9
	printf 'gh %s\n' "$*" >>"$CALLS"
	;;
esac
STUB
	printf '#!/usr/bin/env bash\n[[ "$1" != "publish" ]] || printf "npm %%s\\n" "$*" >>"$CALLS"\n' >"$stubs/npm"
	cat >"$stubs/minisign" <<'STUB'
#!/usr/bin/env bash
while [[ $# -gt 0 ]]; do
	[[ "$1" != "-x" ]] || printf 'signature\n' >"$2"
	shift
done
STUB
	printf '#!/usr/bin/env bash\nprintf "install %%s\\n" "$*" >>"$CALLS"\n' >scripts/install.sh
	chmod +x "$stubs"/* scripts/install.sh
	export PATH="$stubs:$PATH"
	printf '[workspace.package]\nversion = "1.2.3"\n\n[workspace.metadata.dist]\ncargo-dist-version = "0.34.0"\n' >Cargo.toml
	printf '# Changelog\n\n## [Unreleased]\n\n## [1.2.3] - 2026-01-02\n\n- One fix.\n\n[1.2.3]: https://example.com/v1.2.3\n' >CHANGELOG.md
	printf '/target\n' >.gitignore
	printf '{"version": "1.2.3"}\n' >target/distrib/server.json
	mkdir -p "$BATS_TEST_TMPDIR/npm/package"
	printf '{"name": "@example/ownpg"}\n' >"$BATS_TEST_TMPDIR/npm/package/package.json"
	tar -czf target/distrib/ownpg-npm-package.tar.gz -C "$BATS_TEST_TMPDIR/npm" package
	touch target/distrib/{sha256.sum,ownpg.rb,target-one-dist-manifest.json,target-two-dist-manifest.json}
	git checkout -q -b main
	git add -A
	git commit -qm "a prepared release"
	git init -q --bare "$BATS_TEST_TMPDIR/remote.git"
	git remote add origin "$BATS_TEST_TMPDIR/remote.git"
	git push -q origin main
}

@test "release.sh publishes the library first, then tags, then sends only the rehearsed files" {
	release_with_stubbed_registries
	run --separate-stderr scripts/tasks/release.sh --version 1.2.3
	[ "$status" -eq 0 ]
	[ "$(grep -n '^cargo publish -p ownpg-core --locked --color=never$' "$CALLS" | cut -d: -f1)" -lt "$(grep -n '^cargo publish -p ownpg --locked --color=never$' "$CALLS" | cut -d: -f1)" ]
	[ "$(git --git-dir="$BATS_TEST_TMPDIR/remote.git" rev-parse 'v1.2.3^{commit}')" = "$(git rev-parse HEAD)" ]
	[ "$(grep -c '^gh release create v1.2.3 ' "$CALLS")" -eq 2 ]
	grep -q '^gh release create .*target/distrib/sha256.sum .*target/release-signature/sha256.sum.minisig --repo devops-infinity/ownpg-releases' "$CALLS"
	run ! grep -q 'dist-manifest' "$CALLS"
	grep -qx 'npm publish target/distrib/ownpg-npm-package.tar.gz --access public' "$CALLS"
	[ "$(git log --oneline | wc -l)" -eq 1 ]
	[ -z "$(git status --porcelain)" ]
}

@test "release.sh gives a resume command after a partial release, and the resume skips what is done" {
	release_with_stubbed_registries
	touch "$CALLS.gh-is-down"
	run --separate-stderr scripts/tasks/release.sh --version 1.2.3
	[ "$status" -ne 0 ]
	[[ "$stderr" == *$'\n[RESUME] scripts/release.sh resume --dry-run -- --version 1.2.3\n'* ]]
	run --separate-stderr scripts/tasks/release.sh --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"already on crates.io"*"scripts/release.sh resume --dry-run -- --version 1.2.3"* ]]
	rm "$CALLS.gh-is-down"
	run --separate-stderr scripts/tasks/release.sh --resume --version 1.2.3
	[ "$status" -eq 0 ]
	[ "$(grep -c '^cargo publish -p ownpg --locked --color=never$' "$CALLS")" -eq 1 ]
	[ "$(grep -c '^gh release create v1.2.3 ' "$CALLS")" -eq 2 ]
}

@test "a resume leaves a release alone that holds more files than this machine built, and fills one that lacks a file" {
	release_with_stubbed_registries
	run --separate-stderr scripts/tasks/release.sh --version 1.2.3
	[ "$status" -eq 0 ]
	cat >"$BATS_TEST_TMPDIR/stubs/gh" <<'STUB'
#!/usr/bin/env bash
[[ "$1 $2" != "release view" ]] || cat "$CALLS.on-the-release"
[[ "$1 $2" != "release upload" ]] || printf 'gh %s\n' "$*" >>"$CALLS"
STUB
	printf '%s\n' sha256.sum server.json ownpg.rb ownpg-npm-package.tar.gz sha256.sum.minisig ownpg-aarch64-apple-darwin.tar.gz ownpg.cdx.xml >"$CALLS.on-the-release"
	run --separate-stderr scripts/tasks/release.sh --resume --version 1.2.3
	[ "$status" -eq 0 ]
	[[ "$stderr" == *"its 7 files stay as they are"* ]]
	run ! grep -q '^gh release upload' "$CALLS"
	printf '%s\n' sha256.sum server.json >"$CALLS.on-the-release"
	run --separate-stderr scripts/tasks/release.sh --resume --version 1.2.3
	[ "$status" -eq 0 ]
	[[ "$stderr" == *"lacks: ownpg-npm-package.tar.gz ownpg.rb sha256.sum.minisig"* ]]
	[ "$(grep -c '^gh release upload v1.2.3 .*--clobber$' "$CALLS")" -eq 2 ]
}

@test "release.sh stops before a registry when the version, the files, a target, or the tag does not fit" {
	release_with_stubbed_registries
	run --separate-stderr scripts/tasks/release.sh --version 1.2.4
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"carry 1.2.3, not 1.2.4"*"scripts/release.sh prepare -- --version 1.2.4"* ]]
	printf '{"version": "1.2.2"}\n' >target/distrib/server.json
	run --separate-stderr scripts/tasks/release.sh --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"the rehearsed files are not 1.2.3"* ]]
	printf '{"version": "1.2.3"}\n' >target/distrib/server.json
	rm target/distrib/target-two-dist-manifest.json
	run --separate-stderr scripts/tasks/release.sh --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"no files for: target-two"*"OWNPG_ALLOW_PARTIAL=1"* ]]
	OWNPG_ALLOW_PARTIAL=1 run --separate-stderr scripts/tasks/release.sh --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"set OWNPG_SKIP_TAP=1 and OWNPG_SKIP_NPM=1"* ]]
	git tag -a v1.2.3 -m "an older commit"
	printf 'more\n' >more.txt
	git add more.txt
	git commit -qm "a later commit"
	run --separate-stderr scripts/tasks/release.sh --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"tag v1.2.3 names another commit"* ]]
	[[ "$stderr" != *"[RESUME]"* ]]
	run ! grep -q '^cargo publish\|^gh \|^npm ' "$CALLS"
}

@test "the rehearsal skips Windows ARM64 for the C code of pg_query, and no other target or crate that fails the same way" {
	eval "$(sed -n '/^skip_reason() {$/,/^}$/p' "$REPO_ROOT/scripts/tasks/rehearse-artifacts.sh")"
	failed_build_log() {
		printf '%s\n' '   Compiling pg_query v18.1.0' \
			"warning: $1@1.0.0: syscache_info.h:74:3: error: initializer element is not a compile-time constant" \
			"error: failed to run custom build command for \`$1 v1.0.0\`" \
			"  error occurred in cc-rs: command did not execute successfully: \"clang\" \"-O3\" \"--target=$2\"" >build.log
	}
	failed_build_log pg_query aarch64-pc-windows-msvc
	run skip_reason build.log
	[ "$status" -eq 0 ]
	[[ "$output" == *"pg_query"*"release-platforms.yml"* ]]
	failed_build_log pg_query x86_64-pc-windows-msvc
	run skip_reason build.log
	[ "$status" -eq 1 ]
	[ -z "$output" ]
	failed_build_log ring aarch64-pc-windows-msvc
	run skip_reason build.log
	[ "$status" -eq 1 ]
	[ -z "$output" ]
}

@test "the x86_64 Windows build gives pg_query a VA_ARGS_NARGS that clang can expand" {
	source "$REPO_ROOT/scripts/tasks/release-build-env.sh"
	REPO="$REPO_ROOT" run c_flags_for x86_64-pc-windows-msvc
	[ "$status" -eq 0 ]
	[[ "$output" == *"'/clang:-iquote$REPO_ROOT/scripts/tasks/windows-include'"* ]]
	command -v clang >/dev/null 2>&1 || skip "clang is not installed"
	mkdir -p src include
	printf '%s\n' '#define VA_ARGS_NARGS_(...) COUNT(__VA_ARGS__)' '#define VA_ARGS_NARGS(...) VA_ARGS_NARGS_ EXPAND((__VA_ARGS__))' >include/postgres.h
	printf '%s\n' '#include "postgres.h"' 'VA_ARGS_NARGS(x, y)' >src/syscache.c
	run clang --target=x86_64-pc-windows-msvc -E -P -iquote "$REPO_ROOT/scripts/tasks/windows-include" -I include src/syscache.c
	[ "$status" -eq 0 ]
	[[ "$output" == *"COUNT(x, y, 63, 62,"*" 1, 0)"* ]]
}

@test "a failed log shows the compiler errors first, even when the tail has lost them" {
	{
		printf '   Compiling ownpg-core\n'
		printf '\033[0m\033[1m\033[38;5;9merror[E0308]\033[0m\033[1m: mismatched types\033[0m\n --> src/a.rs:1:2\n'
		printf 'cargo:warning=pg.c:12:3: error: incompatible pointer types\n'
		printf 'filler line %s\n' $(seq 1 100)
	} >build.log
	run --separate-stderr bash -c 'source scripts/tasks/lib.sh; report_failed_log build.log'
	[ "$status" -eq 0 ]
	[[ "$stderr" == *"compiler errors in the output:"*"error[E0308]: mismatched types"*" --> src/a.rs:1:2"*"pg.c:12:3: error: incompatible"*"last 40 lines of output:"*"filler line 100"* ]]
	printf 'all good\n' >clean.log
	run --separate-stderr bash -c 'set -Eeuo pipefail; shopt -s inherit_errexit; source scripts/tasks/lib.sh; report_failed_log clean.log'
	[ "$status" -eq 0 ]
	[[ "$stderr" != *"compiler errors"* ]]
	[[ "$stderr" == *"all good"* ]]
}

@test "a failed release keeps its logs under target/ and names the folder" {
	export DEVKIT_APPROVED=1
	copy_release_tasks
	mkdir -p stubs
	printf '#!/usr/bin/env bash\nprintf "error: the registry said no\\n"\nexit 101\n' >stubs/cargo
	chmod +x stubs/cargo
	CARGO_REGISTRY_TOKEN=unused PATH="$PWD/stubs:$PATH" run --separate-stderr scripts/tasks/release-yank.sh --yank 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" =~ full\ logs\ kept\ at:\ ([^[:space:]]+) ]]
	kept="${BASH_REMATCH[1]}"
	[[ "$kept" == */target/release-logs/ownpg-release.* ]]
	grep -q "the registry said no" "$kept/yank-ownpg.log"
}

rehearse_with_a_recorded_install() {
	cp "$REPO_ROOT/scripts/tasks/rehearse.sh" scripts/tasks/rehearse.sh
	mkdir -p "$BATS_TEST_TMPDIR/stubs"
	printf '#!/usr/bin/env bash\nprintf "%%s\\n" "$*" >"%s/install-args"\nexit 1\n' "$BATS_TEST_TMPDIR" >scripts/install.sh
	printf '#!/usr/bin/env bash\nexit 1\n' >"$BATS_TEST_TMPDIR/stubs/lsof"
	chmod +x scripts/install.sh "$BATS_TEST_TMPDIR/stubs/lsof"
	git add -A
	git commit -q -m "a tree" --allow-empty
}

@test "rehearse.sh reuses a gate pass recorded for this exact clean tree and nothing less" {
	rehearse_with_a_recorded_install
	export PATH="$BATS_TEST_TMPDIR/stubs:$PATH"
	run bash scripts/tasks/rehearse.sh
	[[ "$(cat "$BATS_TEST_TMPDIR/install-args")" != *"--skip-gate"* ]]
	mkdir -p .git/devkit
	printf '{"tree": "%s"}' "$(git rev-parse 'HEAD^{tree}')" >.git/devkit/verify-passed.json
	run bash scripts/tasks/rehearse.sh
	[[ "$output" == *"already passed on this exact tree"* ]]
	[[ "$(cat "$BATS_TEST_TMPDIR/install-args")" == *"--skip-gate"* ]]
	printf 'changed\n' >edited.txt
	run bash scripts/tasks/rehearse.sh
	[[ "$(cat "$BATS_TEST_TMPDIR/install-args")" != *"--skip-gate"* ]]
	rm edited.txt
	printf '{"tree": "0000"}' >.git/devkit/verify-passed.json
	run bash scripts/tasks/rehearse.sh
	[[ "$(cat "$BATS_TEST_TMPDIR/install-args")" != *"--skip-gate"* ]]
}

@test "rehearse.sh gives the server a home that already holds a .claude folder" {
	rehearse_with_a_recorded_install
	cat >"$BATS_TEST_TMPDIR/ownpg" <<'STUB'
#!/usr/bin/env bash
case "$1 ${2:-}" in
"skill install")
	mkdir -p "$4/ownpg"
	printf 'skill\n' >"$4/ownpg/SKILL.md"
	;;
"skill "*) printf 'skill\n' ;;
"serve "*)
	if [[ -d "$HOME/.claude" ]]; then
		mkdir -p "$HOME/.claude/skills/ownpg"
		printf 'skill\n' >"$HOME/.claude/skills/ownpg/SKILL.md"
	fi
	sleep 5
	;;
esac
STUB
	printf '#!/usr/bin/env bash\n/bin/sleep 0.5\nexit 0\n' >"$BATS_TEST_TMPDIR/stubs/curl"
	chmod +x "$BATS_TEST_TMPDIR/ownpg" "$BATS_TEST_TMPDIR/stubs/curl"
	PATH="$BATS_TEST_TMPDIR/stubs:$PATH" run bash scripts/tasks/rehearse.sh --binary "$BATS_TEST_TMPDIR/ownpg"
	[[ "$output" == *"skill auto install on serve"* ]]
}

@test "set_json_versions changes only the version values and keeps the layout" {
	printf '{\n  "name": "ownpg",\n  "version": "0.1.0",\n  "keywords": ["postgres", "mcp"],\n  "packages": [\n    { "registryType": "cargo", "version": "0.1.0" }\n  ]\n}\n' >manifest.json
	run bash -c 'source scripts/tasks/lib.sh; set_json_versions manifest.json 0.2.0 out.json .version ".packages[] | select(.registryType == \"cargo\") | .version"'
	[ "$status" -eq 0 ]
	diff <(sed 's/"0\.1\.0"/"0.2.0"/' manifest.json) out.json
}

@test "set_json_versions refuses a manifest with a version field outside the given paths" {
	printf '{\n  "version": "0.1.0",\n  "packages": [\n    { "registryType": "mcpb", "version": "0.1.0" }\n  ]\n}\n' >manifest.json
	run bash -c 'source scripts/tasks/lib.sh; set_json_versions manifest.json 0.2.0 out.json .version'
	[ "$status" -eq 1 ]
}

@test "json_versions_match tells a current manifest from one that still needs the bump" {
	printf '{\n  "version": "0.2.0",\n  "keywords": ["postgres"]\n}\n' >manifest.json
	run bash -c 'source scripts/tasks/lib.sh; json_versions_match manifest.json 0.2.0 .version'
	[ "$status" -eq 0 ]
	run bash -c 'source scripts/tasks/lib.sh; json_versions_match manifest.json 0.3.0 .version'
	[ "$status" -eq 1 ]
}

@test "release-prepare.sh is documented and takes no option of another release step" {
	copy_release_tasks
	run scripts/tasks/release-prepare.sh --help
	[ "$status" -eq 0 ]
	[[ "$output" == *"scripts/release.sh prepare -- --patch | --minor | --major | --version X.Y.Z"* ]]
	run --separate-stderr scripts/tasks/release-prepare.sh --resume --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"unknown option: --resume"* ]]
	run --separate-stderr scripts/tasks/release-prepare.sh --patch --version 1.2.3
	[ "$status" -eq 1 ]
	[[ "$stderr" == *"not both"* ]]
}

@test "release-prepare.sh bumps every release file, keeps the manifest layout, and moves the changelog links" {
	copy_release_tasks
	cp "$REPO_ROOT/rust-toolchain.toml" "$TEST_REPO/rust-toolchain.toml"
	mkdir -p crates/ownpg-core/src crates/ownpg/src mcpb
	printf '[workspace]\nmembers = ["crates/ownpg-core", "crates/ownpg"]\nresolver = "3"\n\n[workspace.package]\nversion = "0.1.0"\nedition = "2024"\n' >Cargo.toml
	printf '[package]\nname = "ownpg-core"\nversion.workspace = true\nedition.workspace = true\n' >crates/ownpg-core/Cargo.toml
	: >crates/ownpg-core/src/lib.rs
	printf '[package]\nname = "ownpg"\nversion.workspace = true\nedition.workspace = true\n\n[dependencies]\nownpg-core = { path = "../ownpg-core", version = "0.1.0" }\n' >crates/ownpg/Cargo.toml
	printf 'fn main() {}\n' >crates/ownpg/src/main.rs
	printf '{\n  "name": "ownpg",\n  "version": "0.1.0",\n  "keywords": ["postgres", "mcp"]\n}\n' >mcpb/manifest.json
	printf '{\n  "version": "0.1.0",\n  "packages": [\n    {\n      "registryType": "cargo",\n      "version": "0.1.0"\n    }\n  ]\n}\n' >server.json
	printf '# Changelog\n\n## [Unreleased]\n\n### Fixed\n\n- The build date.\n\n## [0.1.0] - 2026-09-24\n\n[Unreleased]: https://github.com/devops-infinity/ownpg/compare/v0.1.0...HEAD\n[0.1.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.0\n' >CHANGELOG.md
	printf '# Upgrading\n\n## From 0.1.0 to the next release\n\nRead what the next release takes back.\n' >UPGRADING.md
	printf '/target\n' >.gitignore
	cargo generate-lockfile --offline --quiet
	git add -A
	git commit -qm fixture
	run --separate-stderr scripts/tasks/release-prepare.sh --patch
	[ "$status" -eq 0 ]
	grep -qxF 'version = "0.1.1"' Cargo.toml
	grep -qF 'ownpg-core = { path = "../ownpg-core", version = "0.1.1" }' crates/ownpg/Cargo.toml
	grep -qxF '  "keywords": ["postgres", "mcp"]' mcpb/manifest.json
	[ "$(jq -r .version mcpb/manifest.json)" = "0.1.1" ]
	[ "$(jq -r '.version, .packages[0].version' server.json | sort -u)" = "0.1.1" ]
	[ "$(grep -A1 -xF 'name = "ownpg-core"' Cargo.lock | tail -n 1)" = 'version = "0.1.1"' ]
	grep -qE '^## \[0\.1\.1\] - [0-9]{4}-[0-9]{2}-[0-9]{2}$' CHANGELOG.md
	grep -qxF '[Unreleased]: https://github.com/devops-infinity/ownpg/compare/v0.1.1...HEAD' CHANGELOG.md
	grep -qxF '[0.1.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.1' CHANGELOG.md
	grep -qxF '## From 0.1.0 to 0.1.1' UPGRADING.md
	grep -qxF 'Read what 0.1.1 takes back.' UPGRADING.md
	[ "$(git diff --numstat -- mcpb/manifest.json)" = "$(printf '1\t1\tmcpb/manifest.json')" ]
}

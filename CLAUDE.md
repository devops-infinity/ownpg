# OwnPG agent instructions

Instructions for an AI agent working in this repository. `CLAUDE.md` and `AGENTS.md` carry identical text under two names, so every tool finds the rules under the name it looks for. Change one and copy it to the other in the same run.

## Law

The global constitution at `~/.claude/skills/constitution/constitution.md`, mirrored at `~/.agents/skills/constitution/constitution.md`, outranks this file and every convention in it. A project constitution can live at `.specify/memory/constitution.md` or in a root `constitution.md`. Neither path exists in this repository, so no project constitution applies here. When one is added, read it before acting and treat it as law for the task.

## Architecture

The workspace has two crates. `ownpg-core` holds every piece of business and protocol logic: the statement classifier, the engine, the MCP (Model Context Protocol) server for stdio and Streamable HTTP, the tool implementations, connection handling (TLS, SSH), and configuration resolution. `ownpg` is a thin CLI shell: argument parsing, subcommand dispatch, output formatting, logging setup, and manual-page and completion generation. `ownpg` depends on `ownpg-core`; the dependency never runs the other way. Engine, tool, classifier, connection, and protocol logic belongs in `crates/ownpg-core/src/`, never in `crates/ownpg/src/`.

See `README.md` for what the project does and how to run it, `ARCHITECTURE.md` for the code map and the boundaries a change must respect, `CHANGELOG.md` for the version history, `SECURITY.md` for the vulnerability-reporting process, and `RELEASING.md` for the release checklist.

## Local verification

This repository enforces its conventions locally, not in a hosted CI service. Run `scripts/setup.sh` once per checkout to point git at `.githooks/`: `.githooks/pre-commit` scans staged changes for secrets with `gitleaks`, and `.githooks/pre-push` runs `scripts/verify.sh`, the full gate, before a push is allowed to leave the machine. Run `scripts/verify.sh` directly at any time to check the same gate without pushing.

## Conventions this repository enforces

- `scripts/install.sh`: build the release profile and install `ownpg` under `~/.local/bin`, with the agent skill, the shell completions, and the manual page. Without Rust, a C compiler, or libclang it installs the released file. It stops no running server and names each one that still runs the old program. `-- --gate` runs the gate first, and `-- --check` changes nothing.
- `ownpg serve --database app --user app_reader`: run the MCP server over stdio; add `--http` for Streamable HTTP.
- `cargo fmt --all -- --check`: formatting.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: lint, denying every warning.
- `scripts/verify.sh` runs the same lint for Windows with `cargo xwin clippy` and for macOS with `cargo-zigbuild clippy`, and skips one with a warning when its tool or its Rust target is missing. A pass is reused for 7 days on the same inputs.
- `cargo build --workspace --all-targets --all-features --locked` builds every target. `cargo check --workspace --all-targets --all-features --locked` is the type check that `scripts/verify.sh` runs before the tests.
- `cargo nextest run --workspace --all-features --locked`: unit and integration tests. `cargo test --workspace --all-features --locked --doc`: doc tests. The live database tests need `OWNPG_TEST_DSN`, a libpq connection string or URI for a role that can create databases; `scripts/verify.sh` stops without it unless `OWNPG_SKIP_LIVE_TESTS=1` is set, so a run never passes with the live tests silently skipped.
- `cargo doc --workspace --all-features --no-deps --locked` with `RUSTDOCFLAGS=-D warnings`: the documentation build stays clean.
- `cargo machete`: no unused dependencies. `scripts/tasks/check-minimum-versions.py`: each version in `Cargo.toml` is the one in `Cargo.lock`, so no lower version is allowed that nothing was built with.
- `cargo audit --deny warnings` and `cargo deny check`: dependency advisories, license, and source checks against `deny.toml`.
- `scripts/verify.sh`, `scripts/install.sh`, and a finished release clean `target/` by themselves through `scripts/tasks/clean-build-data.py`: raw coverage files go at once, also after a failed or stopped run; files of versions older than the newest release tag go, and those of the newest version stay; a build that a newer one replaced goes 2 days after its last use, any other after 7 days, and then the oldest ones go until `target/` is under 40 GB. They say in one line what went, and leave the builds alone while cargo works in this project. The file is a shared task of the dev kit, so change it there.
- `scripts/verify.sh` skips the doc tests and the coverage run when the same step already passed on the same files, tools, and settings. `scripts/tasks/gate_cache.py` keeps those passes in `.git/gate-cache/`, for 7 days for the doc tests and 1 day for coverage; a failed run is never kept. Every other step runs each time, so the live database tests and the dependency advisories are never skipped. After a failure, fix it and run only the failed command, then the gate. `GATE_FRESH=1 scripts/verify.sh` runs everything; use it before a release, or when a skip looks wrong. When a Rust test starts to read a file under `scripts/`, `.githooks/`, `.github/`, or `.claude/`, or a markdown file at the root, take that file out of `NOT_READ_BY_RUST` in `scripts/tasks/verify.sh`.
- `bash -n`, `shellcheck -x -P .`, and `shfmt -d` over `scripts/tasks/*.sh`, `.githooks/pre-commit`, and `.githooks/pre-push`: every shell script in that set parses, lints clean, and stays formatted. `shellcheck`, `shfmt`, and `bats` must be installed; the gate stops when one is missing. The scripts need bash 4.4 or newer and hand themselves to a bash from Homebrew or `/usr/local` when an earlier one starts them. `bats scripts/tests/toolset.bats` covers `scripts/tasks/lib.sh`, `scripts/tasks/install-hooks.sh`, both git hooks, and the comment-detection pattern this file's own gate uses, and `bats scripts/tests/clean-build-data.bats` covers the cleaning of `target/`.
- These text checks cover tracked files and new ones that git does not ignore. Every such file under `crates/`, `scripts/`, and the repository root's markdown files is grepped for the em-dash character, and the same scope excluding `LICENSE-*` is grepped for a short list of words that flag borrowed or replaced code. Every `.rs` file is grepped for a code comment, and every file under `scripts/tasks/`, `.githooks/`, `*.toml`, `*.yml`, `*.yaml`, `.github/**/*.yml`, and `Dockerfile` for a `#` comment line. See `scripts/verify.sh` for the exact patterns.
- The repository root's markdown files are checked for banned wording by `~/.claude/scripts/check_banned_words.py` when that script is on the machine running the gate; a machine without it skips this one check with a warning.
- No markdown table appears in any markdown file at the repository root.
- `cargo semver-checks check-release -p ownpg-core` (public-API compatibility with the published crate) runs in `scripts/release.sh` before it publishes, not in `scripts/verify.sh`, because it needs the registry to compare against. Line coverage runs in `scripts/verify.sh` when `cargo-llvm-cov` is installed and the live tests run, and fails under 80 percent; when `cargo-llvm-cov` is missing or the live tests are skipped, the gate warns and reports coverage without enforcing the floor. Coverage instrumentation recompiles the whole workspace, so that step makes a gate run take longer than the others.

## Do

- Keep business and protocol logic in `ownpg-core`. Keep `ownpg` limited to the CLI shell.
- Run `scripts/verify.sh` before treating a change as finished, or let `.githooks/pre-push` run it for you.
- Verify a claim about behavior against the actual source in `crates/`, not against a commit message or an earlier version of a document.

## Don't

- Don't write `unsafe` code. The workspace denies it (`unsafe_code = "forbid"`).
- Don't use `unwrap()`, `expect()`, `panic!()`, indexing or slicing, `todo!()`, `unimplemented!()`, `println!()`, or `eprintln!()` outside test code, and never `dbg!()`. Don't use integer division even in test code. Clippy denies each one.
- Don't write a code comment anywhere, in any file, for any reason. `scripts/verify.sh` refuses one in every Rust file and in the shell, TOML, YAML, and Dockerfile paths it scans.
- Don't add `anyhow`, `openssl`, `openssl-sys`, `native-tls`, `atty`, `ansi_term`, `structopt`, `backoff`, `lazy_static`, or `exitcode` as a dependency. `deny.toml` bans each one by name.
- Don't add a hosted CI workflow. This repository verifies itself locally, on the machine making the change. The one exception is `.github/workflows/release-platforms.yml`, which a person starts by hand to build the release binaries on their own systems.
- Don't change a default, rename a key, or remove one without its entry in `crates/ownpg-core/src/config/upkeep/table.rs`, and don't ask the user in `UPGRADING.md` to edit a settings file by hand where that table can do it.
- Don't restate installation or usage instructions beyond the commands above. `README.md` covers them.

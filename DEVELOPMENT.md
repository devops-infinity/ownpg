# Development

How to build, test, and run OwnPG from a checkout. [README.md](README.md) covers installing a released binary and using OwnPG; this page covers work on the code. [ARCHITECTURE.md](ARCHITECTURE.md) maps the crates and the boundaries a change must respect.

## Requirements

- Rust through rustup. `rust-toolchain.toml` names the toolchain the workspace uses, and `Cargo.toml` declares the minimum supported version in `rust-version`. The gate builds with that one too, so install it once: `rustup toolchain install 1.89 --profile minimal`. The minimum is raised only when a dependency or a fix needs it, and `CHANGELOG.md` names it.
- Git, bash 4.4 or newer, python3 3.11 or newer, and jq.
- A PostgreSQL server, version 14 through 19, for the live database tests. The role in `OWNPG_TEST_DSN` needs permission to create databases.
- The PostgreSQL client programs (`pg_dump`, `pg_dumpall`, `pg_restore`, `pg_basebackup`, `pg_upgrade`) for the host tools.
- For the lint of the Windows and macOS code on another system: `cargo install --locked cargo-xwin cargo-zigbuild`, `brew install zig`, and `rustup target add x86_64-pc-windows-msvc aarch64-apple-darwin`. Without them the gate says that it did not check that system.
- The gate uses shellcheck, shfmt, bats, gitleaks, cargo-machete, cargo-audit, and cargo-deny. cargo-nextest and cargo-llvm-cov are optional, and releases also need cargo-about. `scripts/setup.sh -- --check` reports which are missing, and `scripts/setup.sh -- --install-tools` installs the missing tools with Homebrew or cargo.

## First setup

```bash
git clone https://github.com/devops-infinity/ownpg.git
cd ownpg
scripts/setup.sh -- --check
scripts/setup.sh -- --install-tools
scripts/setup.sh
```

`scripts/setup.sh` points git at `.githooks/`, so `.githooks/pre-commit` scans staged changes for secrets with gitleaks and `.githooks/pre-push` runs `scripts/verify.sh`, unless the gate already passed on exactly this clean tree. When `ownpg` is installed, it also writes the manual page and the shell completions.

## Test database

The gate runs the live database tests when `OWNPG_TEST_DSN` holds a libpq connection string or URI:

```bash
export OWNPG_TEST_DSN='host=127.0.0.1 port=5432 user=<role> dbname=postgres'
```

Replace `<role>` with a local role that can create databases. `scripts/verify.sh` stops when the variable is unset. Set `OWNPG_SKIP_LIVE_TESTS=1` for the reduced run without the live tests.

Some tests need more than a role that can create databases. They are marked `ignored` with the reason, so the gate counts them as skipped and never as passed. Most of them need a superuser, because they change server settings, make roles, or replicate. Run those on a throwaway server that only listens on this machine:

```bash
folder=$(mktemp -d)
initdb -D "$folder/data" -U tester --auth=trust --locale=C.UTF-8 -E UTF8
pg_ctl -D "$folder/data" -l "$folder/log" -w start \
  -o "-p 54321 -k $folder -c listen_addresses=127.0.0.1 -c wal_level=logical -c max_connections=200 -c max_prepared_transactions=4"
OWNPG_TEST_DSN='postgresql://tester@127.0.0.1:54321/postgres' OWNPG_TEST_SOCKET_DIR="$folder" \
  cargo nextest run --workspace --all-features --locked --run-ignored only \
  -E 'not (test(pgbouncer) or test(keychain))'
pg_ctl -D "$folder/data" -m fast -w stop
```

`initdb` and `pg_ctl` belong to the PostgreSQL server package. Delete the folder afterward.

The live test of the SSH key types starts the `sshd` of this machine as your own user, on a free local port, with keys in a temporary folder. It is skipped where `sshd` is not installed.

Four more variables serve single tests:

- `OWNPG_TEST_SOCKET_DIR`: the folder with the Unix socket of the test server, `/tmp` by default, for the ignored socket test.
- `OWNPG_TEST_PGBOUNCER_DSN`: a connection string for a PgBouncer in front of the test server, for the ignored test of `pg_pool_status`.
- `OWNPG_TEST_KEYCHAIN`: set it to `1` to let the ignored keychain test store and remove a password in the keychain of this machine.
- `OWNPG_TEST_PG_BINDIR`: the folder with the PostgreSQL programs for the tests of the host tools, when the ones on `PATH` do not fit the server.

On Linux, a keychain of its own keeps the test away from yours:

```bash
folder=$(mktemp -d)
env -u DBUS_SESSION_BUS_ADDRESS CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
  HOME="$folder" XDG_RUNTIME_DIR="$folder" XDG_DATA_HOME="$folder/data" OWNPG_TEST_KEYCHAIN=1 \
  dbus-run-session -- bash -c 'printf x | gnome-keyring-daemon --unlock --components=secrets >/dev/null && cargo nextest run -p ownpg --all-features --locked --run-ignored only -E "test(keychain)"'
```

## Build and install

```bash
cargo build --workspace --all-targets --all-features --locked
cargo check --workspace --all-targets --all-features --locked
```

`scripts/install.sh` builds the release profile and installs `ownpg` under `~/.local/bin`, once the new program starts. A machine that lacks Rust, a C compiler, or libclang gets the released file instead, and the script says so. No running server is stopped: the last lines name each one that still runs the old program. Pass `-- --gate` to run the gate first, or `-- --prune-only` to only clean `target/`. `scripts/tasks/install-lib.sh`, `scripts/tasks/fetch-release.py`, and `scripts/tasks/clean-build-data.py` are shared tasks of the dev kit: change them there.

The gate, the install, and a finished release clean `target/` by themselves, so there is nothing to remember: raw coverage files go at once, also after a failed or stopped run; files of versions older than the newest release tag go, and those of the newest version stay; a build that a newer one replaced goes 2 days after its last use, any other after 7 days, and then the oldest ones go until `target/` is under 40 GB. One line says what went. Nothing the next build uses is removed, and the builds stay while cargo works in this project.

## Run

```bash
ownpg doctor --database app --user app_owner
ownpg serve --database app --user app_owner
```

`ownpg serve` serves the MCP protocol over stdio by default. Add `--http` for Streamable HTTP on `127.0.0.1:8765`.

- `scripts/smoke.sh -- http://127.0.0.1:8765` checks a running server: the health routes, the MCP handshake and tool list, the REST tool list and one call, the OpenAPI document, the capabilities, the agent skill, `/metrics`, the Prometheus counters, and the topology, backup, and migration checks the loaded groups allow.
- `scripts/rehearse.sh end-to-end` installs the checkout, starts the server on the default port against the local PostgreSQL, runs the smoke test and the CLI cases, then stops the server and removes its temporary folder. A pass that `scripts/verify.sh` recorded for this exact clean tree is reused; otherwise the gate runs first. `-- --skip-gate` skips it.
- `scripts/rehearse.sh` runs that step and then `artifacts`, which builds and tests every file a release sends. That needs the tools in [RELEASING.md](RELEASING.md) and most of an hour.

## Tests and checks

- `cargo nextest run --workspace --all-features --locked`, or `cargo test --workspace --all-features --locked` when `cargo-nextest` is missing.
- One test: `cargo test --workspace --all-features --locked <name>`.
- Doc tests: `cargo test --workspace --all-features --locked --doc`.
- Formatting: `cargo fmt --all -- --check`.
- Lint: `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`.
- Documentation: `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked`.
- Dependencies: `cargo machete`, `cargo audit --deny warnings`, and `cargo deny check`.
- Shell checks: `shellcheck -x -P . scripts/tasks/*.sh .githooks/pre-commit .githooks/pre-push`, `shfmt -d scripts/tasks/*.sh .githooks/pre-commit .githooks/pre-push`, and `bats scripts/tests`.
- Dependency updates: once a month, and before a release, run `cargo update` and `cargo outdated --workspace --root-deps-only`, then the gate. Look at each entry of `ignore` in `deny.toml` at the same time. Before a new crate goes in, look at its publisher and its repository on crates.io.
- Full gate: `scripts/verify.sh`. It runs every check above, the secret scans, and the coverage floor. When `cargo-llvm-cov` is installed and `OWNPG_TEST_DSN` is set, it fails under 80 percent line coverage.
- A second gate run is shorter: the doc tests and the coverage run are skipped when they already passed on the same files, tools, and settings. The gate says so in a line for each step. The live database tests and the dependency checks always run. `GATE_FRESH=1 scripts/verify.sh` runs everything; do that before a release, or when a skip looks wrong. After a failure, run only the failed command until it passes, then the gate.

## Source layout

[ARCHITECTURE.md](ARCHITECTURE.md) holds the code map, the path of a tool call, the single registries, and the boundaries. `crates/ownpg-core` holds all business and protocol logic, and `crates/ownpg` is the thin CLI shell.

## Documentation and releases

- User documentation lives in [README.md](README.md), [docs/README.md](docs/README.md), and the pages linked there.
- [CHANGELOG.md](CHANGELOG.md) follows Keep a Changelog 2.0.0.
- [RELEASING.md](RELEASING.md) holds the release checklist.
- [CONTRIBUTING.md](CONTRIBUTING.md) holds the contribution rules.

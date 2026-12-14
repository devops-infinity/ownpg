# Contributing to OwnPG

Thanks for taking the time to improve OwnPG. Read the [Code of Conduct](.github/CODE_OF_CONDUCT.md); it applies to every project space.

## Before you start

- Search open issues at [devops-infinity/ownpg-releases](https://github.com/devops-infinity/ownpg-releases/issues) before opening an issue.
- Discuss a large change or a tool addition in an issue before writing code.

## Reporting bugs

Open a bug report at [devops-infinity/ownpg-releases](https://github.com/devops-infinity/ownpg-releases/issues/new) and include:

- The output of `ownpg --version`.
- The operating system and PostgreSQL version.
- Steps to reproduce, the expected result, and what happened.
- The error code and remedy from the tool result or log.
- No passwords, tokens, or row data. `ownpg config show` masks secrets.

Security vulnerabilities go through [SECURITY.md](SECURITY.md), never a public issue.

## Development setup

See [DEVELOPMENT.md](DEVELOPMENT.md) for the tools, local PostgreSQL setup, and the test database. The short path from a checkout:

```bash
git clone https://github.com/devops-infinity/ownpg.git
cd ownpg
scripts/setup.sh -- --install-tools
scripts/setup.sh
```

`scripts/setup.sh` points git at `.githooks/`, so a commit is scanned for secrets and a push runs the gate.

## Tests and lint

Run the full gate before you open a pull request:

```bash
OWNPG_TEST_DSN='host=127.0.0.1 port=5432 user=<role> dbname=postgres' scripts/verify.sh
```

`OWNPG_SKIP_LIVE_TESTS=1` runs the reduced gate without the live database tests. The individual checks are:

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`
- `cargo check --workspace --all-targets --all-features --locked`
- `cargo nextest run --workspace --all-features --locked`, or `cargo test --workspace --all-features --locked` when `cargo-nextest` is not installed
- `cargo test --workspace --all-features --locked --doc`

To run one test, pass its name: `cargo test --workspace --all-features --locked <name>`.

## Code style

- Keep business and protocol logic in `crates/ownpg-core`; keep `crates/ownpg` to the CLI shell. See [ARCHITECTURE.md](ARCHITECTURE.md).
- Format with `cargo fmt --all` and clear every clippy warning.
- Do not write `unsafe` code, `dbg!()`, or integer division. Outside test code, do not use `unwrap()`, `expect()`, `panic!()`, indexing or slicing, `todo!()`, `unimplemented!()`, `println!()`, or `eprintln!()`. The workspace lints deny these.
- Do not write code comments. `scripts/verify.sh` rejects them in the source files it scans.
- Keep markdown free of em dashes and markdown tables.

## Branches and commits

- Use a short branch name that says what the work does, such as `fix-token-refresh-loop`.
- Write the commit title in the project's Conventional Commits style, for example `fix(server): bound the session cleanup`.
- No sign-off line is required. See [Licensing of contributions](#licensing-of-contributions).

## Pull requests

- Keep one change per pull request and link the issue it closes.
- Add or update tests for behavior changes, and update `README.md`, `docs/`, or `CHANGELOG.md` when the change affects users.
- Include the gate output in the description and list anything you could not test.
- The maintainer may ask for changes before merging.

## Review expectations

OwnPG has one maintainer, Md. Sazzad Hossain Sharkar. Pull requests are reviewed when time allows, and large changes take longer.

## Release and changelog duties

Releases follow [RELEASING.md](RELEASING.md). Add a user-visible change to the `[Unreleased]` section of [CHANGELOG.md](CHANGELOG.md) under the matching Keep a Changelog type. The maintainer moves that entry into the release section.

## Licensing of contributions

Contributions are licensed under MIT OR Apache-2.0, the same dual license as the project. By opening a pull request you confirm that you wrote the change or have the right to submit it. Code from another project must be compatible with this license, and the pull request must name its source and license.

## Where to get help

See [SUPPORT.md](SUPPORT.md), or open an issue at [devops-infinity/ownpg-releases](https://github.com/devops-infinity/ownpg-releases/issues/new).

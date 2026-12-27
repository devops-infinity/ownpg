# Releasing OwnPG

This is the checklist for shipping an OwnPG release from a machine with the tools and accounts below. One release puts the same version on crates.io, on the GitHub release pages of `devops-infinity/ownpg` and `devops-infinity/ownpg-releases`, in the Homebrew tap, on npm, in the container registry, and in the MCP Registry, with `THIRD_PARTY_NOTICES` and a CycloneDX 1.7 SBOM beside the archives. `scripts/rehearse.sh` builds and tests the files, `scripts/release.sh` sends them, and you publish to the MCP Registry by hand at the end.

A release takes about an hour. Most of that is the rehearsal, which builds the eight prebuilt binaries before anything is public.

## One-time setup

Do this once per machine. `scripts/rehearse.sh` checks the build tools, the `dist` version, and the LLVM tools, and `scripts/release.sh` checks the tools it invokes, the logins, and the minisign key before it publishes anything. Install the cross targets, `zig`, and `mcp-publisher` by hand: a target with a missing cross toolchain is skipped, and `mcp-publisher` runs outside the script.

### Tools

- Rust: rustup installs the toolchain that `rust-toolchain.toml` names. Add every target in `Cargo.toml` except the host's own; the commands below assume an Apple Silicon macOS host, where `aarch64-apple-darwin` is native. Add the LLVM tools the Windows ARM64 build needs:

  ```bash
  rustup target add x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-unknown-linux-musl aarch64-unknown-linux-musl x86_64-pc-windows-msvc aarch64-pc-windows-msvc
  rustup component add llvm-tools
  ```

- Homebrew packages:

  ```bash
  brew install zig jq minisign gh mcp-publisher gitleaks shellcheck shfmt bats-core python3
  ```

- Cargo tools. `dist` has to match `cargo-dist-version` in `Cargo.toml` exactly, which is 0.34.0:

  ```bash
  cargo install --locked cargo-nextest cargo-audit cargo-deny cargo-machete cargo-auditable cargo-cyclonedx cargo-semver-checks cargo-zigbuild cargo-xwin cargo-llvm-cov
  cargo install --locked cargo-about --features cli
  cargo install --locked cargo-dist --version 0.34.0
  ```

- The MCPB bundle tool: `npm install -g @anthropic-ai/mcpb`
- Git hooks, once per checkout: `scripts/setup.sh`. The pre-commit hook scans for secrets with gitleaks, and the pre-push hook runs `scripts/verify.sh`.

### Accounts and keys

- crates.io: run `cargo login` with a token from an account that owns both `ownpg-core` and `ownpg`. `CARGO_REGISTRY_TOKEN` in the environment works too.
- GitHub: run `gh auth login` with push access to `devops-infinity/ownpg`, `devops-infinity/ownpg-releases`, and `devops-infinity/homebrew-tap`.
- Container registry: run `docker login ghcr.io` with a token that carries `write:packages` for this account, so the release can push the image. A host without docker skips the image step with a warning. When docker is present but the `ghcr.io` login is missing, or the push fails, set `OWNPG_SKIP_CONTAINER=1` and push the image from the host that has the login.
- Signed tags: when `user.signingkey` is set in your git config, the release tag is signed. Without it, the tag is annotated but unsigned.
- minisign: the release signs `sha256.sum` with the secret key at `~/.minisign/minisign.key`. The key has no password, because a release step has no terminal to ask for one. Its public key is `minisign.pub` at the repository root (key ID `E60F7CB18005C98F`), and the README prints it for users. Keep a copy of the secret key in your password manager. If it's ever lost, generate a replacement pair with `minisign -G -W -p ~/.minisign/minisign.pub -s ~/.minisign/minisign.key`, then commit the replacement `minisign.pub`, update the key in the README, and store the new secret key in the environment `release` with `gh secret set MINISIGN_KEY --env release --repo devops-infinity/ownpg < ~/.minisign/minisign.key`. The workflow checks its own signature against `minisign.pub` and stops when the two do not fit.
- Secrets of the environment `release` of `devops-infinity/ownpg`, which only the publishing job of the workflow reads, after a person approved it: `MINISIGN_KEY` is the text of the minisign secret key, and `RELEASES_TOKEN` is a token that needs read and write access to the contents of `devops-infinity/ownpg-releases` and `devops-infinity/homebrew-tap`, and to nothing else. Renew the token before it expires. Set the environment up once, then delete the two secrets of the same name from the repository, because every workflow can read those:

  ```bash
  reviewer="$(gh api user --jq .id)"
  gh api --method PUT repos/devops-infinity/ownpg/environments/release --input - <<JSON
  {"reviewers": [{"type": "User", "id": $reviewer}], "prevent_self_review": false, "deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true}}
  JSON
  gh api --method POST repos/devops-infinity/ownpg/environments/release/deployment-branch-policies -f name=main
  gh secret set MINISIGN_KEY --env release --repo devops-infinity/ownpg < ~/.minisign/minisign.key
  gh secret set RELEASES_TOKEN --env release --repo devops-infinity/ownpg
  gh secret delete MINISIGN_KEY --repo devops-infinity/ownpg
  gh secret delete RELEASES_TOKEN --repo devops-infinity/ownpg
  ```

  `gh secret set` without a file asks for the value and shows nothing.
- npm: `~/.npmrc` holds a granular access token for `@devops-infinity/ownpg`, with read and write access and "Bypass two-factor authentication" checked. `npm whoami` proves the token works. Running `npm login` replaces that token, and the next release then stops at the npm check, so put a bypass token back in `~/.npmrc` after any `npm login`. Renew it before it expires.
- Test database: the gate runs live tests against `OWNPG_TEST_DSN`, a libpq connection string for a role that can create databases. For a local server, that is `host=127.0.0.1 port=5432 user=<role> dbname=postgres`, where the role can create databases. Export it before you push or release.

### Optional: signed binaries

Without these settings, the macOS and Windows binaries ship unsigned. Installs through Homebrew, npm, cargo, or the shell installer don't mark the file as downloaded, so the OS warnings mostly hit people who download an archive in a web browser.

- macOS: set `OWNPG_CODESIGN_IDENTITY` to a Developer ID Application identity, and `OWNPG_NOTARY_PROFILE` to a profile saved with `xcrun notarytool store-credentials`. Set both for the rehearsal, which signs, and for the release, which sends the signed binaries to Apple. This needs a paid Apple Developer Program membership.
- Windows: the rehearsal signs with `osslsigncode` and a `.p12` file (`OWNPG_WINDOWS_SIGN_CERT` and `OWNPG_WINDOWS_SIGN_PASS`). Certificates sold since June 2023 keep the key on hardware and can't be exported to a `.p12`, so this step has to change before a Windows certificate can be used.

## Cutting a release

`prepare`, `rehearsal`, `cut`, and `resume` are refused until `scripts/verify.sh` has passed on the exact clean tree within the last 24 hours, so export `OWNPG_TEST_DSN` and run it after the last commit, with `GATE_FRESH=1` so that no step is skipped. `cut` and `resume` also need a whole `scripts/rehearse.sh` on that same commit, because they send only the files it built and tested. A new commit needs both again. `yank` and `unyank` wait for neither.

The four commands that reach public registries (`cut`, `resume`, `yank`, and `unyank`) run in two steps. `--dry-run` runs nothing, prints the exact command, and gives a plan id. The same command with `--approve ID` in place of `--dry-run` runs that plan once, within one hour. When the commit, a script, or a built file changed in between, the plan is refused and you make a new one.

### 1. Prepare the version on a branch

The release script commits nothing, so the version bump reaches `main` through a pull request first:

```bash
git switch main && git pull
git switch -c prepare-X-Y-Z
scripts/release.sh prepare -- --patch
```

Use `--minor`, `--major`, or `--version X.Y.Z` in place of `--patch` as needed. `prepare` sets the version in `Cargo.toml`, `crates/ownpg/Cargo.toml`, `Cargo.lock`, `mcpb/manifest.json`, and `server.json`. It adds a dated `## [X.Y.Z] - YYYY-MM-DD` heading to `CHANGELOG.md`, adds the version link to the release tag, and moves the `[Unreleased]` compare link. In `UPGRADING.md` it writes the version in place of "the next release". Write the entries under the new changelog heading, because the release refuses an empty section. Then commit, push, open a pull request, and squash-merge it.

A setting that lost its key, got a new name, or got another default since the last release needs its entry in `crates/ownpg-core/src/config/upkeep/table.rs`, with the version and the time of the change, so that the first start of the new version brings old files up to date. A tool that is gone belongs into `GONE_TOOLS` there. The test `a_changed_key_or_default_has_its_entry_in_the_table` fails until `every_default.txt` beside it holds the keys and defaults of today; write that file anew only after the entry stands. A key that opens access, or whose removal deletes data, goes into `KEYS_THAT_STAY` instead.

For a hotfix cut from a release tag, make the branch from the tag, run `prepare` with `--branch NAME`, commit the bump on that branch, and push it. Then do the steps below on that branch, with `--branch NAME` after the version.

### 2. Verify and rehearse on main

```bash
git switch main && git pull
export OWNPG_TEST_DSN='host=127.0.0.1 port=5432 user=<role> dbname=postgres'
GATE_FRESH=1 scripts/verify.sh
scripts/rehearse.sh
```

`scripts/rehearse.sh` runs two steps. `end-to-end` installs the checkout into a temporary folder and tests it against the local PostgreSQL. `artifacts` builds every file the release sends into `target/distrib`: the eight archives with dist, the installers, the Homebrew formula, the npm package, the MCPB bundles, `ownpg.cdx.xml` from `cargo cyclonedx --format xml --spec-version 1.7`, `THIRD_PARTY_NOTICES`, `server.json` for the MCP Registry, and `sha256.sum`, which lists every one of them. Where docker is installed, it builds the container image and starts it. It then unpacks the archive for this machine and runs the end-to-end test with that binary. Nothing is public yet, so a target that does not build costs only time.

Then let GitHub build and start the programs on the systems that this machine does not have. Without a tag, the workflow publishes nothing and reads no secret:

```bash
gh workflow run release-platforms.yml --repo devops-infinity/ownpg --ref main
```

Wait for it to pass before you go on, because crates.io never takes a version back.

### 3. Run the release

```bash
scripts/release.sh cut --dry-run -- --version X.Y.Z
scripts/release.sh cut --approve ID -- --version X.Y.Z
```

The first command prints the plan and its id. The approval and the exact version together are the confirmation, so nothing is typed later. The second command runs, in order:

1. Pre-flight: the tools, `main` checked out and not behind `origin/main`, the crates.io, GitHub, and npm logins, the minisign key, the `dist` version, the version in the manifests and the changelog, and the rehearsed files.
2. `cargo semver-checks` against the published `ownpg-core`.
3. A packaging check, then a release build installed to `~/.local/bin`.
4. Sign `sha256.sum` into `target/release-signature`, and send signed macOS binaries to Apple.
5. Publish `ownpg-core`, wait until crates.io serves it, then publish `ownpg`.
6. Tag `vX.Y.Z` and push the tag. The script pushes `main` only when your local `main` is ahead of `origin/main`.
7. Create the GitHub release on both repositories, push the Homebrew formula, publish the npm package, and push the container image to `ghcr.io` under the version and `latest`. The image is `linux/amd64` only. Set `OWNPG_SKIP_CONTAINER=1` when the release runs on a host without docker or without a `ghcr.io` login, and push the image from the host that has both.

It ends with `released X.Y.Z`.

### Release from Linux

Linux cannot build every target. `dist` refuses the two macOS ones there, and the C code of `pg_query` builds for Windows ARM64 only on Windows. Set `OWNPG_ALLOW_PARTIAL=1` for `scripts/rehearse.sh`. Set it for both `cut` commands too, together with `OWNPG_SKIP_TAP=1` and `OWNPG_SKIP_NPM=1`, so that Homebrew and npm keep the earlier version until every file exists; the release stops when one of the two is missing. Then let the workflow build all eight on their own systems, fill both GitHub releases, sign the new checksums, and push the Homebrew formula:

```bash
gh workflow run release-platforms.yml --repo devops-infinity/ownpg -f tag=vX.Y.Z
```

Start it right after `cut` ends, and approve the job "Publish the release assets" when GitHub asks. Until it is done, the installers offer files that the release does not have yet. The `gnu` files built here run on glibc 2.35 and newer when `zig` and `cargo-zigbuild` are installed, and the rehearsal stops when one needs a newer glibc. The workflow starts each program it built, except the Apple Silicon one, and compares its version with the tag. When only the publishing failed, run it again with `-f publish_only=true -f run_id=ID`, where ID is the run that holds the built files. It replaces the files of the release, so take the npm package and `server.json` from the release, not from `target/distrib`. `scripts/release.sh resume` leaves a release alone that holds a file under every name built here, so a resume after the workflow does not put the partial Linux set over the full one. The npm package names the oldest glibc its Linux binaries run on, and only the one from the release fits the binaries that users download. Check the package against the signed checksums, then publish it:

```bash
gh release download vX.Y.Z --repo devops-infinity/ownpg --dir target/registry
minisign -V -p minisign.pub -m target/registry/sha256.sum -x target/registry/sha256.sum.minisig
(cd target/registry && sha256sum -c sha256.sum)
npm publish target/registry/ownpg-npm-package.tar.gz --access public
```

Do step 4 in `target/registry` instead of `target/distrib`.

The workflow builds the Linux binaries on `ubuntu-22.04` and `ubuntu-22.04-arm`, because they have to run on glibc 2.35. GitHub retires both runners on April 17, 2027, and lets their jobs fail on purpose on March 23, March 30, April 6, and April 13, 2027. Before that, move these jobs to `ubuntu-24.04` runners with an `ubuntu:22.04` container, which keeps glibc 2.35. Both macOS binaries are built on `macos-15-intel`, so no step may run the Apple Silicon one there.

### 4. Publish to the MCP Registry

Do this by hand after the release. The browser login (`mcp-publisher login github` on its own) grants only your personal namespace, so it cannot publish `io.github.devops-infinity/ownpg`. Log in with a token instead:

1. Create a classic token with only `read:org` and a short expiry: <https://github.com/settings/tokens/new?scopes=read:org&description=mcp-registry-publish>
2. Copy it, run these lines, and paste the token when `read` waits for it. It is not shown, and it stays out of the command line and the shell history:

   ```bash
   cd target/distrib
   read -rs MCP_GITHUB_TOKEN && export MCP_GITHUB_TOKEN
   mcp-publisher login github
   mcp-publisher publish
   unset MCP_GITHUB_TOKEN
   ```

3. Delete the token on the same GitHub page.

The registry lists the crates.io install only because the crate README shows `mcp-name: io.github.devops-infinity/ownpg`. The Status section of `README.md` carries that line, so keep it.

### 5. Check every channel

```bash
curl -s -A 'ownpg-release-check' https://crates.io/api/v1/crates/ownpg | jq -r .crate.max_version
npm view @devops-infinity/ownpg version --color=false
curl -s "https://registry.modelcontextprotocol.io/v0.1/servers?search=io.github.devops-infinity/ownpg&version=latest" | jq -r '.servers[].server.version'
curl -sL https://raw.githubusercontent.com/devops-infinity/homebrew-tap/main/Formula/ownpg.rb | grep 'version "'
gh release view --repo devops-infinity/ownpg-releases --json tagName --jq .tagName
docker run --rm --platform linux/amd64 ghcr.io/devops-infinity/ownpg:X.Y.Z --version
```

Each one prints the released version. npm's public side can lag a few minutes behind the publish.

Then check the files the way a user does, in an empty folder:

```bash
mkdir -p target/public-check && cd target/public-check
gh release download vX.Y.Z --repo devops-infinity/ownpg-releases
minisign -V -p ../../minisign.pub -m sha256.sum
shasum -a 256 -c sha256.sum
CARGO_HOME="$PWD/home" OWNPG_NO_MODIFY_PATH=1 sh ownpg-installer.sh
home/bin/ownpg version
```

After a deployment, `scripts/smoke.sh -- [base-url]` probes the running server: `/healthz/live`, `/healthz/ready`, the MCP handshake and `tools/list`, the REST tool list and one call, the OpenAPI document, the capabilities, the agent skill, `/metrics`, the Prometheus counters, and, when the loaded groups allow them, `pg_topology`, `pg_backup_list`, and `pg_migration_status`. It reads `OWNPG_BEARER_TOKENS` when the server runs with `--auth bearer`, and it defaults to `http://127.0.0.1:8765`.

## A security release

1. Write the fix in the temporary private repository that GitHub makes for the security advisory, not on a public branch.
2. When `main` holds unreleased work, cut a hotfix from the release tag, as step 1 says.
3. Release it, and open the entry under "Security" in `CHANGELOG.md` with the CVE.
4. Yank the affected versions from crates.io, and take them out of the other channels as the next section says.
5. Publish the GitHub advisory with the fixed version, and send an advisory for `ownpg` or `ownpg-core` to [RustSec](https://github.com/RustSec/advisory-db/blob/main/CONTRIBUTING.md).

## When something goes wrong

- The release stopped part way: make a plan with `scripts/release.sh resume --dry-run -- --version X.Y.Z`, then run the command it prints. It skips every step that already happened and sends the same rehearsed files. Stay on the same commit.
- "the working tree is not clean": commit or stash your changes first.
- "the manifests on main carry A.B.C, not X.Y.Z": the version bump isn't merged yet. Go back to step 1.
- "no full rehearsal of these files is recorded", or a file "changed after it was rehearsed": run `scripts/rehearse.sh` whole on this commit, then make a new plan.
- "tag vX.Y.Z names another commit": the release was tagged on another commit. Check that commit out on a branch, and resume there with `--branch NAME`.
- A target was skipped for a missing cross toolchain: install it and rehearse again. `OWNPG_ALLOW_PARTIAL=1`, set for the rehearsal and for the release, publishes the targets that did build, but the installers still offer every target. A target that fails for any other reason stops the rehearsal, because that's a real build error.
- "the llvm-tools component is missing": run `rustup component add llvm-tools`.
- "npm is not logged in", or npm asks for a one-time password: the bypass token in `~/.npmrc` is missing, expired, or was replaced by `npm login`. Put a bypass token there and resume.
- The MCP Registry answers 403 and names your personal namespace in the message: you logged in through the browser. Log in again with `MCP_GITHUB_TOKEN` set, as in step 4.
- The MCP Registry answers 400: fix `target/distrib/server.json`, check it with `mcp-publisher validate`, and publish again.
- A published version is broken: take it out of every channel, then ship the fix as the next version.
  - npm: `npm deprecate '@devops-infinity/ownpg@X.Y.Z' 'use X.Y.W'`, and `npm dist-tag add @devops-infinity/ownpg@X.Y.W latest` for the earlier version.
  - Homebrew: revert the commit of that version in `devops-infinity/homebrew-tap`.
  - Container: `docker buildx imagetools create -t ghcr.io/devops-infinity/ownpg:latest ghcr.io/devops-infinity/ownpg:X.Y.W`.
  - GitHub: `gh release edit vX.Y.W --latest --repo devops-infinity/ownpg-releases`, so that the installers and `ownpg update` name the earlier version.
  - `CHANGELOG.md`: add `[YANKED]` behind the heading of the version, with the reason.
- For crates.io, when a published version is broken: `scripts/release.sh yank --dry-run -- X.Y.Z` prints a plan, and the command in it yanks the version from both crates. `scripts/release.sh unyank --dry-run -- X.Y.Z` does the same to bring it back. Ship the fix as the next version.
- To try the version bump and every release check without publishing anything: `scripts/release.sh rehearsal -- --patch`. It reverts the bump.
- When a step fails, the script prints the compiler's error lines, then the last 40 lines, and moves the full logs to `target/release-logs/`. The last message names the folder.

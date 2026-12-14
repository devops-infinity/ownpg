# Changelog

All notable changes to this project are documented in this file.

The format follows [Keep a Changelog 2.0.0](https://keepachangelog.com/en/2.0.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [2.0.0] - 2026-12-14

### Added

- `pg_topology` reports the cluster role, standby lag, replication slots, and whether a synchronous failover target exists.
- `pg_backup_list` and `pg_backup_check` list the backups in `output_dir` and prove an archive is readable without restoring it.
- `pg_migration_status` compares versioned .sql files with the applied history in `ownpg_migrations`.
- `GET /metrics/prometheus` serves the process counters in Prometheus text format for a scrape.
- `ownpg skill install --to claude|agents|auto|FOLDER` writes the built agent skill into an AI tool's skills folder, and `serve` installs it at startup unless it is switched off.
- Backup lifecycle: `pg_backup_policy_set`, `pg_backup_status`, `pg_backup_run`, and `pg_restore_rehearsal`, which restores into a scratch database, compares the table count, and drops it.
- Schema lifecycle: `pg_migration_plan`, `pg_migration_apply` with a checksum and fingerprint registry, and `pg_migration_drift`.
- `pg_approval` records a request, a decision, and the list, and a migration can name an approved id.
- `pg_alerts`, `pg_masking_rules`, `pg_sample`, `pg_capacity`, and `pg_compliance_report` add rules, masking, samples, capacity, and a security report.
- `pg_cluster_action` calls the Patroni switchover or failover endpoint with a stated RPO and confirmation.
- `GET /metrics/history` returns the recent counter samples, and `ownpg audit export` writes the audit lines in a time range.
- `ownpg version` prints the version line, the same as `--version`.

### Changed

- `ownpg update` takes `--format text|json` in place of `--json`.
- The installer leaves another installed copy alone when `--dir` or `OWNPG_INSTALL_DIR` is set, and reads cargo's bin directory from `CARGO_HOME`.
- Role creation sends only a SCRAM-SHA-256 verifier.
- The runtime is Rust 1.100.1, with the current rust image, distroless digest, cargo-auditable 0.7.8, cargo-about 0.9.3, and postgres 18.7 in the compose example.
- The system ssh connect, port forward, and session setup are bounded by `connect_timeout`, and a malformed ssh config is reported.
- **Breaking:** the migration read tools `pg_migration_status`, `pg_migration_plan`, and `pg_migration_drift` require a token with `ownpg:host` instead of `ownpg:read`.

### Removed

- `ownpg update --json`; use `ownpg update --format json`.
- The MD5 password path in `pg_role`.

### Fixed

- Masking reads the parse nodes in their real shape, masks an aliased column, and refuses a masked column used outside a plain projection.
- A stored keychain password and a `.pgpass` entry bind to the address actually dialed.
- Write-only mode refuses COPY out, the run-once cache and task ledger are bounded, readiness and connections are capped, and an unknown tool name stops before the cache.
- Migration DDL runs from the bytes that were hashed, a migration directory others can write is refused, a writable pg_upgrade bindir is refused, and the skill staging file is created with `create_new` at 0600.
- Server error text is stripped of control characters and escaped, and a refused libpq setting or an unknown DSN keyword value is never echoed.
- Free-form SQL refuses DO bodies, SET and ALTER SYSTEM grants on settings whose context is not user, a quoted identifier that contains a dot, and pg_temp in pooled mode; large-object and WAL functions count as writes.
- Approvals record the requester and decider, require them to differ, and let one approval authorize exactly one apply.
- The audit records the operation and target for backup, rehearsal, policy, and triage, and detects a truncated tail.
- The pooler reports filter to the database this server serves.
- One `tail_lines` and one atomic private JSON writer replace the duplicates; the subscription stores have caps, and a table URI must exist before it is accepted.

### Security

- The masking, credential-binding, COPY, statement-refusal, and file-permission fixes above close bypasses and unsafe paths.

## [1.0.1] - 2026-12-13

### Fixed

- The TLS connector error mapping that newer compilers report as unreachable is removed, so the lint gate passes on macOS.
- The `homepage` metadata that repeats `repository` is removed, so Cargo no longer reports `redundant_homepage`.
- The verification gate runs the MSRV check through rustup, so it works when the `cargo` on `PATH` is not rustup.

## [1.0.0] - 2026-12-13

### Added

- `ownpg skill` prints the agent skill that teaches an MCP client the tool choice, the safety rules, and every error remedy.
- `ownpg sbom` prints a CycloneDX bill of materials for the locked dependencies.
- `ownpg update` checks the published release and prints the upgrade command, and never upgrades anything itself.
- A REST view of the tools beside the MCP endpoint: `GET /v1/tools`, `GET /v1/tools/{name}`, `POST /v1/tools/{name}`, `GET /v1/openapi.json`, `GET /v1/capabilities`, and `GET /v1/skill`. A failed call returns an RFC 9457 problem body with the same code and remedy as the MCP surface.
- MCP tasks: the host-program tools and `pg_vacuum` run as tasks that a client starts, polls, and cancels.
- Run-once keys: a write tool called with a `run_once_key` returns the first answer when the same key and arguments arrive again.
- A caller policy file, `callers.json` in the data directory, that limits a named caller's tools, calls per minute, and calls per day.
- `GET /metrics`, a JSON snapshot of call, error, refusal, rejection, and in-flight counts.
- CORS for the REST routes, set with `http.allowed_origins`.
- OpenTelemetry spans over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set, beside the metrics.
- `pg_triage`, a bounded read-only set of checks that returns one verdict with the evidence behind it and typed next calls.
- Recovery hints: a failed tool result carries `nextCalls`, the tools that can answer the same question.

### Changed

- `tools/release.sh` pushes the container image to `ghcr.io/devops-infinity/ownpg` under the version and `latest`, as `linux/amd64`, beside the crates, npm, Homebrew, and GitHub release steps. `OWNPG_SKIP_CONTAINER=1` skips it on a host without docker or without a `ghcr.io` login.
- **Breaking:** tool result keys carry new names. `cascades_to` becomes `cascade_targets`, `destructive` becomes `destructive_reason`, `statements` becomes `statement_count`, `open_cursors` becomes `open_cursor_count`, `member_of` becomes `member_roles`, `plan` becomes `plan_steps`, `value` becomes `measured` on a check and `text` on a settings line, `count` becomes `row_count`, `output` becomes `output_path`, and `object` becomes `target`.
- **Breaking:** request arguments carry new names. `pg_index` takes `include_columns` instead of `include`, `pg_type` takes `label` and `new_label` instead of `value` and `new_value`, and the `pg_role` `set_config` argument takes `parameter_value` instead of `value`.
- **Breaking:** the REST tool list reports `isReadOnly`, `isDestructive`, and `tool_count` instead of `readOnly`, `destructive`, and `count`.
- **Breaking:** the profile keys are `http.allow_older_client_sessions` and `audit_keep_file_count` instead of `http.older_client_sessions` and `audit_keep_files`, and the `ownpg health` flag is `--timeout-seconds` instead of `--timeout`.
- **Breaking:** the library exports are `CatalogColumn`, `CatalogConstraint`, `CatalogIndex`, `CatalogTrigger`, `CatalogPolicy`, and `CatalogPartition` instead of the six `*Info` types, `SessionDetails` instead of `SessionInfo`, `HandleStatus` instead of `HandleInfo`, `SessionFactory` instead of `SessionManager`, and `ProcessContext` instead of `Process`. The doctor error names `tried_addresses` instead of `tried`.
- A caller that used an old name from the entries above moves to the new one, with no alias kept.

### Fixed

- A numeric environment value above 4294967295 now stops startup with its variable named, instead of being clamped to the 32-bit maximum.

## [0.1.2] - 2026-09-24

### Added

- The README names the server's MCP Registry entry, `io.github.devops-infinity/ownpg`, which the registry checks before it lists the crates.io package.
- Install steps for the npm package, `npm install -g @devops-infinity/ownpg`.

### Fixed

- The description in `server.json` fits the MCP Registry's 100-character limit.

## [0.1.1] - 2026-09-24

### Added

- `minisign.pub` at the repository root, the public key that checks the minisign signature on each release's `sha256.sum`.

### Fixed

- `ownpg --version` on a crates.io install shows the build date, not `built unknown`.
- A build from a git worktree shows its commit and build date, not `unknown`.
- OwnPG builds for Windows. There, a Unix socket directory as `--host` and `--ssh-transport system` each report that they need macOS or Linux.

## [0.1.0] - 2026-09-24

### Added

- An MCP (Model Context Protocol) server that serves one PostgreSQL database and one schema, over stdio by default or over Streamable HTTP with `--http`.
- Three access modes, `read-only` (the default), `write-only`, and `read-write`, set with `--mode`.
- Statement checking with PostgreSQL's own parser: a statement the access mode does not allow, a statement that names an object outside the served schema, and a call carrying more than one statement are refused.
- `SELECT ... FOR UPDATE` and transaction-scoped advisory locks count as writes, and write-only mode refuses a `SELECT` that returns rows.
- A confirmation gate for destructive statements, answered with `confirm: true` or an MCP elicitation prompt, and bound to the statement, the caller, and the host, port, database, and schema for 300 seconds.
- `dry_run` on the write tools, which shows the exact statement and every object a `DROP ... CASCADE` would also drop.
- A `DROP ... CASCADE` that would reach outside the served schema is refused.
- The default read tools: `pg_list_objects`, `pg_describe`, `pg_run_query`, `pg_count`, `pg_explain`, `pg_health`, and `pg_doctor`.
- Write and transaction tools that load in `write-only` and `read-write` modes.
- Five optional tool groups, loaded with `--tools`: `ddl`, `roles`, `maintenance`, `monitoring`, and `host`.
- Paged reads: 100 rows by default, up to 1,000 with `row_cap`, and a cursor for the next page.
- `json` and `jsonb` cells returned as JSON values, unless a number in them would lose precision or a key repeats.
- Transaction handles through `pg_transaction`. A handle rolls back after 60 seconds without a call (`handle_expiry_seconds`) or 300 seconds after it begins (`transaction_timeout_seconds`).
- A `COMMIT` cut off by a dropped connection reports whether the transaction committed or rolled back. `commit.outcome_unknown` comes back, with the transaction ID, only when the server gives no answer.
- Host-program tools that run the PostgreSQL programs on the host and write into `--output-dir`: `pg_dump`, `pg_dumpall_globals`, `pg_restore`, `pg_basebackup`, and `pg_upgrade_check`.
- `pg_restore` runs as one transaction by default.
- `pg_restore` adds `--if-exists` when `clean` is set, unless `if_exists` is `false`.
- `pg_dumpall_globals` leaves role password hashes out unless `no_role_passwords` is `false`.
- `pg_role` hashes a password with the server's `password_encryption` method before sending it.
- `pg_activity`, `pg_locks`, and `pg_top_queries` show `?` for every literal in statement text and withhold a statement that mentions a password, secret, or credential.
- `pg_list_objects` lists publications and event triggers, `pg_replication` reports what each publication covers, and `pg_privileges` lists default privileges with `list_defaults`.
- Resource templates `postgres://{database}/{schema}` and `postgres://{database}/{schema}/{table}`, listed 1,000 per page with a cursor.
- Three prompts: `diagnose_slow_query`, `review_indexes`, and `plan_column_change`.
- Three HTTP authentication modes: `none` (loopback only), bearer token, and OAuth, set with `--auth`.
- In OAuth mode, an outage of the key endpoint answers `503` with `Retry-After`.
- A per-caller HTTP rate limit of 300 requests a minute by default, set with `OWNPG_RATE_LIMIT_PER_MINUTE`, where `0` turns it off.
- `/healthz/live` and `/healthz/ready`, and `ownpg health`, which asks a running HTTP server whether it is ready and exits 0 or 1.
- A container image whose health check runs `ownpg health`.
- `docker-compose.yml`, an example deployment with PostgreSQL on an internal network and Docker secrets.
- OpenTelemetry metrics over OTLP/HTTP in HTTP mode when `OTEL_EXPORTER_OTLP_ENDPOINT` is set: `ownpg.calls`, `ownpg.refusals`, `ownpg.call.duration`, `ownpg.open_handles`, `ownpg.audit.dropped`, `ownpg.audit.degraded`, `ownpg.http.rejections`, `db.client.connection.count`, `db.client.connection.max`, and `db.client.connection.pending_requests`.
- `result_text` (`full` by default, or `summary`), which replaces the text copy of a long tool result with one line.
- A strict-role check that refuses to start on a superuser, an `rds_superuser` member, or a role with `BYPASSRLS`, on by default in HTTP mode and controlled with `--strict-role`.
- Connections over TCP, a Unix socket, or an SSH bastion host, with the in-process SSH client or the system `ssh` command selected by `--ssh-transport`.
- TLS with the libpq `sslmode` values and `--sslrootcert`, which also takes `system` for the platform trust store.
- An append-only, hash-chained audit log, on by default, checked with `ownpg audit verify`, and controlled with `--no-audit` and `--audit-path`.
- `audit_on_failure` (`refuse-writes` by default, or `refuse-all` or `continue`), which decides what runs while the audit log can't be written; a gap marker in the chain counts the lines that were lost.
- `audit_keep_days` (366 by default), which removes closed audit files of the same profile after that many days and records each removal in the chain.
- An audit line for every transaction handle the server closes on its own: after its idle expiry, at `transaction_timeout_seconds`, when its connection drops, and at shutdown.
- `ownpg doctor`, a connection and settings check with text or JSON output.
- `ownpg config`, connection-profile management with OS-keychain storage for passwords and SSH passphrases.
- `keychain_scope`: `file` (the default) binds a stored secret to the profile file and the server, and `target` binds it to the server alone.
- `ownpg man`, a manual page for the whole tool or one subcommand.
- `ownpg completions`, shell completion scripts for bash, elvish, fish, powershell, and zsh.
- `--log-file`, which also writes logs to a file rotated daily with the newest eight kept, and `--log-format text|json`.

[Unreleased]: https://github.com/devops-infinity/ownpg/compare/v2.0.0...HEAD
[2.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v2.0.0
[1.0.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v1.0.1
[1.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v1.0.0
[0.1.2]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.2
[0.1.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.1
[0.1.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.0

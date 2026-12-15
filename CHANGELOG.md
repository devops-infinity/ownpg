# Changelog

All notable changes to this project are documented in this file.

The format follows [Keep a Changelog 2.0.0](https://keepachangelog.com/en/2.0.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [3.0.0] - 2026-12-15

### Added

- `pg_backup_run`, `pg_restore_rehearsal`, `pg_cluster_action`, and `pg_masking_rules` set take `dry_run: true`.
- Write tools advertise `run_once_key` under `properties` in their input schema.
- `ownpg serve --help` and the manual page list `OWNPG_SKILL_AUTO_INSTALL`.

### Changed

- **Breaking:** `pg_masking_rules` with `operation: set` is destructive, takes `dry_run: true`, and needs `confirm: true`; an empty column list clears the rules only after the same confirmation.
- **Breaking:** write-only mode does not load `pg_dump`, `pg_dumpall_globals`, `pg_basebackup`, or `pg_backup_run`, and `pg_copy` direction out is refused there.
- **Breaking:** `pg_migration_plan` and `pg_migration_apply` return `statement_kinds` in place of `statement_kind`; plan lists every statement kind, and apply runs a multi-statement file and its registry row in one transaction while refusing a statement that cannot run inside a transaction before anything runs.
- **Breaking:** the `ownpg-core` public API changed: error variants carry a reason and optional file context, and tool argument and result structs gained new fields.
- **Breaking:** `audit_keep_file_count` defaults to 30 closed files per profile, so older closed audit files beyond the cap are removed at startup.
- Dump tools and `pg_upgrade_check` report `readOnlyHint: false`.
- A loopback address or Unix socket logs no TLS warning.
- `confirmation.required` names only the tool as the operation, carries the reason in its own field, and offers `dry_run` only when the tool accepts it.
- Configuration errors name the flag and environment variable that set the value, and schema errors name the field rather than `arguments`.
- The agent skill gives one rule for migrations: versioned files use `pg_migration_apply`, and the DDL tools are for changes without a migration file.

### Fixed

- Masking rules apply to `pg_copy` out and `RETURNING` results from the write tools, and dumps refuse while rules exist.
- `pg_dump`, `pg_dumpall_globals`, and `pg_basebackup` are no longer marked read-only.
- `pg_migration_plan` and `pg_migration_apply` accept files with multiple statements.
- A bad migration file returns a statement error with its file name and no SQL text.
- `pg_count` names the `table` argument when the table is missing.
- `pg_backup_run` and `pg_restore_rehearsal` check their preconditions before asking for confirmation.

## [2.0.1] - 2026-12-15

### Added

- `ownpg sbom` emits CycloneDX 1.7 with tool metadata, license ids for every component, and the dependency graph.
- Releases publish the CycloneDX 1.7 SBOM as `ownpg.cdx.xml`.

### Changed

- Release archives carry `THIRD_PARTY_NOTICES` in place of `THIRD-PARTY.txt`.

### Fixed

- Third-party notices exclude the project's own crates and dev-only dependencies, and each entry names its SPDX id, copyright, source URL, and direct or transitive position.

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
- `pg_alerts` evaluates the alert rules against the database.
- `pg_masking_rules` reads or sets the column masking rules.
- `pg_sample` samples rows from a table with masking applied.
- `pg_capacity` reports sizes, connections, and the oldest transaction.
- `pg_compliance_report` reports the security-relevant settings and their state.
- `pg_cluster_action` calls the Patroni switchover or failover endpoint with a stated RPO and confirmation.
- `GET /metrics/history` returns the recent counter samples.
- `ownpg audit export` writes the audit lines in a time range.
- `ownpg version` prints the version line, the same as `--version`.

### Changed

- `ownpg update` takes `--format text|json`.
- The installer leaves another installed copy alone when `--dir` or `OWNPG_INSTALL_DIR` is set.
- The installer reads cargo's bin directory from `CARGO_HOME`.
- SSH connect, port forward, and session setup are bounded by `connect_timeout`.
- A malformed SSH config is reported.
- **Breaking:** the migration read tools `pg_migration_status`, `pg_migration_plan`, and `pg_migration_drift` require a token with `ownpg:host` instead of `ownpg:read`.
- **Breaking:** concurrent HTTP connections default to 256 instead of unlimited, and `/healthz/ready` is limited to 600 requests per minute per client instead of unlimited.
- **Breaking:** free-form SQL refuses `DO` bodies; create the routine with `pg_routine` and call it, or send each statement in its own call.
- **Breaking:** `ALTER TABLE ... DISABLE ROW LEVEL SECURITY` and `ALTER TABLE ... NO FORCE ROW LEVEL SECURITY` require confirmation.
- **Breaking:** `pg_grant` refuses `SET` or `ALTER SYSTEM` on a setting whose context is not `user`.
- **Breaking:** a quoted identifier that contains a dot is refused, because it cannot be checked against the served schema.
- **Breaking:** `pg_temp` relations are refused in pooled mode.
- **Breaking:** an approval must be decided by a principal different from the one that requested it.
- **Breaking:** an approval authorizes exactly one apply.
- **Breaking:** a migration directory that group or other users can write is refused.
- **Breaking:** `pg_upgrade_check` refuses a bindir that group or other users can write.
- **Breaking:** a keychain password saved before this release must be stored again when `hostaddr` is set.

### Removed

- **Breaking:** `ownpg update --json`; use `ownpg update --format json`.
- **Breaking:** the MD5 password path in `pg_role`; role creation sends only a SCRAM-SHA-256 verifier, so use a server with `password_encryption = scram-sha-256`.

### Fixed

- Masking masks an aliased column and refuses a masked column used outside a plain projection.
- A stored keychain password and a `.pgpass` entry bind to the address actually dialed.
- Write-only mode refuses `COPY` that returns rows.
- The run-once cache holds at most 4,096 entries.
- The task ledger holds at most 1,024 owned tasks.
- An unknown tool name is refused before the run-once cache is read.
- A migration applies the exact bytes that were hashed.
- The skill staging file is created with mode 0600.
- Server error text is stripped of control characters and escaped.
- A refused libpq setting or an unknown DSN keyword value is never echoed.
- Large-object and WAL functions count as writes.
- Approvals record the requester and the decider.
- The audit records the operation and target for backup, rehearsal, policy, and triage.
- A truncated audit log tail is detected.
- The pooler reports filter to the database this server serves.
- The MCP subscription stores are capped at 1,024 older-client subscriptions, 64 per peer, and 256 sinks.
- A table URI must exist before it is accepted.

### Security

- Bypasses in column masking, credential binding, `COPY` in write-only mode, SQL statement refusal, and file-permission checks are closed.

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

- The release script pushes the container image to `ghcr.io/devops-infinity/ownpg` under the version and `latest`, as `linux/amd64`, beside the crates, npm, Homebrew, and GitHub release steps. `OWNPG_SKIP_CONTAINER=1` skips it on a host without docker or without a `ghcr.io` login.
- **Breaking:** tool result keys carry new names. `cascades_to` becomes `cascade_targets`, `destructive` becomes `destructive_reason`, `statements` becomes `statement_count`, `open_cursors` becomes `open_cursor_count`, `member_of` becomes `member_roles`, `plan` becomes `plan_steps`, `value` becomes `measured` on a check and `text` on a settings line, `count` becomes `row_count`, `output` becomes `output_path`, and `object` becomes `target`.
- **Breaking:** request arguments carry new names. `pg_index` takes `include_columns` instead of `include`, `pg_type` takes `label` and `new_label` instead of `value` and `new_value`, and the `pg_role` `set_config` argument takes `parameter_value` instead of `value`.
- **Breaking:** the REST tool list reports `isReadOnly`, `isDestructive`, and `tool_count` instead of `readOnly`, `destructive`, and `count`.
- **Breaking:** the profile keys are `http.allow_older_client_sessions` and `audit_keep_file_count` instead of `http.older_client_sessions` and `audit_keep_files`, and the `ownpg health` flag is `--timeout-seconds` instead of `--timeout`.
- **Breaking:** the library exports are `CatalogColumn`, `CatalogConstraint`, `CatalogIndex`, `CatalogTrigger`, `CatalogPolicy`, and `CatalogPartition` instead of the six `*Info` types, `SessionDetails` instead of `SessionInfo`, `HandleStatus` instead of `HandleInfo`, and `SessionFactory` instead of `SessionManager`. The doctor error names `tried_addresses` instead of `tried`.
- A caller that used an old name from the entries above moves to the new one, with no alias kept.

### Fixed

- A numeric environment value above 4294967295 now stops startup with its variable named, instead of being clamped to the 32-bit maximum.

## [0.1.2] - 2026-09-24

### Added

- The MCP Registry lists the crates.io package under `io.github.devops-infinity/ownpg`.
- OwnPG installs from npm with `npm install -g @devops-infinity/ownpg`.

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

[Unreleased]: https://github.com/devops-infinity/ownpg/compare/v3.0.0...HEAD
[3.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v3.0.0
[2.0.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v2.0.1
[2.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v2.0.0
[1.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v1.0.0
[0.1.2]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.2
[0.1.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.1
[0.1.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.0

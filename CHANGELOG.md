# Changelog

All notable changes to this project are documented in this file.

The format follows [Keep a Changelog 2.0.0](https://keepachangelog.com/en/2.0.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed

- The tests of the release scripts no longer read the release settings of the caller, so the tag push of a release with `OWNPG_ALLOW_PARTIAL=1` passes the gate.

## [4.0.0] - 2026-12-22

### Added

- `ownpg skill install` and the startup install also cover Command Code: `--to commandcode` writes `~/.commandcode/skills`.
- `ownpg skill auto-install on`, `off`, and `status` set and show the switch for the startup install. `status --format json` prints it as JSON and names what decides it.
- `.ownpg-skill-build` beside the skill folder records the version that wrote the skill and the SHA-256 of its text. An older build keeps a copy that a newer build wrote and says so.
- `ownpg doctor` reports the skill switch and each installed copy: current, missing, differs, newer, or link.
- The error code `skill.refused`.
- The error codes `run_once.full`, for a call that did not run because the server holds 4,096 `run_once_key` values, and `source.refused`, for a REST request whose `Host` or `Origin` is not accepted.
- `pg_privileges` takes `confirm: true`, which `apply_template` asked for and could not accept.
- The audit log records the version and checksum of an applied migration, the approval that was requested or decided, the masked columns, and the cluster action.
- `--color auto|always|never` on every command. It also rules the help and the usage errors, and `NO_COLOR`, `CLICOLOR_FORCE`, and `TERM=dumb` are honored.
- `ownpg version --format json`.
- Help pages with examples, options in named groups, commands grouped by task, and one line per option with `-h`. The manual page has an EXAMPLES section.
- `ownpg audit export --out` says how many records it wrote, and an export with no match says so on stderr.
- `pg_explain_write` measures a statement that changes data and rolls it back. It needs the write scope and `confirm: true`.
- The settings `allow_masking_changes` and `require_migration_approval`, both off by default. The second one makes an approval a condition for `pg_migration_apply`.

### Changed

- **Breaking:** the text output of every command has a new shape: a report with sections, numbered problems, and a result line, aligned settings, and one form for a change. JSON output keeps its shape, and exit codes and streams stay as they were, except that `ownpg audit verify` exits 2 for a file it cannot open. A script that read the text of `doctor`, `config show`, `config path`, `version`, or `update` moves to `--format json`, and one that read `health` or `skill install` moves to the exit code.
- **Breaking:** an error on stderr reads `error:`, `cause:`, `tried:`, `fix:`, `code:`. The labels `caused by:` and `try:` are gone, and a usage error has the same shape and a code. A script that matched a label reads the `code:` line or the exit code.
- **Breaking:** `ownpg version` prints a record. Read `ownpg version --format json`, or `ownpg --version`, which still prints one line.
- **Breaking:** `pg_masking_rules` only reads the rules, takes no argument, and loads in every mode. `pg_masking_rules_set` replaces them and loads only when the operator sets `allow_masking_changes`. Without that setting, edit `masking.json` in the data directory.
- **Breaking:** masking is an allow-list. A masked column may only be a plain output column of the outermost SELECT or RETURNING, under its own name. It is refused in expressions, conditions, joins, sorting, grouping, DISTINCT, aliases, INSERT sources, routines, and definitions, also when the name stays the same, and in a migration file. The filter of an UPDATE or DELETE may compare it with a literal by `=`. `ON CONFLICT` may name it in a plain list of columns, with DO NOTHING or a DO UPDATE that neither tests it nor copies it to another column. Rewrite other statements to select the column under its own name and to filter on a column no rule covers.
- **Breaking:** an approval for a migration is bound to the checksum of its file. `pg_approval` takes `checksum`, and `pg_migration_apply` refuses an approval that names no checksum or another one. Request a pending approval again.
- **Breaking:** `pg_explain` with `analyze: true` refuses a statement that writes, in every mode. Use `pg_explain_write`.
- **Breaking:** the caller policy in `callers.json` also rules the MCP resources, prompts, completions, and subscriptions, and they count against its budget. A caller with a `tools` list needs the tools behind them: `pg_list_objects` for the schema resource, `pg_describe` for a table, and the tools each prompt works with.
- **Breaking:** `ownpg skill install` with a named target refuses to replace different content, and says whether a newer build wrote it. Pass `--force` to replace it.
- **Breaking:** `ownpg skill install --to auto` and the startup install write only for a tool whose own folder exists. With none, nothing is written, and `~/.claude` is no longer created. Name the tool, as in `--to claude`, to create its folder.
- **Breaking:** `OWNPG_SKILL_AUTO_INSTALL=on` wins over a switch file that says off. Unset the variable to let the file decide.
- **Breaking:** the skill install refuses a symbolic link at the tool folder or its `skills` folder too, not only at the skill's own folder and file. Pass the real path of the skills folder to `--to`.
- **Breaking:** the `ownpg-core` skill API changed. `skill::install` takes `SkillInstallOptions` and returns one `Result` per folder, `SkillTarget::Client` replaces `Claude` and `Agents`, `SkillChange` has the case `KeptNewer`, and `SkillInstall` has new fields. `SkillInstall::describe` is gone: build the text from `file` and `change`.
- **Breaking:** `/v1` and `/metrics` refuse a `Host` or `Origin` outside `OWNPG_ALLOWED_HOSTS` and `OWNPG_ALLOWED_ORIGINS`, as `/mcp` already did. A scraper that uses another host name needs that name in the list.
- **Breaking:** SQL that calls `query_to_xml` and its family, `ts_stat`, `ts_rewrite`, `crosstab`, `connectby`, `xpath_table`, any `dblink` function, or a function that reads a logical replication slot is refused in every mode. `nextval`, `setval`, and functions that change replication, backup, statistics, or cache state count as writes. A call in dot notation, such as `x.pg_sleep`, counts as the same call. Run the refused functions with another client, and use a write mode for the ones that count as writes.
- **Breaking:** `pg_explain` refuses `sql` that carries options of EXPLAIN, such as `(ANALYZE) SELECT 1`. Pass the statement alone, and the options as arguments of the tool.
- **Breaking:** a `pg_restore` that started and ended without a clear answer reports `commit.outcome_unknown` instead of `subprocess.failed`, and its `run_once_key` stays held. Check the database before a retry, and retry with a new key. The message of `commit.outcome_unknown` no longer speaks of a lost connection.
- **Breaking:** a repeat with a finished `run_once_key` needs the scope of the tool and spends the budget of its caller. Grant that scope to a token that repeats a call.
- **Breaking:** a write to a system catalog or to `pg_settings` is refused, and a `GRANT`, `COMMENT`, `CREATE TYPE`, `CREATE TRIGGER`, or `CREATE EXTENSION` that names another schema is refused in a migration file. Run such a statement with another client, or serve that schema.
- **Breaking:** `pg_copy` direction out, and a write statement that ends in a SELECT, need the `ownpg:read` scope. `pg_migration_apply` needs the scope of every statement in the file. Add the scope to the token, such as `ownpg:roles` for a file with a `GRANT`.
- **Breaking:** only `pg_approval` writes the `ownpg_approvals` table. A routine that names it, a rename to it, and a `pg_restore` that would bring it back are refused. Name the other tables in `tables` for such a restore.
- **Breaking:** while masking rules exist, a refused read answers with `statement.refused` instead of `argument.invalid`; `pg_explain` refuses a masked condition without `analyze` too; `pg_stat_activity`, `pg_stat_statements`, `pg_prepared_statements`, `pg_cursors`, and the `pg_stats` family are refused in SQL; a PL/pgSQL body with EXECUTE, `*`, or a row variable is refused; and a server error about a table with a masked column comes back as its SQLSTATE and a fixed text. Match on `statement.refused`, and use `pg_activity`, `pg_top_queries`, or `pg_describe` in place of the refused views.
- **Breaking:** the rest of the `ownpg-core` API changed. `Server::answer` and `Server::answer_to_the_end` replace `call`, `run_once_check`, `run_once_settle`, and `run_once_abandon`. `prompts::list_prompts` and `resources::list_templates` take a filter for the caller's tools. `MaskingSetArgs` replaces `MaskingArgs`. `run_once::Claim` has the cases `OutcomeUnknown` and `Full`. `Settings`, `ProfileEntry`, `ApprovalArgs`, `ApprovalRow`, `ApprovalResult`, `Classification`, `Gatekeeper`, and `PrivilegesArgs` have new fields, so code that builds one has to set them.
- The MCP hints of `pg_delete`, `pg_backend`, and `pg_cluster_action` say that a repeat has a further effect, and those of `pg_privileges` say that it is destructive (`destructiveHint: true`).
- A `DELETE` or `UPDATE` whose WHERE clause names no column needs confirmation.
- The agent skill is now under 5,000 characters.
- `scripts/verify.sh` checks the Markdown files with `~/.claude/scripts/check_banned_words.py` and stops when that script lists no words. Without the script it warns and goes on.
- `scripts/rehearse.sh` reuses a gate pass recorded for the same clean tree.
- `scripts/release.sh` reads the version of a built binary from `ownpg version --format json`.
- `ownpg skill install --dry-run` prints `Would create` or `Would replace`, and the file.
- A startup replacement logs the file, the reason, and how to switch it off.
- `scripts/release.sh` has named steps. `cut`, `resume`, `yank`, and `unyank` run only from a plan: `--dry-run` prints it with an id, and `--approve ID` runs it once.
- `scripts/rehearse.sh` has two steps, `end-to-end` and `artifacts`. The second one builds and tests every file a release sends, and `scripts/release.sh cut` sends only those files, so a target that does not build stops the work before anything is public. On Linux, `OWNPG_ALLOW_PARTIAL=1` leaves out the macOS and Windows ARM64 targets, and `release-platforms.yml` builds them after the release.
- `scripts/release.sh` commits nothing. The version bump of a hotfix branch is made with `prepare` and committed before the gate.
- The development scripts run on a newer kit: a test step that ran nothing fails, a step that publishes without approval is stopped, and `--last` shows the last result of a script.
- The agent skill grants read-only tools only, says what to do when the server is not there, asks before `pg_restore_rehearsal`, and hands the creation and removal of a local database to the `postgres-databases` skill.

### Fixed

- Text from a file or a server can no longer color, move, or reorder the terminal output of `ownpg`: control characters and direction marks are removed before it is printed.
- `ownpg audit verify` on a file that cannot be opened says so, with the code `config.unreadable` and exit code 2. It called the log tampered with before.
- `pg_masking_rules` no longer shows the data directory to a caller over HTTP.
- After `commit.outcome_unknown` a `run_once_key` stays held, so a retry cannot write twice. A call that stops before it answers holds its key too.
- A statement that touches no table with a masked column is no longer limited by masking: a literal that equals the name of a rule, a column with the name of its table, `RETURNING now()`, and a CTE or `UNION ALL` that keeps the names all run.
- A masked value no longer leaves through an error message, a row estimate, a function in dot notation, a `SELECT *` used as a value, a renamed CTE column, or a view and routine from before the rule.
- A caller policy file that cannot be reached stops the server. It started without limits before.
- `pg_approval` reads its answer from the write itself, so a connection that drops after the commit no longer looks like a failure that is safe to repeat.
- A migration that fails no longer uses up its approval.
- `pg_migration_plan` takes the checksum, the statement kinds, and the summary from one read of the file.
- A call that runs as a task honors its `run_once_key`.
- A write cut off by a lost connection, and a cluster action that Patroni never answered, report `commit.outcome_unknown` instead of a plain failure.
- A REST caller that hangs up no longer leaves a write without an audit line or a key that says "still running" for a day. The statement is cancelled, and the call is finished and audited.
- `pg_backup_run` removes only its own dumps. A file such as `ownpg-backup-before-upgrade.dump` no longer counts, which could remove the dump the run had just taken.
- `pg_restore_rehearsal` ignores the operator's `.psqlrc`, and the backup programs never wait for a password prompt.
- `pg_backup_status` and `pg_backup_list` find the newest backup in a directory with more than 200 items.
- `pg_migration_apply` records the schema fingerprint in the same transaction as the migration, so it no longer reports a failure after the migration was committed.
- `pg_trigger` and `pg_policy` can drop a trigger or a policy. The table name was read as a schema outside the served one.
- A call that the caller policy refuses is audited as refused.
- A bad command-line value points at `--help` instead of a tool schema, and `ownpg doctor` and the manual page no longer print internal names.
- A failed release prints the compiler errors first and keeps its logs under `target/release-logs/`.
- `scripts/rehearse.sh` gives the server a home with a `.claude` folder, so the skill install case can pass.
- One skills folder that cannot be written no longer stops the skill install for the other AI tools.
- A failed skill write leaves no staging file, and a replaced copy keeps its file mode.
- The agent skill no longer says that a `pg_delete` retry after a timeout does no harm.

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

[Unreleased]: https://github.com/devops-infinity/ownpg/compare/v4.0.0...HEAD
[4.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v4.0.0
[3.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v3.0.0
[2.0.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v2.0.1
[2.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v2.0.0
[1.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v1.0.0
[0.1.2]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.2
[0.1.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.1
[0.1.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.0

# Operations

## Running the server

- `ownpg serve` serves MCP over stdio. A local MCP client starts it and stops it. Ctrl-C stops it, and SIGTERM and a closed terminal (SIGHUP) stop it the same way; a server started with `nohup` ignores the closed terminal. The shutdown drains the service for up to a second, then closes the audit log.
- `ownpg serve --http` serves MCP at `/mcp`, the REST routes under `/v1`, health at `/healthz/live` and `/healthz/ready`, and the OAuth protected-resource metadata. The default bind is `127.0.0.1:8765`.
- `ownpg` with no subcommand is the same as `ownpg serve`.
- `ownpg health` asks `/healthz/ready` and exits 0 when the server is ready and 1 when it is not. `--format json` gives a program the same answer. `--live` checks only that the process answers.

## Connecting clients

- A local client starts `ownpg serve --database NAME --user ROLE` as a child process. One entry covers the whole server, because most tools take `database` and `schema`; an entry per project gives each project its own default.
- A remote client connects to `http://HOST:PORT/mcp` and sends a bearer token or an OAuth token.
- The same tools answer over REST. `GET /v1/tools` lists them, and `POST /v1/tools/{name}` calls one with a JSON object body.
- `GET /v1/skill` returns the agent skill, and `ownpg skill` prints it on the command line.
- `GET /v1/prompts/NAME` returns the worked plan of a job, such as `restore_after_loss`, for a client that has no prompts. The resource `ownpg://prompts/NAME` holds the same text.

## The agent skill

- `ownpg skill` prints the built skill. `ownpg skill install` writes it into the skills folder of each AI tool on this machine: Claude Code, the tools that read `~/.agents/skills`, and Command Code. `--to` names one of them or an absolute skills folder.
- `serve` and `ownpg` with no command install the skill at startup for each tool whose folder exists, so a client reads it on its next start without an MCP connection. `ownpg skill auto-install off` turns that off, and `OWNPG_SKILL_AUTO_INSTALL` wins over that switch.
- After an upgrade the new build replaces the copy that is there, also an edited one. An older build that still runs somewhere keeps the newer copy and logs a warning.
- `ownpg doctor` shows the state of each copy. [Configuration](configuration.md) lists every target, the switch, and the build record.

## Authentication

- `--auth none` is allowed only while the bind address stays on the loopback interface.
- `--auth bearer` needs a token from `OWNPG_BEARER_TOKENS_FILE` or `OWNPG_BEARER_TOKENS`. Each line holds the token, the grant, and an optional name. A line that cannot be used is left out, and a file that other users can read still serves; the log names both, never with the token itself. Run `chmod 600` on the file. The file is read again when it changes: a new token works and a removed one stops at the next request, without a restart. A file that cannot be read, or that is gone, leaves the last good list in force.
- `--auth oauth` checks a JSON Web Token against the issuer's key set from `OWNPG_OAUTH_JWKS_URL` and the audience in `OWNPG_OAUTH_AUDIENCE`.
- A tool whose scope the token does not grant is refused before it runs. Over REST every refusal is a problem body with its own code: 401 `token.missing` or `token.invalid`, 403 `scope.insufficient`, 413 `request.too_large`, 415 `request.media_type`, and 429 `rate.limited`.

## Limits that protect the listener

- OwnPG does not limit how many requests a caller sends. Set such a limit in the reverse proxy, such as Caddy, when the server is public.
- The request body cap is 1 MiB. `OWNPG_BODY_CAP_BYTES` sets another value.
- `/mcp` admits the bind address, the public URL, and every local address or name, and refuses a public `Host` or `Origin` that is not listed, which blocks DNS-rebinding requests. With a token, `/v1` and `/metrics` admit any `Host` and `Origin` by default; with `--auth none` they follow the same rule as `/mcp`. `OWNPG_ALLOWED_HOSTS` and `OWNPG_ALLOWED_ORIGINS` admit only the named values, on all of these routes; REST then refuses with a 403 and the code `source.refused`. The health routes answer any host.
- `OWNPG_TRUSTED_PROXIES` names the proxies whose forwarded client address is trusted.
- `OWNPG_MAX_CONNECTIONS` caps concurrent connections at 256 by default. A connection beyond the cap waits until another one ends; it is not refused. When all are in use for 2 seconds, `pg_doctor` and the log say so.
- Failed sign-ins are limited to 300 a minute per address, so a token guess cannot run at full speed. A good token from that address still works.

## Long-running tasks

When a client declares the tasks extension (`io.modelcontextprotocol/tasks`), the long tools run as MCP tasks: `pg_dump`, `pg_dumpall_globals`, `pg_restore`, `pg_basebackup`, `pg_upgrade_check`, `pg_upgrade`, `pg_copy_objects`, `pg_backup_run`, `pg_restore_rehearsal`, `pg_migration_apply`, and `pg_vacuum`. The call returns a task id with a two second poll interval. The work has no time limit of the task itself, and its result is kept for one hour after its end, the client polls `tasks/get`, and `tasks/cancel` stops the work: the program is ended, an open transaction is rolled back, and a database made for the call is dropped. `pg_upgrade` with `operation: run` is the one exception. It can be cancelled until `pg_upgrade` starts, and then it runs to its end, because a half-moved data directory is worse than a late answer. Only the caller that started a task can read or cancel it. A client that does not declare the extension gets the same call as a normal, blocking tool result.

## Health and readiness

- `/healthz/live` answers as long as the process runs.
- `/healthz/ready` answers 200 only while PostgreSQL is reachable. It stays 200 while every pooled connection is busy, and while the database does not exist yet, and the text says so. With OAuth it also needs the key endpoint. Under `audit_on_failure = refuse-all` it also needs a writable audit log.
- The container image uses `ownpg health` as its health check.

## Metrics

With `OTEL_EXPORTER_OTLP_ENDPOINT` set, or `otel_endpoint` in the `http` table of the profile, OwnPG sends OpenTelemetry metrics over OTLP/HTTP every 30 seconds, and exports tracing spans over OTLP/HTTP to the same endpoint at `/v1/traces`. The metrics are: tool calls, refusals, call duration, open handles, dropped audit lines, refused HTTP requests, and the connection pool (`db.client.connection.count`, `.max`, and `.pending_requests`).

`GET /metrics` returns a JSON snapshot of the process counters behind the same authentication as the rest of the HTTP surface: calls, errors, refusals, refused HTTP requests, and calls that are still running. `GET /metrics/prometheus` returns the same counters as Prometheus text for a scrape. The same numbers are also pushed over OTLP when an endpoint is set. `GET /metrics/history` returns the last 200 samples of those counters.

The REST routes and `/mcp` answer CORS for a local origin, or for the origins named in `OWNPG_ALLOWED_ORIGINS` when it is set, including the preflight request. They carry no CORS header for any other origin.

`ownpg sbom` prints a CycloneDX 1.7 bill of materials read from the lockfile built into the binary. It carries tool metadata, one component per locked crate with its package URL, version, SHA-256 hash where the lockfile has one, and SPDX license, plus the dependency graph. The license data comes from the build's crate metadata embedded beside the lockfile.

## The audit log

- The log lives in the data directory that `ownpg config path` prints, unless `--audit-path` names a file. `--no-audit` turns it off.
- Each line chains to the line before it. `ownpg audit verify FILE` checks the chain and names the first line that breaks it.
- Beside the open log, a hidden `.audit.jsonl.head` file holds the hash of its last line, so a removed tail is caught as well. A log with no head file verifies its links only. Lines after the last checkpoint are named and verify by their links.
- The open file is closed once its first line is a day old, and a closed file is removed after 7 days, so no line gets much older than 8 days. Both happen at the start and once an hour, also without a call and also on a full disk. `audit_keep_file_count` keeps at most 30 closed files per profile by default. `audit_keep_days` sets another number of days and `audit_keep_file_count` sets another cap; `0` turns each limit off, and without a limit in days a file closes by size only.
- While the log cannot be written, every tool keeps working. Each answer that changed something says in `notes` that the change is not in the audit log, and why. Once a line can be written again, a gap line counts what is missing: `dropped` lines, of which `dropped_changes` changed something. The chain verifies with it.
- `audit_on_failure` set to `refuse-writes` refuses the tools that can change something while the log cannot be written, and `refuse-all` refuses every tool. With either, a server without a writable log refuses every tool over stdio and does not start over HTTP.
- The log holds statement hashes and decisions, not row values.
- `ownpg audit export --file LOG [--since T] [--until T] [--out FILE]` writes the records inside an RFC 3339 range, with both bounds parsed as instants. `--file -` reads stdin. The file of `--out` is private to its owner, and an audit log is never replaced.

## Failures and interruptions

OwnPG says when something of its own fails, was damaged, was lost, or was cut off. This covers what nobody waits for:

- A part of the server works in a reduced way, such as an audit log that cannot be written, an edited file that cannot be read, a damaged file that was moved aside, or traces that do not reach their collector. When it works again, one line says so to everybody who heard of the failure.
- The start failed, or the database went away while the server ran.
- OwnPG itself had an internal error. The place in the code and the version are kept, never the message, because it could hold a value of yours.
- A backup is due under the stored policy.
- A call was cut off, because the server was killed, the machine went down, or the client left: the tool, its file or table, when it started, and the call that goes on from there. Only the caller who sent it hears of it. This covers dumps, restores, copies, upgrades, migrations, and every other change that ran longer than two seconds.
- An advisory lock was lost because its connection ended.
- Over HTTP, a lock is still held by a caller who sent no call for 15 minutes. Nobody releases it for him. The caller and the operator see since when it is held and which statement releases it.
- The program file was replaced by another version while a server runs. The server goes on with its own version, and a reconnect of the client (`/mcp` in Claude Code) loads the new one. Over HTTP, the operator restarts the server.

Every problem has the same fields: `code`, `level`, `area`, `message`, `effect`, `is_open`, `first_at`, `last_at`, `count`, `who_can_fix`, `remedy`, `version`, and sometimes `place` and `nextCall`. The levels are `data_lost`, `damaged`, `failed`, `reduced`, and `recovered`. "Problems of OwnPG itself" in [troubleshooting.md](troubleshooting.md#problems-of-ownpg-itself) lists the codes.

They are told in these places:

- The next answer of any tool: one line in `notes`, all fields in `problems`, and a call that helps in `nextCalls`. Each caller hears of a change once. An open problem of the level `data_lost` or `damaged` is told once in each new session.
- The `instructions` of the MCP `initialize` answer: the two worst open problems and the number of the others.
- `notifications/message`, at once, for clients with an `initialize` session. `logging/setLevel` sets the lowest level they get.
- `pg_doctor`, under `problems`, with the solved ones of the last 7 days. `ownpg doctor` shows them for every caller, also in `--format json`.
- `/healthz/ready`, which says that problems are open, and names their codes when no token is required.
- The log.

A note reads like this:

```text
note: pg_dump (file nightly.dump) in the database app, started at 2026-12-23T10:02:11Z, was cut off: its server process ended (failed: work.interrupted, since 2026-12-23T10:02:11Z). Effect: the work may be done in part. Fix (agent): look at what is there, then go on from it.
next: pg_dump {"file":"nightly.dump"} (runs it again; a file it left half-written is removed on its own)
```

A solved one is kept for 7 days in `notices/`, and an open one until it is solved, in the data directory, also over a restart. A caller sees nothing about the calls of another one, and a caller over HTTP sees file names without their folders. No message leaves the machine.

## A start with a fault

`ownpg serve` over stdio always answers its client. With a wrong setting or flag, a damaged file, a missing password, or a database that does not answer, it starts, names the fault and the fix in `instructions` and in the answer of every tool, and tries again at the next tool call. A corrected file or a database that is back needs no restart. Flags and environment variables belong to the client entry, so a change there needs a reconnect.

- A mistake in `callers.json` or `masking.json` opens nothing. With a damaged `callers.json` at the start every tool is refused, and with damaged masking rules every tool that could show a value is, until the file is correct.
- A database that needs longer than 4 seconds does not hold up the client: `initialize` answers, and the first tool call waits for the connection.
- In a terminal, the command prints the fault and exits as before, also when its input closes before a client spoke.
- `ownpg serve --http` still stops at a fault of its start, prints it, and keeps it for `ownpg doctor`.

## Backups and upgrades

- `pg_dump` writes the whole database, one schema, or named tables, and `pg_dumpall_globals` writes the roles and tablespaces. `pg_restore` loads a dump into its database, or into a new one that it makes. `pg_basebackup` takes a physical backup of the whole server.
- `pg_dump`, `pg_dumpall_globals`, `pg_basebackup`, and `pg_backup_run` read rows or roles out and are not loaded in write-only mode. A dump cannot mask a column: while masking rules exist, the file holds the real values and the answer says so. The file is readable by its owner only, and no tool returns its content.
- A temporary file with a password or a dump, left by a run that was killed, is removed at the next start and then once an hour. A killed dump does not block its file name.
- Files the host tools write go into the output directory: a folder per server and database in the data directory, or the one the operator set.
- OwnPG takes no backup by itself: not at start, not before a migration, a drop, or a restore, and not on a schedule. No tool asks for one first. A stored policy is the way to get a reminder.
- `pg_backup_policy_set` records how often to take a backup, how many to keep, the format, and, when wanted, one schema, in `backup-policy.json` in the data directory. A policy of an earlier version covers the whole database from its first start with this one on. `pg_backup_status` reads it, reports the newest backup and its age, the WAL archive state from `pg_stat_archiver`, and whether a backup is due. `pg_backup_run` saves the whole database under the policy, or one schema with `schema`; `dry_run: true` looks for `pg_dump`, its version, and the connection, and returns the planned file, and a run asks for `confirm: true` only when it deletes older backups. The kept count counts per server, database, and content, so a smaller or an empty backup never pushes out a fuller one. An older backup with more tables than the newer ones stays beyond the count, and the answer names it. Beside each dump OwnPG keeps a small hidden file, `.NAME.contents.json`, that says what is in it and which server it is of. A backup without that, or of another server, is never deleted and does not count as the one that the policy asks for. `pg_restore_rehearsal` restores a named archive into a scratch database, looks whether every table of the archive is there, and drops the scratch database; it takes `dry_run: true` and needs a role that can create databases.

- When OwnPG is killed, the `pg_dump`, `pg_dumpall`, `pg_restore`, `pg_basebackup`, and `psql` that it started end with it on Linux. On another system, and `pg_upgrade` everywhere, the program goes on by itself. The output of `pg_upgrade run` is in `pg_upgrade.out` in the folder `upgrade-to-VERSION-TIME` of the output directory. The next start says which of the two happened, with the process id while the program still runs, and again when it has ended.

## Recovery to a point in time

A server that archives its WAL can go back to any minute after its oldest base backup. `pg_recovery` with `operation: status` says whether yours does.

1. Turn the archive on with `pg_configure`: `archive_mode` to `on` and `archive_command` to a command that copies `%p` to a safe place. `archive_mode` needs a restart of PostgreSQL.
2. Take a base backup with `pg_basebackup`. It asks for a fast checkpoint; send `checkpoint: spread` on a server that is busy at that moment, and expect to wait for minutes.
3. Before a risky change, name the moment with `pg_recovery` and `operation: create_restore_point`.
4. After a loss, call `operation: prepare` with the backup, a new folder, and the time or the name. Run the start command from the answer as the user who owns the folder.
5. Look at the rows on the new port. Copy them back, or open the new server for writes with the command under `finish`.

OwnPG runs on the machine that holds the backup and the archive, because it copies files. The WAL file that holds the target has to be archived first; `SELECT pg_switch_wal()` through `pg_run_write` does that at once.

## A new major version

`pg_upgrade` with `operation: plan` checks the server and gives two ways, and each step names its call or its command.

- By `pg_upgrade`: fast, on the same host, with both servers stopped. `copy` and `clone` leave the old folder as it was. `link` and `swap` do not.
- By dump and restore: `transfer` fills a second, running server and compares the number of tables, rows, indexes, constraints, and triggers. The old server stays untouched. Rows that applications write during the copy are missing on the new side, so stop the writes first.

You stop and start the servers. This release was tested by moving PostgreSQL 18 to PostgreSQL 19 both ways, with the methods `copy` and `link`, extensions, roles, identity columns, and a database with an ICU locale. Every row was the same after each move. The step from another major version follows the documentation of PostgreSQL and was not run.

After `run`, carry over your settings, `pg_hba.conf`, and `pg_ident.conf` before you start the new server: the new folder lets in only the installing user over the socket and passwords over the loopback address. Then `verify` names what is left, with the call for each point: extension versions, planner statistics, invalid indexes, and programs of OwnPG that are older than the server. Set `pg_bindir` to the programs of the new version.

PostgreSQL 19 no longer takes a few things: an index with the `inet` or `cidr` class of `btree_gist`, a database in the encoding `MULE_INTERNAL`, and a line break in the name of a database, a role, or a tablespace. `plan` names each one it finds. After the move, rebuild the indexes over full text search, `pg_trgm`, and `fuzzystrmatch` in a database whose locale comes from ICU or from PostgreSQL itself. PostgreSQL 19 also turns JIT off by default; set `jit` to `on` with `pg_configure` where large reports need it.

The database of `docker-compose.yml` moves with the steps in [UPGRADING.md](../UPGRADING.md#the-database-of-docker-composeyml).

## Replication and other servers

- A subscription needs `wal_level = logical` on the publisher (from PostgreSQL 19 on, `replica` is enough), and the tables on the receiving side. `pg_copy_objects` or `pg_dump` with `schema_only: true` brings them.
- `pg_subscription` with `operation: list` shows each table with its state, and the errors. A disabled subscription keeps its slot, and the slot keeps WAL on the publisher.
- `pg_replication_slot` with `operation: list` shows the WAL that each slot holds back. Drop a slot that nothing reads, because it fills the disk.
- `pg_foreign_server`, `pg_user_mapping`, and `pg_foreign_table` make tables of another PostgreSQL server readable and writable here.

A password for another server is stored by PostgreSQL. OwnPG shows it in no answer, dry run, error, or audit line.

## Databases and settings

- `pg_database` creates, copies, renames, changes, and drops databases, and `pg_schema` does the same for schemas. PostgreSQL cannot drop the database a session is connected to: start OwnPG on another one, such as `postgres`, to drop the one you served.
- A copy, a rename, and a drop need a database without sessions. OwnPG closes its own idle connections to it first, names every other session, and offers the call that ends each one.
- `pg_configure` writes a server parameter with ALTER SYSTEM and reloads. A parameter that needs a restart is written and named as waiting; OwnPG never restarts a server.

## Migrations

- `pg_migration_create` starts the next file, `pg_migration_apply` applies one, and `pg_migration_undo` goes back with the `VERSION.down.sql` file beside it.
- A file runs in one transaction. A statement that cannot, such as `CREATE INDEX CONCURRENTLY`, goes into a file of its own, and `ownpg_migrations` records that it ran outside a transaction.

## Cluster actions

`pg_cluster_action` calls a Patroni switchover or failover. Set `OWNPG_PATRONI_URL` to the Patroni REST base, such as `http://127.0.0.1:8009`, and `OWNPG_PATRONI_TOKEN` when the API needs a bearer token. The tool requires a stated RPO and `confirm: true`, takes `dry_run: true` to show the planned request without sending it, and reports the candidate and the HTTP status.

## Automation files

`backup-policy.json`, `alerts.json`, and `masking.json` live in the data directory that `ownpg config path` prints. `pg_backup_policy_set` writes the first. The operator writes `alerts.json`. `pg_masking_rules_set` writes `masking.json` unless the operator sets `allow_masking_changes` to off. Each is plain JSON, and an edit counts at the next call. While `alerts.json` or `masking.json` cannot be read, or is gone, its last good version stays in force; write an empty list to clear the rules. A damaged `backup-policy.json` is moved aside, and no policy counts until a new one is stored. Every caller can read the rules with `pg_masking_rules`.

Masking helps an honest client avoid seeing values. The only firm boundary is a database role without SELECT on the column. Take the table privilege away and grant the other columns:

```sql
REVOKE SELECT ON app.users FROM app_reader;
GRANT SELECT (id, note) ON app.users TO app_reader;
```

`docs/tools.md` says how a value is followed and masked, and what stays open.

## Checking for a release

`ownpg update` asks the GitHub releases API for the newest tag, compares it with the running version, and prints the running and available versions and the upgrade command. `--format json` prints the same facts as JSON. It never upgrades itself; a failed check exits 5 with the code `update.failed`.

## The container

The image serves Streamable HTTP by default on `0.0.0.0:8765`, runs as user 65532, and keeps its config, data, state, and logs under `/var/lib/ownpg`. The repository's `docker-compose.yml` runs PostgreSQL on an internal network, with Docker secrets for the database password and the bearer tokens; [README.md](../README.md#run-it-with-docker-compose) gives the steps. The image holds `ownpg` alone, without the PostgreSQL client programs, so the tools that run one answer `host_binary.missing` there.

## Releases and upgrades

`RELEASING.md` holds the release checklist. `ownpg doctor` is the first thing to run after an upgrade: it reports the version, each check, and each problem with its fix, and `--format json` adds the build commit and every resolved setting. A breaking change is recorded in `CHANGELOG.md`, with the names it replaces when a name changes, and [UPGRADING.md](../UPGRADING.md) has the steps.

What a version number covers: commands, flags, exit codes, the JSON output, error codes, environment variables, profile keys, tool names and their arguments, and the files in the data directory. A change that breaks one of them raises the first number. Text output and log lines are for people and can change in any release. A release comes out when it is ready. There are no fixed dates and no pre-releases.

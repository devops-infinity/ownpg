# Operations

## Running the server

- `ownpg serve` serves MCP over stdio. A local MCP client starts it and stops it. Ctrl-C stops it, and the shutdown drains the service for up to a second, then closes the audit log.
- `ownpg serve --http` serves MCP at `/mcp`, the REST routes under `/v1`, health at `/healthz/live` and `/healthz/ready`, and the OAuth protected-resource metadata. The default bind is `127.0.0.1:8765`.
- `ownpg` with no subcommand is the same as `ownpg serve`.
- `ownpg health` asks `/healthz/ready` and exits 0 when the server is ready and 1 when it is not. `--live` checks only that the process answers.

## Connecting clients

- A local client starts `ownpg serve --database NAME --user ROLE` as a child process. One entry covers the whole server, because most tools take `database` and `schema`; an entry per project gives each project its own default.
- A remote client connects to `http://HOST:PORT/mcp` and sends a bearer token or an OAuth token.
- The same tools answer over REST. `GET /v1/tools` lists them, and `POST /v1/tools/{name}` calls one with a JSON object body.
- `GET /v1/skill` returns the agent skill, and `ownpg skill` prints it on the command line.

## The agent skill

- `ownpg skill` prints the built skill. `ownpg skill install` writes it into the skills folder of each AI tool on this machine: Claude Code, the tools that read `~/.agents/skills`, and Command Code. `--to` names one of them or an absolute skills folder.
- `serve` and `ownpg` with no command install the skill at startup for each tool whose folder exists, so a client reads it on its next start without an MCP connection. `ownpg skill auto-install off` turns that off, and `OWNPG_SKILL_AUTO_INSTALL` wins over that switch.
- After an upgrade the new build replaces the copy that is there, also an edited one. An older build that still runs somewhere keeps the newer copy and logs a warning.
- `ownpg doctor` shows the state of each copy. [Configuration](configuration.md) lists every target, the switch, and the build record.

## Authentication

- `--auth none` is allowed only while the bind address stays on the loopback interface.
- `--auth bearer` needs a token from `OWNPG_BEARER_TOKENS_FILE` or `OWNPG_BEARER_TOKENS`. Each line holds the token, the grant, and an optional name. A line that cannot be used is left out, and a file that other users can read still serves; the log names both, never with the token itself. Run `chmod 600` on the file.
- `--auth oauth` checks a JSON Web Token against the issuer's key set from `OWNPG_OAUTH_JWKS_URL` and the audience in `OWNPG_OAUTH_AUDIENCE`.
- A tool whose scope the token does not grant is refused before it runs. Over REST every refusal is a problem body with its own code: 401 `token.missing` or `token.invalid`, 403 `scope.insufficient`, 413 `request.too_large`, 415 `request.media_type`, and 429 `rate.limited`.

## Limits that protect the listener

- The per-caller rate limit is 300 requests a minute by default. `OWNPG_RATE_LIMIT_PER_MINUTE=0` turns it off.
- The request body cap is 1 MiB. `OWNPG_BODY_CAP_BYTES` sets another value.
- `/mcp` admits the bind address, the public URL, and every local address or name, and refuses a public `Host` or `Origin` that is not listed, which blocks DNS-rebinding requests. `/v1` and `/metrics` admit any `Host` and `Origin` by default. `OWNPG_ALLOWED_HOSTS` and `OWNPG_ALLOWED_ORIGINS` admit only the named values, on all of these routes; REST then refuses with a 403 and the code `source.refused`. The health routes answer any host.
- With `--auth none`, set `OWNPG_ALLOWED_HOSTS=localhost,127.0.0.1` when a browser on this machine opens pages you do not trust: a page that points its own host name at `127.0.0.1` can otherwise call `/v1`. A bearer token closes that way too.
- `OWNPG_TRUSTED_PROXIES` names the proxies whose forwarded client address is trusted.
- `OWNPG_MAX_CONNECTIONS` caps concurrent connections.
- Failed authentication is rate limited per address, so a token guess cannot run at full speed.

## Long-running tasks

When a client declares the tasks extension (`io.modelcontextprotocol/tasks`), seven host tools (`pg_dump`, `pg_dumpall_globals`, `pg_restore`, `pg_basebackup`, `pg_upgrade_check`, `pg_upgrade`, and `pg_copy_objects`) and `pg_vacuum` run as MCP tasks. The call returns a task id with a one hour keep time and a two second poll interval, the client polls `tasks/get`, and `tasks/cancel` stops the work: the program is ended, an open transaction is rolled back, and a database made for the call is dropped. `pg_upgrade` with `operation: run` is the one exception. It can be cancelled until `pg_upgrade` starts, and then it runs to its end, because a half-moved data directory is worse than a late answer. Only the caller that started a task can read or cancel it. A client that does not declare the extension gets the same call as a normal, blocking tool result.

## Health and readiness

- `/healthz/live` answers as long as the process runs.
- `/healthz/ready` answers 200 only while PostgreSQL is reachable. It stays 200 while every pooled connection is busy, and while the database does not exist yet, and the text says so. With OAuth it also needs the key endpoint. Under `audit_on_failure = refuse-all` it also needs a writable audit log.
- The container image uses `ownpg health` as its health check.

## Metrics

With `OTEL_EXPORTER_OTLP_ENDPOINT` set, or `otel_endpoint` in the `http` table of the profile, OwnPG sends OpenTelemetry metrics over OTLP/HTTP every 30 seconds, and exports tracing spans over OTLP/HTTP to the same endpoint at `/v1/traces`. The metrics are: tool calls, refusals, call duration, open handles, dropped audit lines, refused HTTP requests, and the connection pool (`db.client.connection.count`, `.max`, and `.pending_requests`).

`GET /metrics` returns a JSON snapshot of the process counters behind the same authentication as the rest of the HTTP surface: calls, errors, refusals, refused HTTP requests, and calls that are still running. `GET /metrics/prometheus` returns the same counters as Prometheus text for a scrape. The same numbers are also pushed over OTLP when an endpoint is set. `GET /metrics/history` returns the last 200 samples of those counters.

The REST routes answer CORS for a local origin, or for the origins named in `OWNPG_ALLOWED_ORIGINS` when it is set, including the preflight request. They carry no CORS header for any other origin.

`ownpg sbom` prints a CycloneDX 1.7 bill of materials read from the lockfile built into the binary. It carries tool metadata, one component per locked crate with its package URL, version, SHA-256 hash where the lockfile has one, and SPDX license, plus the dependency graph. The license data comes from the build's crate metadata embedded beside the lockfile.

## The audit log

- The log lives in the data directory that `ownpg config path` prints, unless `--audit-path` names a file. `--no-audit` turns it off.
- Each line chains to the line before it. `ownpg audit verify FILE` checks the chain and names the first line that breaks it.
- Beside the open log, a hidden `.audit.jsonl.head` file holds the hash of its last line, so a removed tail is caught as well. A log with no head file verifies its links only.
- A closed file is removed 366 days after it closes, and `audit_keep_file_count` keeps at most 30 closed files per profile by default. `audit_keep_days` sets another number of days and `audit_keep_file_count` sets another cap; `0` turns each limit off.
- While the log cannot be written, OwnPG refuses the tools that can change the database and keeps reads working. `audit_on_failure` set to `refuse-all` or `continue` changes that.
- The log holds statement hashes and decisions, not row values.
- `ownpg audit export --file LOG [--since T] [--until T] [--out FILE]` writes the records inside an RFC 3339 range, with both bounds parsed as instants.

## Backups and upgrades

- `pg_dump` writes one schema, named tables, or the whole database, and `pg_dumpall_globals` writes the roles and tablespaces. `pg_restore` loads a dump into its database, or into a new one that it makes. `pg_basebackup` takes a physical backup of the whole server.
- `pg_dump`, `pg_dumpall_globals`, `pg_basebackup`, and `pg_backup_run` read rows or roles out and are not loaded in write-only mode. A dump cannot mask a column: while masking rules exist, the file holds the real values and the answer says so. The file is readable by its owner only, and no tool returns its content.
- A temporary file with a password or a dump, left by a run that was killed, is removed at the next start and then once an hour. A killed dump does not block its file name.
- Files the host tools write go into the output directory: a folder per database in the data directory, or the one the operator set.
- OwnPG takes no backup by itself: not at start, not before a migration, a drop, or a restore, and not on a schedule. No tool asks for one first. A stored policy is the way to get a reminder.
- `pg_backup_policy_set` records how often to take a backup, how many to keep, and the format in `backup-policy.json` in the data directory. `pg_backup_status` reads it, reports the newest backup and its age, the WAL archive state from `pg_stat_archiver`, and whether a backup is due. `pg_backup_run` takes a dump under the policy; `dry_run: true` checks the setup and returns the planned file, and a run asks for `confirm: true` only when the policy makes it delete older backups. `pg_restore_rehearsal` restores a named archive into a scratch database, compares the table count with the source, and drops the scratch database; it takes `dry_run: true` and needs a role that can create databases.

## Recovery to a point in time

A server that archives its WAL can go back to any minute after its oldest base backup. `pg_recovery` with `operation: status` says whether yours does.

1. Turn the archive on with `pg_configure`: `archive_mode` to `on` and `archive_command` to a command that copies `%p` to a safe place. `archive_mode` needs a restart of PostgreSQL.
2. Take a base backup with `pg_basebackup`.
3. Before a risky change, name the moment with `pg_recovery` and `operation: create_restore_point`.
4. After a loss, call `operation: prepare` with the backup, a new folder, and the time or the name. Run the start command from the answer as the user who owns the folder.
5. Look at the rows on the new port. Copy them back, or open the new server for writes with the command under `finish`.

OwnPG runs on the machine that holds the backup and the archive, because it copies files. The WAL file that holds the target has to be archived first; `SELECT pg_switch_wal()` through `pg_run_write` does that at once.

## A new major version

`pg_upgrade` with `operation: plan` checks the server and gives two ways, and each step names its call or its command.

- By `pg_upgrade`: fast, on the same host, with both servers stopped. `copy` and `clone` leave the old folder as it was. `link` and `swap` do not.
- By dump and restore: `transfer` fills a second, running server and compares the row counts. The old server stays untouched. Rows that applications write during the copy are missing on the new side, so stop the writes first.

You stop and start the servers. This release was tested by moving PostgreSQL 18 to PostgreSQL 18, both ways. The step from an older major version follows the documentation of `pg_upgrade` and was not run.

## Replication and other servers

- A subscription needs `wal_level = logical` on the publisher, and the tables on the receiving side. `pg_copy_objects` or `pg_dump` with `schema_only: true` brings them.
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

`backup-policy.json`, `alerts.json`, and `masking.json` live in the data directory that `ownpg config path` prints. `pg_backup_policy_set` writes the first. The operator writes `alerts.json`. `pg_masking_rules_set` writes `masking.json` unless the operator sets `allow_masking_changes` to off. Each is plain JSON and is read on the call that needs it. Every caller can read the rules with `pg_masking_rules`.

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

`RELEASING.md` holds the release checklist. `ownpg doctor` is the first thing to run after an upgrade: it reports the version, each check, and each problem with its fix, and `--format json` adds the build commit and every resolved setting. A breaking change is recorded in `CHANGELOG.md`, with the names it replaces when a name changes.

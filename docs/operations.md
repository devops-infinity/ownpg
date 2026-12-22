# Operations

## Running the server

- `ownpg serve` serves MCP over stdio. A local MCP client starts it and stops it. Ctrl-C stops it, and the shutdown drains the service for up to a second, then closes the audit log.
- `ownpg serve --http` serves MCP at `/mcp`, the REST routes under `/v1`, health at `/healthz/live` and `/healthz/ready`, and the OAuth protected-resource metadata. The default bind is `127.0.0.1:8765`.
- `ownpg` with no subcommand is the same as `ownpg serve`.
- `ownpg health` asks `/healthz/ready` and exits 0 when the server is ready and 1 when it is not. `--live` checks only that the process answers.

## Connecting clients

- A local client starts `ownpg serve --database NAME --user ROLE` as a child process. Register one entry per project database.
- A remote client connects to `http://HOST:PORT/mcp` and sends a bearer token or an OAuth token.
- The same tools answer over REST. `GET /v1/tools` lists them, and `POST /v1/tools/{name}` calls one with a JSON object body.
- `GET /v1/skill` returns the agent skill, and `ownpg skill` prints it on the command line.

## The agent skill

- `ownpg skill` prints the built skill. `ownpg skill install` writes it into the skills folder of each AI tool on this machine: Claude Code, the tools that read `~/.agents/skills`, and Command Code. `--to` names one of them or an absolute skills folder.
- `serve` and `ownpg` with no command install the skill at startup for each tool whose folder exists, so a client reads it on its next start without an MCP connection. `ownpg skill auto-install off` turns that off, and `OWNPG_SKILL_AUTO_INSTALL` wins over that switch.
- After an upgrade the new build replaces the copy an older build wrote. An older build that still runs somewhere keeps the newer copy and logs a warning.
- `ownpg doctor` shows the state of each copy. [Configuration](configuration.md) lists every target, the switch, and the build record.

## Authentication

- `--auth none` is allowed only while the bind address stays on the loopback interface.
- `--auth bearer` needs a token from `OWNPG_BEARER_TOKENS_FILE` or `OWNPG_BEARER_TOKENS`. A token file must be readable by its owner only. Each line holds the token, the grant, and an optional name.
- `--auth oauth` checks a JSON Web Token against the issuer's key set from `OWNPG_OAUTH_JWKS_URL` and the audience in `OWNPG_OAUTH_AUDIENCE`.
- A tool whose scope the token does not grant is refused before it runs. Over REST the refusal is a 403 problem body.

## Limits that protect the listener

- The per-caller rate limit is 300 requests a minute by default. `OWNPG_RATE_LIMIT_PER_MINUTE=0` turns it off.
- The request body cap is 1 MiB. `OWNPG_BODY_CAP_BYTES` sets another value.
- `OWNPG_ALLOWED_HOSTS` and `OWNPG_ALLOWED_ORIGINS` admit only the named `Host` and `Origin` values on `/mcp`, on every `/v1` route, and on `/metrics`, which blocks DNS-rebinding requests. The health routes answer any host. REST refuses with a 403 and the code `source.refused`; a scraper or a client that uses another host name needs that name in the list.
- `OWNPG_TRUSTED_PROXIES` names the proxies whose forwarded client address is trusted.
- `OWNPG_MAX_CONNECTIONS` caps concurrent connections.
- Failed authentication is rate limited per address, so a token guess cannot run at full speed.

## Long-running tasks

When a client declares the tasks extension (`io.modelcontextprotocol/tasks`), five host tools (`pg_dump`, `pg_dumpall_globals`, `pg_restore`, `pg_basebackup`, and `pg_upgrade_check`) and `pg_vacuum` run as MCP tasks. The call returns a task id with a one hour keep time and a two second poll interval, the client polls `tasks/get`, and `tasks/cancel` stops the work. Only the caller that started a task can read or cancel it. A client that does not declare the extension gets the same call as a normal, blocking tool result.

## Health and readiness

- `/healthz/live` answers as long as the process runs.
- `/healthz/ready` answers 200 only while PostgreSQL is reachable. With OAuth it also needs the key endpoint. Under `audit_on_failure = refuse-all` it also needs a writable audit log.
- The container image uses `ownpg health` as its health check.

## Metrics

With `OTEL_EXPORTER_OTLP_ENDPOINT` set, OwnPG sends OpenTelemetry metrics over OTLP/HTTP every 30 seconds, and exports tracing spans over OTLP/HTTP to the same endpoint at `/v1/traces`. The metrics are: tool calls, refusals, call duration, open handles, dropped audit lines, refused HTTP requests, and the connection pool (`db.client.connection.count`, `.max`, and `.pending_requests`).

`GET /metrics` returns a JSON snapshot of the process counters behind the same authentication as the rest of the HTTP surface: calls, errors, refusals, refused HTTP requests, and calls that are still running. `GET /metrics/prometheus` returns the same counters as Prometheus text for a scrape. The same numbers are also pushed over OTLP when an endpoint is set. `GET /metrics/history` returns the last 200 samples of those counters.

The REST routes answer CORS for an origin named in `OWNPG_ALLOWED_ORIGINS`, including the preflight request, and carry no CORS header for any other origin.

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

- `pg_dump` and `pg_dumpall_globals` write a schema dump and a globals dump through the host programs. `pg_restore` restores an archive. `pg_basebackup` takes a physical backup.
- `pg_dump`, `pg_dumpall_globals`, `pg_basebackup`, and `pg_backup_run` read rows or roles out and are not loaded in write-only mode. They refuse while masking rules exist, because a dump cannot mask a column.
- `pg_upgrade_check` runs `pg_upgrade --check` before an upgrade. Run `ownpg doctor` before and after an upgrade to compare the resolved settings and the role.
- Files the host tools write go into the output directory the operator set, never into the database.
`pg_backup_policy_set` records how often to take a backup, how many to keep, and the format in `backup-policy.json` in the data directory. `pg_backup_status` reads it, reports the newest backup and its age, the WAL archive state from `pg_stat_archiver`, and whether a backup is due. `pg_backup_run` takes a dump under the policy; `dry_run: true` checks the setup and returns the planned file, and a real run needs `confirm: true`. `pg_restore_rehearsal` restores a named archive into a scratch database, compares the table count with the source, and drops the scratch database; it takes `dry_run: true`, needs `confirm: true` and a role that can create databases, and checks the output directory and archive before it asks for confirmation.

## Cluster actions

`pg_cluster_action` calls a Patroni switchover or failover. Set `OWNPG_PATRONI_URL` to the Patroni REST base, such as `http://127.0.0.1:8009`, and `OWNPG_PATRONI_TOKEN` when the API needs a bearer token. The tool requires a stated RPO and `confirm: true`, takes `dry_run: true` to show the planned request without sending it, and reports the candidate and the HTTP status.

## Automation files

`backup-policy.json`, `alerts.json`, and `masking.json` live in the data directory that `ownpg config path` prints. `pg_backup_policy_set` writes the first. The operator writes the other two, and `pg_masking_rules_set` can replace the last one when the operator sets `allow_masking_changes`. Each is plain JSON and is read on the call that needs it. Every caller can read the rules with `pg_masking_rules`.

Masking helps an honest client avoid seeing values. The only firm boundary is a database role without SELECT on the column. Take the table privilege away and grant the other columns:

```sql
REVOKE SELECT ON app.users FROM app_reader;
GRANT SELECT (id, note) ON app.users TO app_reader;
```

`docs/tools.md` lists what a statement may do with a masked column, and what stays open.

## Checking for a release

`ownpg update` asks the GitHub releases API for the newest tag, compares it with the running version, and prints the running and available versions and the upgrade command. `--format json` prints the same facts as JSON. It never upgrades itself; a failed check exits 5 with the code `update.failed`.

## The container

The image serves Streamable HTTP by default on `0.0.0.0:8765`, runs as user 65532, and keeps its config, data, state, and logs under `/var/lib/ownpg`. The repository's `docker-compose.yml` runs PostgreSQL on an internal network, with Docker secrets for the database password and the bearer tokens.

## Releases and upgrades

`RELEASING.md` holds the release checklist. `ownpg doctor` is the first thing to run after an upgrade: it reports the version, each check, and each problem with its fix, and `--format json` adds the build commit and every resolved setting. A breaking change is recorded in `CHANGELOG.md`, with the names it replaces when a name changes.

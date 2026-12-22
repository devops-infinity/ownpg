# Troubleshooting

Every failure carries a stable code and a remedy, and sometimes `nextCalls`, typed follow-up calls with `tool`, `arguments`, `reason`, and an optional `afterSecs`. MCP puts all of it in `structuredContent`; REST returns an RFC 9457 problem body with `application/problem+json`; the command line prints the message and the remedy on stderr and exits with a class: 0 success, 1 runtime failure, 2 usage or configuration error, 4 refused by policy, 5 external failure, 130 interrupted, 101 a bug.

Start with `ownpg doctor` when the fault is about the connection, the role, or a setting. It ends with the problems, the fix for each one, and one result line. `ownpg config show` names the source of each setting.

## Statements

- `statement.unparsable`
  - Cause: the statement did not parse.
  - Fix: correct the syntax, or use a tool that takes structured arguments. A migration file reports the file name and statement number.
- `statement.multiple`
  - Cause: one call takes one statement, and the input held more.
  - Fix: split the script and run the statements in order, or inside a transaction handle. `pg_migration_apply` takes a whole file and classifies every statement.
- `statement.refused`
  - Cause: the access mode or a safety rule refused the statement. The rule field names the reason.
  - Fix: use the tool family the remedy names, or ask the operator for a mode that allows it. "Outside scoped schema" means the operator set `--schema`; without that setting every schema is open. Do not rephrase the statement to get around the rule.

## Configuration and profiles

- `config.unreadable`: the profile file could not be read. Check the path and its permissions.
- `config.too_large`: the profile file is past its size limit. Remove the stale content.
- `config.permissions`: the profile file or a key file is readable by others. Run `chmod 600` on it. A bearer token file with an open mode only gives a warning in the log.
- `config.malformed`: the profile file is not valid TOML. The error names the line.
- `config.format`: the profile `format` number is unknown or newer than this build. Upgrade OwnPG, or lower the format.
- `config.invalid`: a setting is out of range or missing. The error names the setting, the value, and the range, and the remedy names the flag and environment variable that set it.
- `config.unwritable`: the profile file could not be written. Check the directory and its permissions.
- `profile.unknown`: the named profile is not in the file. Run `ownpg config show` or `ownpg config init`.
- `database.missing`: no database was named and no source supplied one. Pass `--database`.
- `database.not_created`: the server runs, and the database it was started for does not exist yet. Send the `pg_database` call in `nextCalls`; the next call finds the database, and nothing has to restart. In read-only mode, create it with another client.
- `dsn.invalid`: the connection string could not be read. Fix the keyword or the value.

## Connection

- `connect.failed`: PostgreSQL refused the connection or could not be reached. Read the `detail`, check the host, port, and server state.
- `connect.tls`: the TLS handshake failed. Check `--sslmode` and `--sslrootcert`.
- `role.refused`: `--strict-role` refused the role because it is a superuser, an `rds_superuser` member, or has `BYPASSRLS`. Connect as a narrower role.
- `ssh.failed`: the SSH tunnel failed. Read the cause, then check the bastion, the key, and the user.
- `ssh.host_key_unknown`: the key of a host on a public address is not known; a host on a local address is recorded on first use. Compare the fingerprint, then pass `--ssh-trust-new-host` on first use.
- `pool.exhausted`: every pooled connection is busy. Wait and retry, or raise `OWNPG_POOL_SIZE`.
- `server.not_ready`: the HTTP server is not ready. Wait and retry once, then read `/healthz/ready` and `ownpg doctor`.

## Transactions and handles

- `handle.state`: the message says what state the handle is in, and `remedy` and `nextCalls` fit that state. A handle that ended needs a new `begin`; one that is still open wants a commit or a rollback; a cursor that is gone means the query runs again; and when a change of the server itself is running, the same call works after `afterSecs`. An idle handle expires after 60 seconds.
- `confirmation.required`: a destructive call needs a confirmation. Show the user the effect, dry run first when the tool takes `dry_run: true`, then pass `confirm: true`. The remedy names `dry_run` only for a tool that accepts it.
- `commit.outcome_unknown`: the connection dropped while a write was finishing, or while `pg_restore` or `psql` ran, Patroni never answered a cluster action, or `pg_restore` started and ended without a clear answer. The change may have taken effect. Check the rows, or the cluster state, before any retry; when the message names the transaction, `nextCalls` holds the query that says how it ended. A `run_once_key` stays held after this code, so a repeat with the same key returns it again instead of writing twice; once the check shows the change is missing, retry with a new key.
- `call.cancelled`: the client cancelled the call. The running statement or program was stopped, an open transaction of the call was rolled back, and a database or a slot the call had made was dropped. Statements that committed on their own before the cancel keep their effect.

## SQL and extensions

- `sql.failed`: PostgreSQL rejected the statement. The message is the one of the server, with its `sqlstate`, and for common ones the remedy names the next step: `cascade` for 2BP01, where the message lists what depends on the object, `pg_list_objects` for an unknown name, `pg_describe` for an unknown column, `pg_locks` for a lock.
  - `extension "NAME" is not available` means that its package is not on the database host. Install the package there, then call `pg_extension` again.
- `extension.missing`: an extension the tool needs is not installed. Install it with `pg_extension`, or ask the operator when the role may not.
- `extension.outdated`: the extension is older than the tool needs. Update it with `pg_extension` and `operation: update`.
- `privilege.missing`: the database role lacks a privilege. The message names it, and the remedy holds the statement that a database administrator runs. The same code comes from `pg_dump`, `pg_basebackup`, `pg_vacuum`, and `pg_analyze`.
- `object.busy`: something blocks the copy, rename, or drop of a database, or the drop of a slot or a tablespace. The message names it, and `nextCalls` clears the way: `pg_backend` ends a session, and `pg_tablespace` with `operation: move` empties a tablespace. Dropping a database also takes `force: true`, which ends its sessions. A subscription in the database, or a slot that is being read, blocks the drop even then, and the answer names it with the call that removes it.
- An index build that ran out of time: the answer names the invalid index it left, with the calls that build it again or drop it. Send `timeout_seconds` for a large index.
- `host_binary.missing`: a host program is not on `PATH`, and the remedy says what works in its place. Install the PostgreSQL client tools, or set `--pg-bindir` to the directory that holds the program.
- `subprocess.failed`: a host program ran and failed. The message holds its last lines. Check that the program is at the server's major version or newer.
  - `no password supplied` from `pg_upgrade transfer`: send `new_datadir`, so the sign-in goes over the local socket of the new server.
- `update.failed`: the release check could not reach the GitHub API or read its answer. Check the network, then run `ownpg update` again.

## Replication, recovery, and upgrade

- A new subscription stays at zero rows: call `pg_subscription` with `operation: list`. `tables` shows the state of each table, and `apply_error_count` and `sync_error_count` count the failures. The server log of the receiving side holds the reason.
- `check` of `pg_recovery` did not pass: PostgreSQL could not read the settings of the new folder, and the detail holds its own words. Do not start that folder.
- The recovered server ends with `recovery ended before configured recovery target was reached`: the archive does not reach the target yet. Archive the current WAL file with `SELECT pg_switch_wal()`, then prepare a new folder.
- `pg_upgrade` refuses to run because a server is running: the message names the folder and the command that stops it. After a run that was stopped at its time limit, the answer names the server that still runs.
- PostgreSQL does not start after `pg_configure` changed a setting that needs a restart: the note of that answer names the line and the file. Delete the line in `postgresql.auto.conf`, then start the server.

## Audit

- `audit.tampered`: the audit chain does not verify. Treat every line from the named one onward as unverified.
- `audit.unwritable`: the audit log cannot be written. Writes are refused on purpose.
- `audit.degraded`: the audit log is failing and `audit_on_failure` decided how to continue. Check the path and the disk.

## Tools, arguments, and scopes

- `argument.invalid`: a field is missing or has the wrong shape. The error names the field, and the remedy says what the field is for and where the full guide of the tool is. On the command line, `--help` lists the bounds.
- `run_once.answered`: the call with this `run_once_key` ran before a restart, or in another server on the same data directory. Nothing ran again, and only the stored answer is gone. Read the rows when you need the result.
- `run_once.full`: the server holds 4,096 `run_once_key` values and the call did not run. Wait the seconds the remedy names, or send the call once without a key.
- `source.refused` (REST only): the operator set `OWNPG_ALLOWED_HOSTS` or `OWNPG_ALLOWED_ORIGINS`, and the `Host` or `Origin` header is not on that list. Call the server by a listed name, or add the name to the list.
- `scope.insufficient`: the caller's token does not grant the tool's scope. Ask the operator for the grant; a retry will fail the same way.
- `policy.refused`: the caller policy for this token does not allow the tool, the resource, or the prompt, its minute or day budget is spent, or the operator requires an approval for a migration. Ask the operator to widen `callers.json`, wait for the window to reset, or request the approval that the message names.
- `sql.failed` with a withheld message: masking rules exist, and the statement touches a table with a masked column. The SQLSTATE names the failure class; ask the operator to look up the message in the PostgreSQL log.
- `token.missing`, `token.invalid`, and `token.unchecked` (REST only): no token came, the token is unknown or expired, or the key server could not be asked. The last one is worth a retry after the seconds in `Retry-After`.
- `rate.limited` (REST only): the calls of this minute are used up. `Retry-After` holds the seconds to wait.
- `request.too_large` and `request.media_type` (REST only): the body is over `OWNPG_BODY_CAP_BYTES`, or it is not sent as `application/json`.
- `tool.not_found` (REST only): no tool has that name. `GET /v1/tools` lists the tools this server answers.
- `protocol.failed`: the protocol layer failed. This is a server fault; report it with the log line.

## Masked answers

- A column reads `***` under a name that no rule holds: `notes` in the answer says which masked column it comes from, or why its source could not be found.
- A note says that a column now holds values from a masked one: the write copied them. Add a rule for that column with `pg_masking_rules_set` to hide it too.

## Command line and build

- `command.unknown`: the command name is not one OwnPG knows. `ownpg --help` lists them.
- `input.unreadable`: an input file could not be read. Check the path.
- `output.unwritable`: an output file could not be written. Check the path and the free space.

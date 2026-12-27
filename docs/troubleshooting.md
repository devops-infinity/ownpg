# Troubleshooting

Every failure carries a stable code and a remedy, and sometimes `nextCalls`, typed follow-up calls with `tool`, `arguments`, `reason`, and an optional `afterSecs`. MCP puts all of it in `structuredContent`; REST returns an RFC 9457 problem body with `application/problem+json`; the command line prints the message and the remedy on stderr and exits with a class: 0 success, 1 runtime failure, 2 usage or configuration error, 4 refused by policy, 5 external failure, 130 interrupted, 101 a bug.

A server over stdio that cannot work yet still answers: every tool returns the code of the fault, such as `connect.failed` or `config.invalid`, with the fix.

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
- `config.permissions`: the profile file or a key file is readable by others. Run `chmod 600` on it. A bearer token file with an open mode still counts, and `token_list.line_ignored` names it.
- `config.malformed`: the profile file is not valid TOML. The error names the line.
- `config.format`: the profile `format` number is unknown or newer than this build. Upgrade OwnPG, or lower the format.
- `config.invalid`: a setting is out of range or missing. The error names the setting, the value, and the range, and the remedy names the flag and environment variable that set it.
- `config.unwritable`: the profile file could not be written. Check the directory and its permissions.
- `profile.unknown`: the named profile is not in the file. Run `ownpg config show` or `ownpg config init`.
- `database.missing`: no database was named and no source supplied one. Pass `--database`.
- `database.not_created`: the server runs, and the database it was started for does not exist yet. Send the `pg_database` call in `nextCalls`; the next call finds the database, and nothing has to restart. In read-only mode, create it with another client.
- `dsn.invalid`: the connection string could not be read. Fix the keyword or the value.

## Connection

- `connect.failed`: PostgreSQL refused the connection or could not be reached. The message names the cause, and the remedy fits it: a refused sign-in, no free connection, a server that is starting, a certificate, or an address where nothing answers. After a corrected password, address, or certificate, reconnect the MCP server or restart `ownpg serve --http`, because a running server keeps the settings of its start.
- "the password was not sent": a remote server without TLS asked for the password in clear text. Turn TLS on at the server and set `sslmode=require` or `verify-full`, or change `password` to `scram-sha-256` in its `pg_hba.conf`.
- `connect.tls`: the TLS handshake failed. Check `--sslmode` and `--sslrootcert`.
- `role.refused`: `--strict-role` refused the role because it is a superuser, an `rds_superuser` member, or has `BYPASSRLS`. Connect as a narrower role.
- `ssh.failed`: the SSH tunnel failed. Read the cause, then check the bastion, the key, and the user. Only an RSA key of less than 2048 or more than 4096 bits needs the program `ssh` on this machine. A bastion that takes RSA keys only with SHA-1 signatures, or that shares no algorithm with the built-in client, needs `--ssh-transport system`. A key file that is encrypted in an older form opens after `ssh-keygen -p -f FILE`, which writes the same key in the form of today.
- `ssh.host_key_unknown`: the key of a host on a public address is not known; a host on a local address is recorded on first use. Compare the fingerprint, then pass `--ssh-trust-new-host` on first use.
- `pool.exhausted`: every pooled connection is busy. Wait and retry, or raise `OWNPG_POOL_SIZE`.
- `server.not_ready`: the HTTP server is not ready. Wait and retry once, then read `/healthz/ready` and `ownpg doctor`.

## Transactions and handles

- `handle.state`: the message says what state the handle is in, and `remedy` and `nextCalls` fit that state. A handle that was rolled back, expired, or lost needs a new `begin` and the statements again. One that is committed needs nothing, because its changes are saved. When the connection was lost during the commit, or the server does not know the handle, the rows tell what is there, so read them before you send anything again. One that is still open wants a commit or a rollback; a cursor that is gone means the query runs again; and when a change of the server itself is running, the same call works after `afterSecs`. An idle handle expires after 60 seconds.
- `confirmation.required`: a destructive call needs a confirmation. Show the user the effect, dry run first when the tool takes `dry_run: true`, then pass `confirm: true`. The remedy names `dry_run` only for a tool that accepts it.
- `commit.outcome_unknown`: the connection dropped while a write was finishing, or while `pg_restore` or `psql` ran, Patroni never answered a cluster action, or `pg_restore` started and ended without a clear answer. The change may have taken effect. Check the rows, or the cluster state, before any retry; when the message names the transaction, `nextCalls` holds the query that says how it ended. A `run_once_key` stays held after this code, so a repeat with the same key returns it again instead of writing twice; once the check shows the change is missing, retry with a new key.
- `call.cancelled`: the client cancelled the call. The running statement or program was stopped, an open transaction of the call was rolled back, and a database or a slot the call had made was dropped. Statements that committed on their own before the cancel keep their effect.

## SQL and extensions

- `sql.failed`: PostgreSQL rejected the statement. The message is the one of the server, with its `sqlstate`, and for common ones the remedy names the next step: `cascade` for 2BP01, where the message lists what depends on the object, `pg_list_objects` for an unknown name, `pg_describe` for an unknown column, `pg_locks` for a lock.
  - `extension "NAME" is not available` means that its package is not on the database host. Install the package there, then call `pg_extension` again.
- `extension.missing`: an extension the tool needs is not installed. Install it with `pg_extension`, or ask the operator when the role may not.
- `extension.outdated`: the extension is older than the tool needs. Update it with `pg_extension` and `operation: update`.
- `privilege.missing`: the database role lacks a privilege. The message names it, and the remedy holds the statement that a database administrator runs. The same code comes from `pg_dump`, `pg_basebackup`, `pg_vacuum`, and `pg_analyze`.
- `object.busy`: something blocks the copy, rename, or drop of a database, or the drop of a slot or a tablespace. The message names it, and `nextCalls` clears the way: `pg_backend` ends a session, `pg_run_write` ends a prepared transaction, `pg_tablespace` with `operation: move` takes objects out of a tablespace, and `pg_database` with `operation: alter` and `tablespace` moves a whole database out of it. Dropping a database also takes `force: true`, which ends its sessions. A subscription in the database, or a slot that is being read, blocks the drop even then, and the answer names it with the call that removes it.
- An index build that ran out of time: the answer names the invalid index it left, with the calls that build it again or drop it. A copy that a concurrent `pg_reindex` left is only dropped. Send `timeout_seconds` for a large index.
- `host_binary.missing`: a host program is not on `PATH`, and the remedy says what works in its place. Install the PostgreSQL client tools, or set `--pg-bindir` to the directory that holds the program.
- `subprocess.failed`: a host program ran and failed. The message holds its last lines. Check that the program is at the server's major version or newer.
  - `no password supplied` from `pg_upgrade transfer`: send `new_datadir`, so the sign-in goes over the local socket of the new server.
- `update.failed`: the release check could not reach the GitHub API or read its answer. Check the network, then run `ownpg update` again.

## Replication, recovery, and upgrade

- A new subscription stays at zero rows: call `pg_subscription` with `operation: list`. `tables` shows the state of each table, and `apply_error_count` and `sync_error_count` count the failures. The server log of the receiving side holds the reason.
- `check` of `pg_recovery` did not pass: PostgreSQL could not read the settings of the new folder, and the detail holds its own words. Do not start that folder.
- The recovered server ends with `recovery ended before configured recovery target was reached`: the archive does not reach the target yet. Archive the current WAL file with `SELECT pg_switch_wal()`, then prepare a new folder.
- `pg_upgrade` refuses to run because a server is running: the message names the folder and the command that stops it. After a run that was stopped at its time limit, the answer names the server that still runs. After any failed run, the remedy lists the steps back to the old server.
- PostgreSQL does not start after `pg_configure` changed a setting that needs a restart: the note of that answer names the line and the file. Delete the line in `postgresql.auto.conf`, then start the server.

## Audit

- `audit.tampered`: the audit chain does not verify. Treat every line from the named one onward as unverified. A line that a crash cut off, and lines after the last checkpoint, do not count as tampering; `ownpg audit verify` names them.
- `audit.unwritable`: the audit log cannot be written. A start fails with this code only under `audit_on_failure = refuse-writes` or `refuse-all`.
- `audit.degraded`: the audit log cannot be written, and `audit_on_failure = refuse-writes` or `refuse-all` refuses the call. Check the path and the disk.
- "this change is not in the audit log" in `notes`: the change was made, and its audit line was not. The text after the colon is the cause, such as a full disk. Nothing has to be restarted once it is fixed.

## Problems of OwnPG itself

An answer lists these under `problems`, and so do `pg_doctor` and `ownpg doctor`. The words in brackets are the level and who can fix it: `agent`, `operator`, `tool_itself` (it solves it alone), or `developer`. "Failures and interruptions" in [operations.md](operations.md#failures-and-interruptions) says when each one is told.

- `alert_rules.unreadable` (damaged, operator): `alerts.json` is damaged or gone. Effect: pg_alerts does not see the newest rules. Fix: correct the file named here; the next call reads it again.
- `audit_log.gone` (data_lost, operator): somebody removed, moved, or emptied the audit file while the server wrote to it. Effect: the lines written before are no longer there; the log goes on from the last one. Fix: find out who removed, moved, or emptied the file, and bring its lines back from a copy when they are needed; OwnPG closes and removes its audit files itself, so keep any other log rotation away from them.
- `audit_log.unwritten` (reduced, operator): the audit log cannot be written. Effect: the log misses the calls made until then, and a line in it will count them. Fix: make the folder of the audit log writable, or free space on its disk; writing resumes on its own.
- `audit_log.upkeep` (reduced, operator): an old log cannot be removed, or the checkpoint beside the log cannot be written. Effect: calls are recorded, but the care of the log files does not work, so old files can stay. Fix: check the owner and the permissions of the folder of the audit log.
- `backup.due` (reduced, agent): the stored policy asks for a backup. Effect: a loss now would cost everything since the last backup. Fix: run the backup that the stored policy asks for. When no backup can run on this machine, the operator has to act, and the message names the step.
- `backup.empty` (failed, agent): a backup holds no table while the database has some, for example because it saved one empty schema. Effect: the newest backup brings no table back; older backups were kept. Fix: take a backup of the whole database, or name the schema that holds the tables.
- `backup.folder_unreadable` (reduced, operator): the backup folder or the stored policy cannot be read. Effect: nobody can tell whether a backup is due. Fix: make the output folder readable for the user that runs OwnPG. For the policy file, make `backup-policy.json` readable, or delete it when no policy is wanted.
- `backup_policy.damaged` (damaged, agent): `backup-policy.json` was damaged and was moved aside. Effect: no policy counts, so nothing reminds of a backup. Fix: store the policy again with pg_backup_policy_set, with the numbers the user wants.
- `caller_policy.unknown_tool` (reduced, operator): `callers.json` names a tool that does not exist. Effect: the unknown name allows nothing, and the rest of the list counts. Fix: write the tool name as tools/list shows it.
- `caller_policy.unreadable` (damaged, operator): an edit of `callers.json` cannot be read. Effect: nobody gets more access than before the edit. Fix: correct the file named here; the next call reads it again. When the file is gone for good, write `{"callers": {}}` into it.
- `database.unreachable` (failed, operator): PostgreSQL, its bastion, or TLS does not answer, or the sign-in fails. Effect: no call that needs the database works. Fix: start PostgreSQL, or correct the address, the role, or the password; the next call connects on its own.
- `files.left_behind` (reduced, operator): a temporary file cannot be removed. Effect: files of ended runs stay on the disk, and some can hold rows. Fix: check the permissions of the files named here, or remove them.
- `http.unaccepted` (reduced, operator): the HTTP listener cannot take a new connection. Effect: new clients can wait or fail to connect. Fix: raise the number of open files the process may have, or stop clients that hold connections.
- `internal.error` (failed, developer): a bug in OwnPG. Effect: the call that hit it did not do its work to the end; other calls go on. Fix: report it with the code, the version, the time, the count, and the place.
- `key_set.unreachable` (reduced, operator): the OAuth keys cannot be fetched. Effect: the known keys count for up to 30 minutes; after that no token is accepted. Fix: check that the key endpoint answers.
- `lock.caller_gone` (reduced, operator): a caller over HTTP holds an advisory lock and sent no call for 15 minutes. Effect: every session that wants this lock waits for it. Fix: the caller releases it with the statement named here; without him, remove his token or restart the server.
- `lock.lost` (failed, agent): the connection that held an advisory lock ended. Effect: the lock no longer protects the work it was taken for. Fix: take the lock again before that work goes on.
- `log_file.unwritten` (reduced, operator): the file of `--log-file` cannot be opened or written. Effect: log lines reach stderr only. Fix: make the log folder writable, or free space on its disk.
- `login.warned` (reduced, operator): PostgreSQL gave a warning when OwnPG signed in. PostgreSQL 19 warns of a password that ends within seven days and of one stored as MD5, and 15 and later warn of a changed collation version. Effect: calls work now, and what the warning names can stop or mislead them later. Fix: set a new password for the role, stored as SCRAM, and give it to OwnPG; for a changed collation version, rebuild the indexes over text and run `ALTER DATABASE ... REFRESH COLLATION VERSION`.
- `masking_rules.unreadable` (damaged, operator): `masking.json` is damaged or gone. Effect: the last good rules stay in force; when none were read since the start, every read is refused. Fix: the operator corrects the file named here; where `pg_masking_rules_set` is loaded, it writes the rules anew. When the file is gone for good, write `{"columns": []}` into it.
- `metrics.unsent` (reduced, operator): the metrics do not reach their collector. Effect: the collector misses the numbers of this time. Fix: check that the collector answers at the address of the setting.
- `problems.damaged` (damaged, tool_itself): the record of the problems was damaged and was moved aside. Effect: problems and cut-off calls from before are no longer listed. Fix: nothing has to be done; the damaged file is kept for 30 days.
- `problems.unwritten` (reduced, operator): the record of the problems cannot be kept on the disk. Effect: problems are told now, and forgotten at the next start. Fix: make the data folder writable, or free space on its disk.
- `program.replaced` (reduced, operator): another version was installed while this server runs. Effect: this server goes on with the older version. Fix: reconnect the server to load the new one (/mcp in Claude Code). Over HTTP, the operator restarts `ownpg serve --http`.
- `run_once.damaged` (damaged, agent): the file of the `run_once_key` values was damaged and was moved aside. Effect: a key from before may no longer be known, so a repeated call could run twice. Fix: look whether the work is done before you repeat a call from before.
- `run_once.unwritten` (reduced, operator): the `run_once_key` values cannot be kept on the disk. Effect: a run_once_key protects a call only in this server, and only until it stops. Fix: make the data folder writable, or free space on its disk.
- `saved_tables.old_form` (failed, operator): a table that an earlier release made could not be moved to the new form. Effect: the migration and approval tools that write these tables can fail. Fix: let the owner of the tables start OwnPG once with a mode that writes.
- `server.start_failed` (failed, operator): a setting, a flag, or a file keeps the server from working. Effect: no tool works until this is solved. Fix: do what the message says; the next call tries again.
- `sessions.unreleased` (reduced, tool_itself): an expired cursor or transaction could not be released. Effect: an expired cursor or transaction can hold its locks a little longer. Fix: nothing has to be done; the next sweep tries again.
- `settings.access_ignored` (failed, operator): a variable about access, such as the mode, the schema, or the sign-in, has a name that OwnPG does not know, or no value, so it does nothing. Effect: a limit or a sign-in that the operator set is not in force, so callers can have more access than he meant. Fix: correct the name of the variable, give it a value, or remove it, then reconnect; `pg_doctor` shows the mode and schema that count now. Over HTTP, the operator restarts `ownpg serve --http`.
- `settings.ignored` (reduced, operator): a setting or a password file does not count. Effect: OwnPG works without the settings named here. Fix: correct or remove them, then reconnect. Over HTTP, the operator restarts `ownpg serve --http`.
- `settings.updated` (recovered, tool itself): the first start of a new version brought a settings file up to date: a key that is gone was removed or got its new name, or the default of an earlier version was removed. The message names the lines and the reason. Effect: every other line stays as it was. Fix: nothing has to be done; the old file lies beside the new one for 30 days.
- `shutdown.unfinished` (failed, agent): the last stop of the server ran out of time. Effect: PostgreSQL rolled back what was open; the audit log can miss the last lines. Fix: look at the last change of that session before you build on it.
- `skill.not_installed` (reduced, operator): a copy of the agent skill could not be written. Effect: an agent can read an older skill file; the resource skill://ownpg/SKILL.md is current. Fix: do what the message says, run `ownpg skill install`, then reconnect.
- `ssh.host_key_unrecorded` (reduced, operator): the key of a new bastion was accepted and could not be written down. Effect: the next connection cannot notice when the bastion shows another key. Fix: make the known hosts file writable, or connect once with ssh.
- `token_list.line_ignored` (reduced, operator): a line of the token list does not count as written, or others can read the file. Effect: the other tokens work as before. Fix: correct the lines named here; the next request reads the file again.
- `token_list.unreadable` (damaged, operator): an edit of the token file cannot be read. Effect: no new token is accepted, and a removed one still opens its access. Fix: correct the file named here; the next call reads it again.
- `traces.unsent` (reduced, operator): the traces do not reach their collector. Effect: the collector misses the traces of this time. Fix: check that the collector answers at the address of the setting.
- `work.interrupted` (failed, agent): a call was cut off. Effect: the work may be done in part. Fix: look at what is there, then go on from it.

## Tools, arguments, and scopes

- `argument.invalid`: a field is missing or has the wrong shape. The error names the field, and the remedy says what the field is for and where the full guide of the tool is. On the command line, `--help` lists the bounds.
- `run_once.answered`: the call with this `run_once_key` ran before a restart, or in another server on the same data directory. Nothing ran again, and only the stored answer is gone. Read the rows when you need the result.
- `run_once.full`: the server holds 4,096 `run_once_key` values and the call did not run. Wait the seconds the remedy names, or send the call once without a key.
- `source.refused`: the `Host` or `Origin` header is not one this server accepts. The remedy names the setting: `OWNPG_PUBLIC_URL`, `OWNPG_ALLOWED_HOSTS`, or `OWNPG_ALLOWED_ORIGINS`.
- `scope.insufficient`: the caller's token does not grant the tool's scope. Ask the operator for the grant; a retry will fail the same way.
- `policy.refused`: the caller policy for this token does not allow the tool, the resource, or the prompt. Ask the operator to widen `callers.json`.
- `policy.budget_spent`: the calls of this caller for the minute or for 24 hours are used up. The remedy and `afterSecs` say how long to wait; REST answers 429 with `Retry-After`.
- `approval.required`: the operator set `require_migration_approval`. Send the `pg_approval` request in `nextCalls`, let another caller approve it, then repeat the call with its `approval_id`.
- `confirmation.declined`: the person at the client said no, and nothing ran. Ask what they want in its place.
- `sql.failed` with a withheld message: masking rules exist, and the statement touches a table with a masked column. The SQLSTATE names the failure class; ask the operator to look up the message in the PostgreSQL log.
- `token.missing`, `token.invalid`, and `token.unchecked` (REST only): no token came, the token is unknown or expired, or the key server could not be asked, or its key is newer than the last look at the key set. The last one is worth a retry after the seconds in `Retry-After`.
- `rate.limited` (REST only): too many wrong sign-ins came from this address. `Retry-After` holds the seconds to wait.
- `request.too_large` and `request.media_type` (REST only): the body is over `OWNPG_BODY_CAP_BYTES`, or it is not sent as `application/json`.
- `tool.not_found`: no tool has that name. `tools/list`, or `GET /v1/tools` over REST, names the tools this server answers.
- `tool.not_loaded`: the tool exists, and this server does not load it. The message names the cause, such as the access mode or a tool group that is off, and who can change it.
- `prompt.not_loaded` and `prompt.not_found`: the plan needs a tool that this server does not load, which the message names, or no plan has that name.
- `protocol.failed`: the protocol layer failed, or OwnPG had an internal error. With `internal.error` under `problems` it is a bug: report it with the version and the place named there.

## Masked answers

- A column reads `***` under a name that no rule holds: `notes` in the answer says which masked column it comes from, or why its source could not be found.
- A note says that a column now holds values from a masked one: the write copied them. Add a rule for that column with `pg_masking_rules_set` to hide it too.

## Command line and build

- `command.unknown`: the command name is not one OwnPG knows. `ownpg --help` lists them.
- `input.unreadable`: an input file could not be read. Check the path.
- `output.unwritable`: an output file could not be written. Check the path and the free space.

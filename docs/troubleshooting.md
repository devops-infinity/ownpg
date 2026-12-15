# Troubleshooting

Every failure carries a stable code and a remedy, and sometimes `nextCalls`, typed follow-up calls with `tool`, `arguments`, `reason`, and an optional `afterSecs`. MCP puts all of it in `structuredContent`; REST returns an RFC 9457 problem body with `application/problem+json`; the command line prints the message and the remedy on stderr and exits with a class: 0 success, 1 runtime failure, 2 usage or configuration error, 4 refused by policy, 5 external failure, 130 interrupted, 101 a bug.

Start with `ownpg doctor` when the fault is about the connection, the role, or a setting. It reports each check and the layer that set each value.

## Statements

- `statement.unparsable`
  - Cause: the statement did not parse.
  - Fix: correct the syntax, or use a tool that takes structured arguments. A migration file reports the file name and statement number.
- `statement.multiple`
  - Cause: one call takes one statement, and the input held more.
  - Fix: split the script and run the statements in order, or inside a transaction handle. `pg_migration_apply` takes a whole file and classifies every statement.
- `statement.refused`
  - Cause: the access mode or a safety rule refused the statement. The rule field names the reason.
  - Fix: use the tool family the remedy names, or ask the operator for a mode that allows it. Do not rephrase the statement to get around the rule.

## Configuration and profiles

- `config.unreadable`: the profile file could not be read. Check the path and its permissions.
- `config.too_large`: the profile file is past its size limit. Remove the stale content.
- `config.permissions`: the profile or token file is readable by others. Run `chmod 600` on it.
- `config.malformed`: the profile file is not valid TOML. The error names the line.
- `config.format`: the profile `format` number is unknown or newer than this build. Upgrade OwnPG, or lower the format.
- `config.invalid`: a setting is out of range or missing. The error names the setting, the value, and the range, and the remedy names the flag and environment variable that set it.
- `config.unwritable`: the profile file could not be written. Check the directory and its permissions.
- `profile.unknown`: the named profile is not in the file. Run `ownpg config show` or `ownpg config init`.
- `database.missing`: no database was named and no source supplied one. Pass `--database`.
- `dsn.invalid`: the connection string could not be read. Fix the keyword or the value.

## Connection

- `connect.failed`: PostgreSQL refused the connection or could not be reached. Read the `detail`, check the host, port, and server state.
- `connect.tls`: the TLS handshake failed. Check `--sslmode` and `--sslrootcert`.
- `role.refused`: `--strict-role` refused the role because it is a superuser, an `rds_superuser` member, or has `BYPASSRLS`. Connect as a narrower role.
- `ssh.failed`: the SSH tunnel failed. Read the cause, then check the bastion, the key, and the user.
- `ssh.host_key_unknown`: the host key is not known. Compare the fingerprint, then pass `--ssh-trust-new-host` on first use.
- `pool.exhausted`: every pooled connection is busy. Wait and retry, or raise `OWNPG_POOL_SIZE`.
- `server.not_ready`: the HTTP server is not ready. Wait and retry once, then read `/healthz/ready` and `ownpg doctor`.

## Transactions and handles

- `handle.state`: the transaction handle is unknown, closed, or expired. Begin another one. An idle handle expires after 60 seconds.
- `confirmation.required`: a destructive call needs a confirmation. Show the user the effect, dry run first when the tool takes `dry_run: true`, then pass `confirm: true`. The remedy names `dry_run` only for a tool that accepts it.
- `commit.outcome_unknown`: the connection dropped during COMMIT. Check the row state or the audit log before any retry.
- `call.cancelled`: the client cancelled the call. Nothing outside a transaction handle is left half applied.

## SQL and extensions

- `sql.failed`: PostgreSQL rejected the statement. The `detail` holds the server message and `sqlstate`.
- `extension.missing`: an extension the tool needs is not installed. Install it outside the tool, or ask the operator.
- `extension.outdated`: the extension is older than the tool needs. Update it, or ask the operator.
- `host_binary.missing`: a host program is not on `PATH`. Install the PostgreSQL client tools, or set `--pg-bindir` to the directory that holds the program.
- `subprocess.failed`: a host program ran and failed. Read its own message above, and check that the program is at the server's major version or newer.
- `update.failed`: the release check could not reach the GitHub API or read its answer. Check the network, then run `ownpg update` again.

## Audit

- `audit.tampered`: the audit chain does not verify. Treat every line from the named one onward as unverified.
- `audit.unwritable`: the audit log cannot be written. Writes are refused on purpose.
- `audit.degraded`: the audit log is failing and `audit_on_failure` decided how to continue. Check the path and the disk.

## Tools, arguments, and scopes

- `argument.invalid`: a field is missing or has the wrong shape. The error names the field; the tool schema lists the bounds.
- `scope.insufficient`: the caller's token does not grant the tool's scope. Ask the operator for the grant; a retry will fail the same way.
- `policy.refused`: the caller policy for this token does not allow the tool, or its minute or day budget is spent. Ask the operator to widen `callers.json`, or wait for the window to reset.
- `tool.not_found` (REST only): no tool has that name. `GET /v1/tools` lists the tools this server answers.
- `protocol.failed`: the protocol layer failed. This is a server fault; report it with the log line.

## Command line and build

- `command.unknown`: the command name is not one OwnPG knows. `ownpg --help` lists them.
- `input.unreadable`: an input file could not be read. Check the path.
- `output.unwritable`: an output file could not be written. Check the path and the free space.

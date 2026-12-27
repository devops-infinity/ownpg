# Configuration

OwnPG resolves each setting from the first source that names it:

1. A command-line flag.
2. An `OWNPG_*` environment variable.
3. The profile file named by `--profile` or `OWNPG_PROFILE`.
4. The libpq environment variables and files: `PGHOST`, `PGHOSTADDR`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGAPPNAME`, `PGOPTIONS`, `PGCONNECT_TIMEOUT`, `PGSERVICE`, `PGSERVICEFILE`, `PGSYSCONFDIR`, `PGPASSFILE`, and for TLS `PGSSLMODE`, `PGSSLROOTCERT`, `PGSSLCERT`, `PGSSLKEY`, `PGSSLNEGOTIATION`, and `PGCHANNELBINDING`. One that asks for a guarantee that OwnPG cannot give, such as `PGREQUIREAUTH`, stops the start.
5. A built-in default.

The host and its address belong together: a `hostaddr` or `PGHOSTADDR` counts only when it comes from a source at least as high as the one that names the host, and OwnPG warns when it leaves one out.

`ownpg config path` prints the folders of this machine. Without `XDG_` variables they are:

- Linux: the profile file in `~/.config/ownpg`, the data in `~/.local/share/ownpg`, and the logs in `~/.local/state/ownpg/logs`.
- macOS: the same folders for the profile file and the data, and the logs in `~/Library/Logs/ownpg`.
- Windows: `config` and `data` in `%APPDATA%\devops\ownpg`.

`ownpg config show` prints every resolved value with the layer it came from, and a secret shows as `set`, never as its value. `ownpg man` lists every setting, its flag, and its environment variable.

## The profile file

`ownpg config path` prints the profile file path and the data and log directories. `ownpg config init` writes a starter file, and `ownpg config init --force` replaces one that exists. A profile is one `[profiles.<name>]` table.

Two switches belong to the operator. A caller cannot change either.

- `allow_masking_changes` (or `OWNPG_ALLOW_MASKING_CHANGES`) is on by default, so a caller with the write scope can replace the column masking rules with `pg_masking_rules_set`. Set it to off to lock the rules: a caller can then only read them, and you edit `masking.json` yourself.
- `require_migration_approval` (or `OWNPG_REQUIRE_MIGRATION_APPROVAL`) is off by default. Set it to on to make `pg_migration_apply` and `pg_migration_undo` refuse a file that comes without an approved `approval_id`.

A profile covers the mode, the database, the schema, the connection string, TLS, timeouts, row and byte caps, the strict-role check, the extra tool groups, the audit log, and SSH. `ownpg man` lists every key with its meaning, type, default, flag, and variable. A relative path in a profile counts from the folder of the profile file.

### Upkeep of the settings files

The first start of a new version brings the profile file, `callers.json`, and `backup-policy.json` up to date by itself. It removes a key that is gone, gives a renamed key its new name with its value, removes a value that only wrote down the default of an earlier version, and takes a tool that is gone out of the lists of `callers.json`. Every other line, its comments, and its order stay.

- It looks at a file once per version. A value that you write again after that stays.
- It never opens access: the mode, the sign-in, the schema, the masking switch, the audit rules, and paths keep their value, also when it was a default once.
- The old file lies beside the new one for 30 days, as `profiles.2026-12-23.toml` for example.
- A file that cannot be parsed, belongs to another user, is read-only, or was written by a newer version is not touched.
- The next answer names what changed and why, and `ownpg doctor` lists it.

### Names that OwnPG does not know

A misspelled `OWNPG_` variable does nothing. OwnPG names it, with the nearest right name and never with its value, in the log, in `ownpg doctor`, and in the next answer. When it is about access, such as `OWNPG_MOD` or `OWNPG_READ_ONLY`, it is the problem `settings.access_ignored`, told in every new session until it is corrected. An empty variable about access, such as `OWNPG_MODE=` from a script whose own variable was not set, does nothing either and is told in the same way.

## Secrets

- A password comes from `OWNPG_PASSWORD`, a whole connection string in `OWNPG_DSN`, a profile stored in the OS keychain, or the libpq sources. Never pass a password as a flag.
- `ownpg config set-password <name>` reads a password without echo and stores it in the platform keychain. `ownpg config unset-password <name>` removes it. Both commands change only their own lines in the profile file. When the keychain cannot be reached, `unset-password` still clears the setting and says so, and the other password sources count. The SSH key passphrase has the matching `set-ssh-passphrase` and `unset-ssh-passphrase` commands.
- A keychain entry belongs to the profile file and to the user, host, and port it was saved for. `keychain_scope = "target"` shares one entry across profile files that point at the same server.
- A bearer token file should be readable by its owner only (`chmod 600`). The server serves with another mode and warns in the log.

## The connection

- `--database` is required. It is the database a call works in when it names no other.
- `--schema` defaults to `public`. When you set it, on any layer, the server is limited to that schema in every database. When you leave it out, every schema the role can reach is open and `public` is only the default.
- `--mode` defaults to `read-write`. `--mode read-only` loads the tools that read and holds every statement to reading.
- A call with `database` opens connections to that database of the same server on demand, with the same role. At most eight databases stay open beside the served one, and one without work is closed after two minutes. A password file is read again for the line of that database.
- `--host`, `--port`, and `--user` set the server and the role. A whole libpq connection string in `OWNPG_DSN` fills in what no flag, `OWNPG_*` variable, or profile key sets, and wins over the libpq variables and files.
- `--sslmode` takes the libpq meaning of each value and defaults to `prefer`. `--sslrootcert` takes a file or `system` for the platform trust store. A connection to a loopback address or a Unix socket logs no TLS warning; a remote host with an unverified or unencrypted connection logs one.
- With `prefer` and `allow`, a remote server that offers no TLS never gets the password in clear text: the connection fails and the message says what to change. `require` and stricter never connect without TLS. `disable` sends what the server asks for, so use it only on a network you trust.
- `--ssh [USER@]HOST[:PORT]` reaches PostgreSQL through a bastion, with the built-in client or the system `ssh` command. The built-in client signs in with Ed25519 and ECDSA keys and with RSA keys of 2048 to 4096 bits, also in the older PEM form of a cloud provider, with or without a passphrase. An RSA key of another size goes through the system `ssh` command on its own, on macOS and Linux; the error names that program when it is missing. A host on a local address (as defined under [HTTP settings](#http-settings)) has its key recorded in the known hosts file on first use; `--ssh-trust-new-host` does the same for a public host. A key that differs from the recorded one is always refused.
- `--strict-role` refuses to start as a superuser, an `rds_superuser` member, or a role with `BYPASSRLS`. It is on by default with `--http`.

## Tool groups

Every group the access mode allows loads on its own: read, write, transactions, ddl, roles, maintenance, monitoring, and host in read-write mode, and read, monitoring, and host in read-only mode. `--tools` (or `OWNPG_TOOLS`) names the optional groups to load when you want fewer. The read tools always load, and so do the write and transaction tools in a mode that writes. A named group the access mode does not allow is refused at startup. A host tool whose PostgreSQL program is missing still loads: its call answers `host_binary.missing` with what works in its place. In write-only mode, the host tools that read rows or roles out (`pg_dump`, `pg_dumpall_globals`, `pg_basebackup`, and `pg_backup_run`) are not loaded, and `pg_copy` with direction out is refused.

## Limits

Each limit is an environment variable in seconds or a count.

- `OWNPG_STATEMENT_TIMEOUT` (30), `OWNPG_LOCK_TIMEOUT` (5), `OWNPG_TRANSACTION_TIMEOUT` (300), and `OWNPG_CONNECT_TIMEOUT` (10).
- `OWNPG_HANDLE_EXPIRY` (60) for an idle transaction handle, and `OWNPG_CURSOR_EXPIRY` (30) for an idle cursor.
- `OWNPG_ROW_CAP` (100) and `OWNPG_BYTE_CAP` (262,144 bytes) per result.

## HTTP settings

- `--http` turns on the listener. `--bind` sets the address and defaults to `127.0.0.1:8765`. `--auth` is `none`, `bearer`, or `oauth`.
- `OWNPG_PUBLIC_URL`, `OWNPG_ALLOWED_HOSTS`, `OWNPG_ALLOWED_ORIGINS`, and `OWNPG_TRUSTED_PROXIES` control the public address and the requests that are admitted.
- With no list set, `/v1` and `/metrics` accept any `Host` and `Origin` when a token is required; with `--auth none` they accept only what `/mcp` accepts. `/mcp` accepts the bind address, the public URL, and every local address or name, so a client on the same network needs no list. Local means loopback, a private or link-local address, `100.64.0.0/10`, a name without a dot, and a name under `.localhost`, `.local`, `.lan`, `.home`, `.home.arpa`, `.internal`, `.corp`, or `.localdomain`. A public host name needs `OWNPG_PUBLIC_URL` or a list.
- A list you set replaces these defaults on every route.
- `OWNPG_BODY_CAP_BYTES` (1 MiB), `OWNPG_MAX_CONNECTIONS`, `OWNPG_POOL_SIZE` (4), and `OWNPG_SHUTDOWN_SECONDS` (10).
- `OWNPG_OLDER_CLIENT_SESSIONS=true` keeps an `Mcp-Session-Id` session for clients on protocol revisions before 2026-07-28. A session ends after 5 minutes without a request.
- `OWNPG_BEARER_TOKENS_FILE` or `OWNPG_BEARER_TOKENS` holds one token per line: the token, the grant, and an optional name. The grant is `read-only`, `write-only`, `read-write`, or a comma list of `ownpg:read`, `ownpg:write`, `ownpg:ddl`, `ownpg:roles`, `ownpg:maintenance`, and `ownpg:host`.
- `OWNPG_OAUTH_ISSUER`, `OWNPG_OAUTH_JWKS_URL`, and `OWNPG_OAUTH_AUDIENCE` configure OAuth. Both URLs use HTTPS, and plain HTTP works when they are on a local address.

## Caller policy

A file named `callers.json` in the data directory limits what a named caller may do. `ownpg config path` prints the data directory.

```json
{
  "callers": {
    "reader": { "tools": ["pg_health", "pg_run_query"], "callsPerMinute": 60, "callsPerDay": 1000 }
  }
}
```

The caller name is the bearer token name. `tools` restricts the tool list the caller sees and every call it makes; `callsPerMinute` and `callsPerDay` bound its calls. A call past the limit, or to a tool the rule does not allow, is refused: a call past the limit with `policy.budget_spent` and 429, a tool the rule does not allow with `policy.refused` and 403.

The rule also holds for the MCP resources and prompts, because they give out the same data. The schema resource and the resource list need `pg_list_objects`, and a table resource needs `pg_describe`. The prompts need the tools they work with: `diagnose_slow_query` needs `pg_explain` and `pg_describe`, `review_indexes` needs `pg_describe`, and `plan_column_change` needs `pg_describe` and `pg_doctor`. `start_project_database` and `retire_database` need `pg_database`, `change_schema_safely` needs `pg_migration_create` and `pg_migration_apply`, `restore_after_loss` needs `pg_backup_list`, `pg_recovery`, and `pg_restore`, `tune_slow_database` needs `pg_triage` and `pg_explain`, and `move_to_new_version` needs `pg_upgrade`. The guide of a tool, `ownpg://tools/{name}`, needs that tool. A caller sees only what its rule allows, and each request counts against the same budget as a tool call. The agent skill stays readable for every caller.

A caller with no rule is unrestricted. A name of no tool in a list grants nothing, and `pg_doctor` names it under `problems`. A budget of zero is a mistake in the file: at the start it closes every tool until it is corrected.

An edit counts at the next call, without a restart. A file that cannot be read, or that is gone, leaves the last good rules in force, and the next answers say so. Write `{"callers": {}}` to lift every rule.

## Logging

`-v` adds detail and repeats for trace, `-q` quiets it, `--log-format` takes `text` or `json`, and `--log-file` writes a rotated file. `RUST_LOG` composes with the flags.

## Text output

- `--color` takes `auto`, `always`, or `never`, and also rules the help and the usage errors. With `auto`, a `NO_COLOR` that is not empty turns color off, then a `CLICOLOR_FORCE` that is neither empty nor `0` turns it on, then `CLICOLOR=0` turns it off, then a terminal gets color unless `TERM` is `dumb` or, outside Windows, not set.
- Text wraps to the terminal. `COLUMNS` gives the width only on a terminal that reports no size. Without a terminal nothing is wrapped, and only `--color always` or `CLICOLOR_FORCE` colors the text.
- JSON, the completion script, the manual page, the bill of materials, the agent skill, the starter profile, exported audit records, and `--version` never carry color.
- A path or a command is never broken over two lines. An error goes to stderr as `error:`, then `cause:`, `tried:`, `fix:`, and `code:`, and a part with nothing to say is left out.
- The text can change between releases. A script reads `--format json`, which `doctor`, `config show`, `config path`, `skill auto-install status`, `update`, and `version` take, and the exit code.

## Agent skill

- `ownpg skill install --to TARGET` writes the built skill. `TARGET` is `claude` (`~/.claude/skills`), `agents` (`~/.agents/skills`), `commandcode` (`~/.commandcode/skills`), `auto`, or an absolute skills folder. `--dry-run` reports the change and writes nothing.
- `auto` writes only for a tool whose own folder exists: `~/.claude`, `~/.agents` or `~/.codex`, and `~/.commandcode`. With none of them it writes nothing and says so. A named target creates its folder.
- An install replaces the copy that is there, also an edited one, and keeps no copy of the old text.
- A linked folder or file is written through: the text goes to the place the link points to, and the link stays. The output names the real path.
- `serve` and `ownpg` with no command run the `auto` install at startup. A replaced copy is logged with the file, the reason, and the way to stop it. An unchanged copy, or a machine with none of those folders, logs nothing.
- `ownpg skill auto-install off` stops the startup install, `on` starts it again, and `status` says whether it is on and what decides it. `status --format json` prints the same facts as JSON.
- The switch is the `skill-auto-install` file in the data directory, holding `on` or `off`. `OWNPG_SKILL_AUTO_INSTALL` set to `on` or `off` wins over the file. With neither set, the install is on. A value that is neither is reported and ignored.
- `.ownpg-skill-build` in each tool's skills folder holds the version that wrote the skill and the SHA-256 of its text. The startup install of an older build keeps the copy of a newer one. `ownpg skill install` always writes.
- Each folder is handled on its own, so an unreadable file or a read-only folder is reported and the others still get their copy.
- `ownpg doctor` reports the switch and each copy, and names the tools without a folder here in one sentence, because nothing is checked for them. In its JSON the detail of a copy starts with current, missing, differs, or newer.

## Automation files

- `run-once/` keeps the `run_once_key` values of 24 hours, one file per server and database, so a key counts after a restart and for a second server on the same data directory. A line holds the caller, the tool, the key, a keyed fingerprint of the arguments, the state, the time, and the run of the server, never an argument or an answer. A damaged file is moved aside, and its good lines stay.
- `moved-databases.json` notes each database whose copy `pg_upgrade` with `transfer` finished, so a copy that was cut off is never taken for a finished one.
- `notices/` keeps the problems of OwnPG itself, one file per server and database, a solved one for 7 days and an open one until it is solved, and `start.json` for a start whose settings could not be read. "Failures and interruptions" in [operations.md](operations.md#failures-and-interruptions) says what counts.
- `backup-policy.json` holds `schedule_hours`, `keep`, and `format`; `pg_backup_policy_set` writes it and `pg_backup_status` reads it. OwnPG takes no backup by itself, and it speaks about a missing or old backup only when this file exists.
- `output/HOST_PORT_IDENTIFIER/DATABASE/` holds the dumps and backups of one database, with owner-only access. The identifier is the `system_identifier` that PostgreSQL gave the server, so two servers that are reached through the same address have two folders. A server that does not tell it to the role gets `output/HOST_PORT/DATABASE/`, and the kept count deletes nothing there. Files of an earlier version move into the new folder by themselves. `--output-dir` (or `OWNPG_OUTPUT_DIR`) names one folder for all of them instead.
- `alerts.json` holds `{"rules":[{"name":"...","metric":"replication_lag_bytes","above":1048576.0,"severity":"warning"}]}`. The metrics are `replication_lag_bytes`, `active_connections`, `idle_in_transaction`, and `longest_transaction_seconds`.
- `masking.json` holds `{"columns":[{"column":"email","strategy":"email"}]}` with `redact`, `email`, or `last4`. `pg_masking_rules_set` writes it, or you do, with mode 0600. `column` is the name of the column; a table or schema before it changes nothing, and a rule without a column, such as `people.*`, makes the file count as damaged. The rules mask results in the read and write tools, in every database. A field with another name, such as a typing mistake, makes the whole file count as damaged, and no value is shown until it is correct. A dump holds the real values, and its answer says so. They are a help for an honest client, not a security boundary: see "What masking does" in `docs/tools.md`.
- `OWNPG_PATRONI_URL` and `OWNPG_PATRONI_TOKEN` point `pg_cluster_action` at the Patroni REST API. They have no flag and no profile key, and `ownpg config show` prints them as `patroni.url` and `patroni.token`, the token only as `set`.

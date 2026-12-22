# Configuration

OwnPG resolves each setting from the first source that names it:

1. A command-line flag.
2. An `OWNPG_*` environment variable.
3. The profile file named by `--profile` or `OWNPG_PROFILE`.
4. The libpq environment variables and files: `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGAPPNAME`, `PGSERVICE`, `PGSERVICEFILE`, `PGPASSFILE`.
5. A built-in default.

`ownpg config show` prints every resolved value with the layer it came from, and a secret shows as `set`, never as its value. `ownpg man` lists every setting, its flag, and its environment variable.

## The profile file

`ownpg config path` prints the profile file path and the data and log directories. `ownpg config init` writes a starter file, and `ownpg config init --force` replaces one that exists. A profile is one `[profiles.<name>]` table.

Two switches belong to the operator, and both are off by default. A caller cannot change either.

- `allow_masking_changes` (or `OWNPG_ALLOW_MASKING_CHANGES`) loads `pg_masking_rules_set`, the tool that replaces the column masking rules. Without it a caller can only read the rules, and you edit `masking.json` yourself.
- `require_migration_approval` (or `OWNPG_REQUIRE_MIGRATION_APPROVAL`) makes `pg_migration_apply` refuse a file that comes without an approved `approval_id`.

A profile covers the mode, the database, the schema, the connection string, TLS, timeouts, row and byte caps, the strict-role check, the extra tool groups, the audit log, and SSH. `ownpg man` lists every key.

## Secrets

- A password comes from `OWNPG_PASSWORD`, a whole connection string in `OWNPG_DSN`, a profile stored in the OS keychain, or the libpq sources. Never pass a password as a flag.
- `ownpg config set-password <name>` reads a password without echo and stores it in the platform keychain. `ownpg config unset-password <name>` removes it. The SSH key passphrase has the matching `set-ssh-passphrase` and `unset-ssh-passphrase` commands.
- A keychain entry belongs to the profile file and to the user, host, and port it was saved for. `keychain_scope = "target"` shares one entry across profile files that point at the same server.
- A bearer token file must be readable by its owner only, or the server refuses to start.

## The connection

- `--database` is required. `--schema` defaults to `public`. `--mode` defaults to `read-only`.
- `--host`, `--port`, and `--user` set the server and the role. A whole libpq connection string in `OWNPG_DSN` overrides them.
- `--sslmode` takes the libpq meaning of each value and defaults to `prefer`. `--sslrootcert` takes a file or `system` for the platform trust store. A connection to a loopback address or a Unix socket logs no TLS warning; a remote host with an unverified or unencrypted connection logs one.
- `--ssh [USER@]HOST[:PORT]` reaches PostgreSQL through a bastion, with the built-in client or the system `ssh` command. `--ssh-trust-new-host` records an unknown host key on first use.
- `--strict-role` refuses to start as a superuser, an `rds_superuser` member, or a role with `BYPASSRLS`. It is on by default with `--http`.

## Tool groups

The read tools load by default. The write and transaction tools load on their own in a write-only or read-write mode. `--tools` (or `OWNPG_TOOLS`) adds the DDL, role, maintenance, monitoring, and host groups. A group the access mode does not allow is refused at startup. In write-only mode, the host tools that read rows or roles out (`pg_dump`, `pg_dumpall_globals`, `pg_basebackup`, and `pg_backup_run`) are not loaded, and `pg_copy` with direction out is refused.

## Limits

Each limit is an environment variable in seconds or a count.

- `OWNPG_STATEMENT_TIMEOUT` (30), `OWNPG_LOCK_TIMEOUT` (5), `OWNPG_TRANSACTION_TIMEOUT` (300), and `OWNPG_CONNECT_TIMEOUT` (10).
- `OWNPG_HANDLE_EXPIRY` (60) for an idle transaction handle, and `OWNPG_CURSOR_EXPIRY` (30) for an idle cursor.
- `OWNPG_ROW_CAP` (100) and `OWNPG_BYTE_CAP` (262,144 bytes) per result.

## HTTP settings

- `--http` turns on the listener. `--bind` sets the address and defaults to `127.0.0.1:8765`. `--auth` is `none`, `bearer`, or `oauth`.
- `OWNPG_PUBLIC_URL`, `OWNPG_ALLOWED_HOSTS`, `OWNPG_ALLOWED_ORIGINS`, and `OWNPG_TRUSTED_PROXIES` control the public address and the requests that are admitted.
- `OWNPG_RATE_LIMIT_PER_MINUTE` (300, `0` turns it off), `OWNPG_BODY_CAP_BYTES` (1 MiB), `OWNPG_MAX_CONNECTIONS`, `OWNPG_POOL_SIZE` (4), and `OWNPG_SHUTDOWN_SECONDS` (10).
- `OWNPG_OLDER_CLIENT_SESSIONS=true` keeps an `Mcp-Session-Id` session for clients on protocol revisions before 2026-07-28.
- `OWNPG_BEARER_TOKENS_FILE` or `OWNPG_BEARER_TOKENS` holds one token per line: the token, the grant, and an optional name. The grant is `read-only`, `write-only`, `read-write`, or a comma list of `ownpg:read`, `ownpg:write`, `ownpg:ddl`, `ownpg:roles`, `ownpg:maintenance`, and `ownpg:host`.
- `OWNPG_OAUTH_ISSUER`, `OWNPG_OAUTH_JWKS_URL`, and `OWNPG_OAUTH_AUDIENCE` configure OAuth.

## Caller policy

A file named `callers.json` in the data directory limits what a named caller may do. `ownpg config path` prints the data directory.

```json
{
  "callers": {
    "reader": { "tools": ["pg_health", "pg_run_query"], "callsPerMinute": 60, "callsPerDay": 1000 }
  }
}
```

The caller name is the bearer token name. `tools` restricts the tool list the caller sees and every call it makes; `callsPerMinute` and `callsPerDay` bound its calls. A call past the limit, or to a tool the rule does not allow, is refused with `policy.refused` and, over REST, a 403 problem body.

The rule also holds for the MCP resources and prompts, because they give out the same data. The schema resource and the resource list need `pg_list_objects`, and a table resource needs `pg_describe`. The prompts need the tools they work with: `diagnose_slow_query` needs `pg_explain` and `pg_describe`, `review_indexes` needs `pg_describe`, and `plan_column_change` needs `pg_describe` and `pg_doctor`. A caller sees only what its rule allows, and each request counts against the same budget as a tool call. The agent skill stays readable for every caller.

A caller with no rule is unrestricted. A rule that names an unknown tool, or a budget of zero, stops the server at startup.

## Logging

`-v` adds detail and repeats for trace, `-q` quiets it, `--log-format` takes `text` or `json`, and `--log-file` writes a rotated file. `RUST_LOG` composes with the flags.

## Text output

- `--color` takes `auto`, `always`, or `never`, and also rules the help and the usage errors. With `auto`, a `NO_COLOR` that is not empty turns color off, then a `CLICOLOR_FORCE` that is neither empty nor `0` turns it on, then a terminal gets color unless `TERM` is `dumb`.
- Text wraps to the terminal. `COLUMNS` gives the width only on a terminal that reports no size. Without a terminal nothing is wrapped, and only `--color always` or `CLICOLOR_FORCE` colors the text.
- JSON, the completion script, the manual page, the bill of materials, the agent skill, the starter profile, exported audit records, and `--version` never carry color.
- A path or a command is never broken over two lines. An error goes to stderr as `error:`, then `cause:`, `tried:`, `fix:`, and `code:`, and a part with nothing to say is left out.
- The text can change between releases. A script reads `--format json`, which `doctor`, `config show`, `config path`, `skill auto-install status`, `update`, and `version` take, and the exit code.

## Agent skill

- `ownpg skill install --to TARGET` writes the built skill. `TARGET` is `claude` (`~/.claude/skills`), `agents` (`~/.agents/skills`), `commandcode` (`~/.commandcode/skills`), `auto`, or an absolute skills folder. `--dry-run` reports the change and writes nothing.
- `auto` writes only for a tool whose own folder exists: `~/.claude`, `~/.agents` or `~/.codex`, and `~/.commandcode`. With none of them it writes nothing and says so. A named target creates its folder.
- A named target that holds different content is refused, and the message says whether a newer build wrote it. `--force` replaces it. `--force` needs one named target, so `auto` refuses it.
- `serve` and `ownpg` with no command run the `auto` install at startup. A replaced copy is logged with the file, the reason, and the way to stop it. An unchanged copy, or a machine with none of those folders, logs nothing.
- `ownpg skill auto-install off` stops the startup install, `on` starts it again, and `status` says whether it is on and what decides it. `status --format json` prints the same facts as JSON.
- The switch is the `skill-auto-install` file in the data directory, holding `on` or `off`. `OWNPG_SKILL_AUTO_INSTALL` set to `on` or `off` wins over the file. With neither set, the install is on. A value that is neither is reported and ignored.
- `.ownpg-skill-build` in each tool's skills folder holds the version that wrote the skill and the SHA-256 of its text. An older build that finds a newer version there keeps the copy.
- Each folder is handled on its own, so a link, an unreadable file, or a read-only folder is reported and the others still get their copy. OwnPG never writes through a symbolic link, also when the tool folder or its `skills` folder is the link.
- `ownpg doctor` reports the switch and each copy, and names the tools without a folder here in one sentence, because nothing is checked for them. In its JSON the detail of a copy starts with current, missing, differs, newer, or link.

## Automation files

- `backup-policy.json` holds `schedule_hours`, `keep`, and `format`; `pg_backup_policy_set` writes it and `pg_backup_status` reads it.
- `alerts.json` holds `{"rules":[{"name":"...","metric":"replication_lag_bytes","above":1048576.0,"severity":"warning"}]}`. The metrics are `replication_lag_bytes`, `active_connections`, `idle_in_transaction`, and `longest_transaction_seconds`.
- `masking.json` holds `{"columns":[{"column":"email","strategy":"email"}]}` with `redact`, `email`, or `last4`; you write it with mode 0600, or allow `pg_masking_rules_set` with `allow_masking_changes`. The rules mask results across the read and write tools, refuse a statement that uses a masked column anywhere but as a plain output column, and make the dump tools refuse until the rules are cleared. They are a help for an honest client, not a security boundary: see "What masking does" in `docs/tools.md`.
- `OWNPG_PATRONI_URL` and `OWNPG_PATRONI_TOKEN` point `pg_cluster_action` at the Patroni REST API.

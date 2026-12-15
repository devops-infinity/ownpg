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

The caller name is the bearer token name. `tools` restricts the tool list the caller sees and every call it makes; `callsPerMinute` and `callsPerDay` bound its calls. A call past the limit, or to a tool the rule does not allow, is refused with `policy.refused` and, over REST, a 403 problem body. A caller with no rule is unrestricted. A rule that names an unknown tool, or a budget of zero, stops the server at startup.

## Logging

`-v` adds detail and repeats for trace, `-q` quiets it, `--log-format` takes `text` or `json`, and `--log-file` writes a rotated file. `RUST_LOG` composes with the flags.

## Agent skill

- `ownpg skill install --to TARGET` writes the built skill. `TARGET` is `claude` (`~/.claude/skills`), `agents` (`~/.agents/skills`), `auto` (every tool folder that exists), or an absolute skills folder. `--dry-run` reports the path and writes nothing.
- `serve` and `ownpg` with no command write it at startup. `OWNPG_SKILL_AUTO_INSTALL=off`, or a `skill-auto-install` file in the data directory containing `off`, stops that. `ownpg serve --help` and `ownpg man` list the variable.
- An identical copy is left alone; a changed skill replaces it, and a symbolic link in the way is refused.

## Automation files

- `backup-policy.json` holds `schedule_hours`, `keep`, and `format`; `pg_backup_policy_set` writes it and `pg_backup_status` reads it.
- `alerts.json` holds `{"rules":[{"name":"...","metric":"replication_lag_bytes","above":1048576.0,"severity":"warning"}]}`. The metrics are `replication_lag_bytes`, `active_connections`, `idle_in_transaction`, and `longest_transaction_seconds`.
- `masking.json` holds `{"columns":[{"column":"email","strategy":"email"}]}` with `redact`, `email`, or `last4`; `pg_masking_rules` writes it after a dry run and a confirmation. The rules mask results across the read and write tools, refuse a masked `pg_copy` out or `RETURNING` expression, and make the dump tools refuse until the rules are cleared.
- `OWNPG_PATRONI_URL` and `OWNPG_PATRONI_TOKEN` point `pg_cluster_action` at the Patroni REST API.

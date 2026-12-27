# Upgrading OwnPG

OwnPG 2.0.0 is the supported baseline. Releases before 2.0.0 are retired: they receive no security fixes and have no supported upgrade path.

## Going back to an earlier version

An earlier version starts with the files of a later one, with these limits:

- Settings files: the first start of a new version edits `profiles.toml`, `callers.json`, and `backup-policy.json` where a key changed, and keeps the old file beside each one for 30 days. When the earlier version refuses a key, put that old file back.
- Backups: an earlier version looks in the folder it knows, so it does not list backups that a later one moved or made.
- The tables `ownpg_migrations` and `ownpg_approvals` only gain columns, and an earlier version leaves columns alone that it does not know. Close an `unfinished` migration first, because an earlier version takes it for an applied one.

Install a named version from the same place as before:

- cargo: `cargo install ownpg --locked --version X.Y.Z`
- npm: `npm install -g @devops-infinity/ownpg@X.Y.Z`
- The installers: use `https://github.com/devops-infinity/ownpg-releases/releases/download/vX.Y.Z/` in place of `releases/latest/download/`.
- Container: name the image `ghcr.io/devops-infinity/ownpg:X.Y.Z`.
- Homebrew: the tap holds the newest version only, so use one of the others.

Then reconnect each client, or restart `ownpg serve --http`.

## From 7.0.1 to 8.0.0

Look at these first:

- Did you move a server with `pg_upgrade` and `transfer`, and was a run cut off? A copy that was cut off could count as finished. Compare the tables and indexes of each database before you delete the old server.
- Restart every OwnPG server that shares a data directory. An earlier version that still runs drops the `run_once_key` lines of the new one.

What can need a change:

- `ownpg serve --http` with `--auth none` behind a public name answers 403 on `/v1` and `/metrics` now. Turn on `--auth bearer` or `--auth oauth`.
- A remote PostgreSQL server that offers no TLS and asks for the password in clear text (`password`, `ldap`, `pam`, or `radius` in `pg_hba.conf`) no longer gets it by default. Turn TLS on there and set `sslmode=require` or `verify-full`, or use `scram-sha-256`. `sslmode=disable` keeps the old way, without protection.
- Send `replaces` with `pg_masking_rules_set` when a list leaves out a stored rule or gives its column a weaker mask. The dry run gives you the whole call.
- Read `is_update_available` in place of `updateAvailable` in the JSON of `ownpg update`.
- Read the new codes in a client of your own: `policy.budget_spent`, `approval.required`, `confirmation.declined`, `tool.not_loaded`, and `prompt.not_loaded`. A spent budget answers 429 over REST.
- A remote server without TLS needs `pg_dump` and the other programs of PostgreSQL 16 or newer, because older ones cannot refuse to send the password in clear text.
- A migration that stopped halfway outside a transaction is `unfinished`. Send `pg_migration_apply` with `unfinished` set to `run_again` or `mark_applied`.
- A service name in `service` or `PGSERVICE` needs its section in the service file. It was ignored before when it was missing.
- When a profile sets both `host` and `hostaddr`, and you name another host with `--host` or `OWNPG_HOST`, OwnPG goes to that host now. Before, it still went to the `hostaddr`.
- A relative path in a profile counts from the folder of the profile file, not from the folder where the client started OwnPG.
- Send `pg_dump` with `format: custom` in place of plain SQL with `compress`.
- Store a backup policy again when it had `schedule_hours: 0`: it counts as damaged now.
- Correct `alerts.json` when it has a key that OwnPG does not know, because the file counts as damaged now.
- Grant `pg_read_all_stats` to the role of OwnPG when `pg_health` or `pg_triage` answers `unknown`.
- Keep other log rotation, such as `logrotate`, away from the audit log. OwnPG closes and removes its files by itself.

## From 7.0.0 to 7.0.1

Nothing has to be set, and no file has to be moved.

- Call `pg_masking_rules` when you use masking. A rule with a table before the column, or in quotes, masked nothing until now and masks from this version on. The answer names each rule that fits no column. Rewrite a rule such as `people.*` as one rule for each column: it is refused now, and no value is shown while `masking.json` holds it.
- Expect one new backup when a policy is stored, and delete the older ones yourself once nobody needs them: nobody can tell which server they are of, so the kept count leaves them.
- Point a script of your own that copies backups at `output/HOST_PORT_IDENTIFIER/DATABASE/`, or at the whole `output` folder. The files move there with the first call that uses them. An OwnPG of 7.0.0 that still runs goes on in the old folder, and the new one takes those files over too.
- Give a variable about access a value or remove it. An empty one, such as `OWNPG_MODE=`, does nothing, as before, and is told now.

## From 6.0.0 to 7.0.0

Look at your backups first when you used `pg_backup_run`. From 2.0.0 to 6.0.0 it saved only one schema, `public` unless the call or the settings named another, and the kept count could delete an older backup that held more. Take a new backup with `pg_backup_run`, which saves the whole database now, before you delete any old one.

Nothing has to be set, and no file has to be edited by hand. The first start brings the profile file, `callers.json`, and `backup-policy.json` up to date by itself, keeps the old file beside each new one for 30 days, and says what changed. That covers `rate_limit_per_minute`, which 6.0.0 asked you to remove, and the names that changed in 1.0.0. Remove `OWNPG_RATE_LIMIT_PER_MINUTE` from a client entry or a service file yourself, because OwnPG does not edit the files of other programs.

- `pg_backup_run` and `pg_dump` save the whole database. Name `schema` for one schema, as every call did before. A stored backup policy covers the whole database too; store it again with `schema` to keep it to one. The database role has to be allowed to read every table.
- Leave `whole_database` out of a call of `pg_dump`. The argument is gone, because a dump holds everything unless `schema` or `tables` is named. Without `format`, a dump is a custom archive, and plain SQL only when the file name ends in `.sql`.
- Expect more backups in the folder than the kept count while old ones hold more tables than new ones. The answer names them, and you delete them.
- Send `checkpoint: spread` to `pg_basebackup` on a busy server. The default is the fast checkpoint now.
- Send `pattern: "%"` to `pg_settings` for every setting. Without a pattern it lists those that differ from their default.
- Read `settings` of `pg_doctor` as the settings that are not on their default. `ownpg config show --format json` lists every one.
- A client that shows the titles of the tools shows their names now, because the short tool list leaves the titles out. `GET /v1/tools/NAME` still has them.
- Use SCRAM on the new server of `pg_upgrade` with `transfer`, or a checked certificate, or its local socket. A server that asks for the password in clear text or as MD5 is refused.

## From 5.0.0 to 6.0.0

Nothing has to be set, and no file has to be moved. [CHANGELOG.md](CHANGELOG.md) lists every change.

- Look at the first answers after the upgrade, or run `ownpg doctor`: a fault that was only a log line before is now told under `problems`.
- A script that starts `ownpg serve` over stdio and waits for its exit code still gets it when it closes stdin before it sends a request. With a request, the server answers with the fault and keeps running.
- Correct a field name in `masking.json` that OwnPG does not know, such as `colums`. Such a file counted as no rules before; now it hides every value until it is correct.
- Read `wal_bytes` of `pg_capacity` as a number or null, and `problems` of `pg_doctor`.
- Set `audit_on_failure` to `refuse-writes` where a change must never run without its audit line. Calls go on by default now while the log cannot be written, and the answer says so.
- Set `audit_keep_days` to 366 to keep the audit logs for a year as before. By default a log is removed after 7 days, the logs that are there now included. Copy them first when you need them.
- Expect a closed audit file for each day and server. `audit_keep_file_count` still keeps 30 per profile.
- Remove `OWNPG_RATE_LIMIT_PER_MINUTE` and `rate_limit_per_minute`. They no longer do anything, and the log and `ownpg doctor` say so. Put a limit of requests into the reverse proxy of a public server.
- Give the database role no right on server files (`pg_read_server_files`) where SQL must not read them. OwnPG no longer refuses `pg_read_file` and its relatives.
- Write an empty list to clear `callers.json`, `masking.json`, or the token file. A file that is gone or cannot be read leaves its last good version in force.
- The tables `ownpg_migrations` and `ownpg_approvals` of a release before 5.0.0 get their new columns when the server starts in a mode that writes.
- Move the database before you take the new `docker-compose.yml`, as the next part says.

### The database of docker-compose.yml

The example runs PostgreSQL 19 now, on a volume of its own, `ownpg-postgres-19-data`. PostgreSQL 19 cannot open the files of 18, so the rows go over in a file. Do this in the folder of `docker-compose.yml`:

1. Stop OwnPG, and write everything into a file while PostgreSQL 18 still runs:

   ```bash
   docker compose stop ownpg
   (umask 077; docker compose exec -T postgres pg_dumpall -U app_admin > before-19.sql)
   tail -n 3 before-19.sql
   docker compose down
   ```

   The end of the file has to say `PostgreSQL database cluster dump complete`.
2. Take the new `docker-compose.yml`, make its volume, and start only PostgreSQL:

   ```bash
   docker volume create ownpg-postgres-19-data
   docker compose up -d --wait postgres
   ```

3. Load the file, and start the rest. Two errors, that the role `app_admin` and the database `app` exist already, are expected:

   ```bash
   docker compose exec -T postgres psql -U app_admin -d postgres < before-19.sql
   docker compose exec -T postgres vacuumdb -U app_admin --all --analyze-in-stages
   docker compose up -d --wait
   ```

4. Look at your rows. The old volume, `ownpg-postgres-data`, stays as it was, so the old `docker-compose.yml` brings the old server back. Remove that volume and `before-19.sql` when you no longer need them; the file holds every row and the password hashes.

## From 4.0.0 to 5.0.0

An entry without `--mode` can now change data, because a plain `ownpg serve --database NAME` runs read-write with every tool; add `--mode read-only` to each entry that must only read (or `OWNPG_MODE=read-only`, or `mode = "read-only"` in its profile).

The profile file, the data directory, `masking.json`, `callers.json`, and the audit logs stay in use, and nothing has to be set. [CHANGELOG.md](CHANGELOG.md) lists every change.

Access:

- Give a client entry `--mode read-only` where the assistant must not write. This holds for local entries, `ownpg` with no command, and a container without `OWNPG_MODE`. A database role that can only read keeps its limit in every mode.
- In the Claude Desktop extension, choose the mode `read-only` in its settings where it must not write. Its default is `read-write` now, and an empty schema field reaches every schema.
- Keep `--schema NAME` where the server must stay inside one schema. An entry that never set it now reaches every schema its role can reach.
- Check the lists in `callers.json`: a named caller sees new tools only when its `tools` list names them, and a caller without a rule sees all of them.
- A bearer token whose line names no grant still only reads. Add `read-write` or a list of scopes to a token that should do more. The scope for databases, schemas, and migrations is `ownpg:ddl`, and for settings `ownpg:maintenance`.
- Drop `--tools` from an entry that named every group. `--tools` now loads fewer groups than the mode allows.
- Leave `--output-dir` out if you like: each database has a folder of its own under `output` in the data directory. A directory you set stays in use for every database.

PostgreSQL itself:

- This release was tested on PostgreSQL 18 only. On 14 to 17 it follows the official documentation of each version, so try it on a test server first.

Databases and migrations:

- One entry can serve every database of a server: pass `database` on a call. Entries per project keep working.
- Rename a migration file that ends in `.down.sql` and is no way back, because that name now belongs to `pg_migration_undo`.
- `pg_migration_drift` cannot compare the fingerprint that 4.0.0 recorded, and its `note` says so. The next migration records one it can compare.
- Over stdio, OwnPG opens more than one connection when calls run at the same time, up to eight per database, and closes the idle ones within seconds. When the role has a `CONNECTION LIMIT`, calls wait for a free connection as before.
- Read `notes` in the answer of a dump while masking rules exist: the dump runs now, and the file holds the real values.

Masking rules:

- Undo the rewrites that 4.0.0 asked for, if you like: filters, joins, sorts, aliases, and expressions on a masked column run again, and the answer is masked.
- Read `notes` in an answer. It says why a column is masked, and names a column that took a copy of a masked value.
- Set `allow_masking_changes` to off when only the operator may change the rules. It is on by default now, and a caller needs the write scope.

Clients that read the tool list:

- Read the output schema of a tool from `GET /v1/tools/{name}`, `/v1/openapi.json`, or the resource `ownpg://tools/{name}`. The list no longer carries it.
- Read `nextCalls` in the answer of `pg_triage` where a script read `next_calls`.

Confirmations:

- Leave `confirm: true` in your calls or drop it: a tool that no longer asks ignores it.
- Put a check of your own in front of a step that relied on the question, such as detaching a partition or a migration that only adds. What still asks stands in [docs/tools.md](docs/tools.md#what-asks-for-a-confirmation).

Statements:

- Call `pg_explain` with `analyze: true` in place of `pg_explain_write`, and drop its `confirm`. Take `pg_explain_write` out of the `tools` lists in `callers.json`; the name grants nothing any more, and the log names it.
- `pg_explain` takes a statement with the options of EXPLAIN in front again.
- `crosstab`, `query_to_xml`, `ts_stat`, `dblink`, and the related functions run through OwnPG again. The `dblink` functions need a write mode and `pg_run_write`.
- A migration file may hold the `GRANT`, `COMMENT`, `CREATE TYPE`, `CREATE TRIGGER`, or `CREATE EXTENSION` for another schema.

HTTP:

- Remove host names from `OWNPG_ALLOWED_HOSTS` that stood there only for a scraper, a REST client, or a client on the local network. With no list, these requests are accepted.
- Keep the list when it should limit every route. A list that is set still counts for `/mcp`, `/v1`, and `/metrics`.
- Read the REST refusals as RFC 9457 problem bodies with `code` and `remedy`. A script that read `error` or `error_description` under `/v1` or `/metrics` reads `code` or `detail` now, and a body that is too large or no JSON answers 413 or 415 instead of 400. `/mcp` answers as before.
- Generate a REST client from `/v1/openapi.json` again: a tool answers with `content`, `structuredContent`, and `isError`, the document lists only the tools the token may call, and every reference resolves.

Container:

- Keep your own copy of `docker-compose.yml`, or make the role `app_owner` as [README.md](README.md#run-it-with-docker-compose) says before you take the new one. It connected as `app_reader` before, and read only.
- Set `OWNPG_PUBLIC_URL` when clients reach the container under a public name. The file no longer carries `db.example.com` as a stand-in.

Run-once keys:

- A key counts for 24 hours also after a restart. A script that reuses one key for new work after a restart now gets `run_once.answered` or `argument.invalid`; send a new key for each new change.
- Send the key as text. A number or null is refused now, because it was ignored before.

Agent skill:

- Drop `--force` from scripts that call `ownpg skill install`. An edited copy is replaced, so keep your own text under another skill name.
- Match on another code where a script matched `skill.refused`.

## From 3.0.0 to 4.0.0

Install 4.0.0 with one of the methods in [README.md](README.md#install). The profile file, the data directory, `masking.json`, `callers.json`, and the audit logs stay in use. `ownpg config path` prints where they are.

These points hold for 4.0.0 itself; the part above lists what 5.0.0 takes back. Go through them before you switch a shared server. [CHANGELOG.md](CHANGELOG.md) lists every change.

Scripts:

- Read `--format json` or the exit code instead of the text output. The text of every command and the labels of an error have a new shape.
- `ownpg audit verify` exits 2 with the code `config.unreadable` when it cannot open the file. Exit code 1 with `audit.tampered` now means a broken chain only.

Masking rules:

- Set `allow_masking_changes`, or edit `masking.json` yourself, where a caller used `pg_masking_rules` with `operation: set`. The tool for a change is now `pg_masking_rules_set`.
- Rewrite SQL that uses a masked column in an expression, an alias, a condition, a join, or a sort. The column may only be a plain output column under its own name. [docs/tools.md](docs/tools.md#what-masking-does) holds the rules.
- Match on `statement.refused` where a client matched on `argument.invalid` for a refused read.

Migrations and approvals:

- Request each pending approval again, with the `checksum` that `pg_migration_plan` returns. An approval without one no longer applies a file.
- Move a `GRANT`, `COMMENT`, `CREATE TYPE`, `CREATE TRIGGER`, or `CREATE EXTENSION` for another schema out of the migration files.

Tokens and callers over HTTP:

- Add the scopes that a token now needs: `ownpg:read` for `pg_copy` direction out and for a write statement that ends in a SELECT, and the scope of every statement in a migration file.
- Add the tools behind the resources and prompts to a caller in `callers.json` that has a `tools` list.
- Add the host name that a scraper or a REST client uses to `OWNPG_ALLOWED_HOSTS`, and a browser origin to `OWNPG_ALLOWED_ORIGINS`.

Statements:

- Use `pg_explain_write` to measure a statement that writes, and pass the options of EXPLAIN as arguments.
- Run `query_to_xml`, `ts_stat`, `ts_rewrite`, `crosstab`, `connectby`, `xpath_table`, and `dblink` calls with another client. `nextval` and `setval` need a write mode.
- After `commit.outcome_unknown`, also from `pg_restore`, check the database and retry with a new `run_once_key`.

Agent skill:

- Run `ownpg skill install --to claude` when `~/.claude` does not exist yet. The startup install no longer creates it.
- Pass `--force` to a named target that holds other content.

Code that uses the `ownpg-core` crate changes with the two library entries in the changelog.

From a 2.x release, also read the breaking changes of 3.0.0 in the changelog.

## Check the result

```bash
ownpg --version
ownpg doctor --database <database> --user <role>
```

`ownpg --version` prints the version, the commit, and the build date. `ownpg doctor` reports whether the connection, the resolved settings, and the agent skill are in order.

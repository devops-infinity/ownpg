# Upgrading OwnPG

OwnPG 2.0.0 is the supported baseline. Releases before 2.0.0 are retired: they receive no security fixes and have no supported upgrade path.

## From 4.0.0 to the next release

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
- OwnPG adds the column `in_transaction` to `ownpg_migrations` on the next apply or undo.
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

Install 4.0.0 with one of the methods in [README.md](README.md#install). The profile file, the data directory, `masking.json`, `callers.json`, and the audit logs stay in use. `ownpg config path` prints where they are. OwnPG adds the new `checksum` column to the `ownpg_approvals` table on its next use.

These points hold for 4.0.0 itself; the part above lists what the next release takes back. Go through them before you switch a shared server. [CHANGELOG.md](CHANGELOG.md) lists every change.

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

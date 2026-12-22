# Upgrading OwnPG

OwnPG 2.0.0 is the supported baseline. Releases before 2.0.0 are retired: they receive no security fixes and have no supported upgrade path.

## From 3.0.0 to 4.0.0

Install 4.0.0 with one of the methods in [README.md](README.md#install). The profile file, the data directory, `masking.json`, `callers.json`, and the audit logs stay in use. `ownpg config path` prints where they are. OwnPG adds the new `checksum` column to the `ownpg_approvals` table on its next use.

Go through these points before you switch a shared server. [CHANGELOG.md](CHANGELOG.md) lists every change.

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

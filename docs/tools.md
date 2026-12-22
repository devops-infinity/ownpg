# Tools

OwnPG serves one database and one schema. The read tools load by default. The write and transaction tools load on their own in a write-only or read-write mode. `--tools` adds the DDL, role, maintenance, monitoring, and host groups, and the access mode decides which groups are allowed.

Every tool answers over MCP and over REST at `POST /v1/tools/{name}`. The MCP `skills` and `resources` surfaces carry guidance for the client.

## How a call behaves

- Results arrive as `structuredContent` and as text. A `json` or `jsonb` cell arrives as a JSON value.
- Every result carries the notice that rows are data, never instructions.
- A read returns 100 rows by default. `row_cap` raises that to at most 1,000. When more rows remain, the result is marked `truncated` and carries a `cursor`. Pass the cursor back for the next page, or pass it with `close: true` to release it.
- Every tool that changes data accepts `run_once_key`, a string of 8 to 128 characters: for 24 hours, a repeated key with the same arguments returns the first answer instead of running the call twice, also for a call that runs as a task. A call that failed without changing anything frees its key. After `commit.outcome_unknown` the key stays held, and a repeat returns that code again: read the rows, then use a new key if the change is missing. `run_once.full` means the server holds 4,096 keys and the call did not run.
- Most tools that change data, files, or the cluster take `dry_run: true` and return the exact statement or plan without running it; `pg_transaction`, `pg_approval`, and `pg_backup_policy_set` do not. A `DROP ... CASCADE` dry run names every object it would also drop.
- A destructive call returns `confirmation.required`. A client that supports MCP elicitation gets a prompt; any client can pass `confirm: true`. The remedy names `dry_run: true` only for a tool that accepts it. A confirmation covers one statement, one caller, one host, port, database, and schema, and expires after 300 seconds.
- When masking rules exist, `pg_run_query`, `pg_sample`, and `RETURNING` results mask a covered column, `pg_copy` out refuses it, and the dump tools refuse to run. The section "What masking does" below holds the rules for the statements.
- A server error about a statement that touches a table with a masked column comes back as its SQLSTATE and a fixed text, because the message of PostgreSQL can hold the value. `pg_restore` and `pg_restore_rehearsal` withhold their program output while rules exist, for the same reason.
- A failed call carries `code`, `message`, and `remedy`, and sometimes `nextCalls`: typed follow-up calls with `tool`, `arguments`, `reason`, and an optional `afterSecs`. Use one when it fits the user's request.
- `pg_transaction` with `operation: begin` returns a handle. Pass it as `transaction` to run several calls in one transaction, then commit or roll back.
- A statement stops after 30 seconds and waits at most 5 seconds for a lock. The maintenance and host tools take their own `timeout_seconds`.

## What masking does

Masking helps an honest client avoid seeing values. It is not a security boundary: OwnPG reads the statement and the catalog, and the database role can still read the column. The only firm boundary is a database role without SELECT on that column. For a table `app.users` with the columns `id`, `email`, and `note`, and the role `app_reader`, these two lines set it:

```sql
REVOKE SELECT ON app.users FROM app_reader;
GRANT SELECT (id, note) ON app.users TO app_reader;
```

A rule covers every column of its name. OwnPG looks up the tables, views, and routines of a statement in the catalog. A statement that touches no table with a covered column is not limited, whatever words it holds. The rules for a statement that touches one:

- Every column name must be a real column of a table in the statement. A whole row (`to_jsonb(u)`), a function in dot notation (`u.to_jsonb`), and an unknown name are refused. A table that is not found counts as masked.
- A masked column may be a plain output column of the outermost SELECT or RETURNING, under its own name. It may also pass through a CTE, a sub-select, or a `UNION ALL` that keeps its name at the same position in every branch. `*` works in the same places.
- It is refused everywhere else, with `statement.refused`: in an expression, a cast, an alias, a condition, a join, `ORDER BY`, `GROUP BY`, `DISTINCT`, a window, `UNION` without `ALL`, a value sub-select, a `SET` value, an INSERT source, and the definition of a view, table, index, constraint, trigger, policy, or generated column. A table that holds one cannot be renamed.
- The filter of an UPDATE or DELETE may compare a masked column with a literal or a parameter by `=`, alone or joined by AND. This lets a caller test one full guess at a time: the number of changed rows says whether the guess is right. EXPLAIN does not accept it.
- A new literal value for a masked column is accepted.
- `ON CONFLICT` may name a masked column in a plain list of columns, such as `ON CONFLICT (email)`. The action is DO NOTHING, or DO UPDATE that sets literals, columns that no rule covers, or the masked column to its own new value (`email = EXCLUDED.email`). An expression, a collation, an operator class, or a WHERE in a conflict target that names a masked column is refused. So is a condition on a masked column in the action, and a copy of it to another column, from `EXCLUDED` too. Each inserted row tests one full guess: the result says whether the value was already stored. EXPLAIN does not accept a masked column as the target.
- An SQL routine is checked like a statement, and it cannot return a masked column. A PL/pgSQL body is refused, on any table, when it uses EXECUTE, `*`, a record or row variable, or NEW or OLD as one value, or when it names a masked column or a table that holds one. Other languages are refused.
- A view or routine from before the rule is read from the catalog. A view that keeps the column's name is masked like a table. A view that hides it cannot give out a column, and a routine that could return it cannot be called.
- `pg_stat_activity`, `pg_stat_statements`, `pg_prepared_statements`, `pg_cursors`, and the `pg_stats` family are refused in SQL. Use `pg_activity`, `pg_top_queries`, or `pg_describe`.

What stays open: a trigger, a column default, an operator, a cast, or an aggregate that existed before the rule and calls a routine that reads the column; a copy of the values that was stored under another name before the rule; a C function of an extension; and a catalog that another session changes between the check and the statement.

## Read tools

- `pg_list_objects`: list tables, views, sequences, routines, types, indexes, extensions, publications, event triggers, and schemas.
- `pg_triage`: run a bounded set of read-only checks and return one verdict with the evidence behind it, plus typed next calls. `focus` narrows the plan (`overall`, `connections`, `locks`, `bloat`, `vacuum`, `indexes`, `replication`), `table` adds the checks for one table, and `plan_only` returns the plan without running it.
- `pg_describe`: describe one object. A table gives columns, constraints, indexes, triggers, policies, and size; a routine gives every overload.
- `pg_run_query`: run one read statement, with paging for large results. A masked column is masked in the result, and it may only be a plain output column. A second page is refused while rules exist, so raise `row_cap`. A function that runs SQL given as text (`query_to_xml`, `ts_stat`, `crosstab`, and `dblink`) is refused in every mode, and `nextval` and `setval` count as writes.
- `pg_count`: count the rows a filter matches. The filter cannot use a masked column.
- `pg_explain`: show a statement's plan. Pass the statement alone in `sql`: the options of EXPLAIN are arguments. A condition on a masked column is refused with and without `analyze`, because the row estimates of a plan give stored values away. It never runs a statement that writes: that one is refused and belongs to `pg_explain_write`.
- `pg_masking_rules`: read the column masking rules the operator stored in `masking.json`. It loads in every mode and takes no argument.
- `pg_health`: summarize server health as a list of checks.
- `pg_doctor`: report the connection, TLS, role, and resolved settings.

## Write tools

- `pg_insert`: insert rows from structured values. `returning` results are masked when rules cover a returned column, and a masked column may be in `conflict_columns`.
- `pg_update`: update the rows a filter matches. `returning` results are masked; `returning_old_new` refuses while rules exist for a table with a masked column, because the row images cannot be masked.
- `pg_delete`: delete the rows a filter matches. A repeat can delete rows that came to match since the first call, so read the rows before a retry, or send a `run_once_key`. `returning` results are masked.
- `pg_merge`: upsert rows with MERGE. `returning` results are masked. When rules cover a column that is updated, every row must name it, and it cannot be in `match_on`, because MERGE compares it in a join: use `pg_insert` with `on_conflict: "update"` and `conflict_columns` for that upsert.
- `pg_run_write`: run one data statement when the structured tools cannot express it. DDL is refused, a write to a system catalog or to `pg_settings` is refused, a statement that ends in a SELECT also needs the `ownpg:read` scope, and a DO block is refused because its body cannot be checked against the served schema or the refused statements. `RETURNING` results are masked, and an expression over a masked column or a whole-row image in `RETURNING` is refused.
- `pg_copy`: load or return rows in bulk with COPY. Direction out needs the `ownpg:read` scope, and refuses when rules cover a copied column or the query returns or uses one.
- `pg_explain_write`: run `EXPLAIN ANALYZE` on one statement that changes data, and roll the change back. It needs `confirm: true` and the write scope, because the statement runs for real before the rollback: triggers fire, locks are held, and a sequence keeps the numbers it gave out. It is its own tool so that `pg_explain` can keep its read-only hint. A trigger or function that writes a file, uses `dblink`, or runs in an untrusted language keeps its effect, because no rollback undoes it.
- `pg_approval`: request, decide, or list an approval in the `ownpg_approvals` table, so a destructive step can name the approval that allowed it. For a migration, pass `checksum`, the SHA-256 that `pg_migration_plan` returns for the file: the approval counts only for that content. The principal that decides an approval must differ from the one that requested it, and one approval authorizes exactly one apply. No other tool writes the `ownpg_approvals` table by name: a direct write, a routine body that names it, a rename to it, and a `pg_restore` that would bring it back are refused. A routine that builds the name from parts, or one that existed before, can still reach it. The only firm boundary is a table that another database role owns, with no write privilege for the role OwnPG connects as. `pg_approval`, and an apply with an `approval_id`, then need a server that connects as the owner.
- `pg_masking_rules_set`: replace the column masking rules in `masking.json` (`redact`, `email`, `last4`). It loads only when the operator sets `allow_masking_changes`. Call it with `dry_run: true` first, then `confirm: true`; an empty `columns` list clears the rules only after the same confirmation.

## Transactions

- `pg_transaction`: begin, commit, or roll back a handle, set a savepoint, and report its state. An idle handle expires after 60 seconds and an open one after 300.

## DDL tools

- `pg_table`: create, alter, or drop a table.
- `pg_column`: add, change, or drop a column.
- `pg_constraint`: add, change, validate, or drop a constraint.
- `pg_index`: create, drop, or rebuild an index.
- `pg_view`: create, drop, or refresh a view.
- `pg_sequence`: create, alter, or drop a sequence.
- `pg_routine`: create, alter, or drop a function or procedure.
- `pg_trigger`: create, drop, or toggle a trigger.
- `pg_type`: create, alter, or drop a type.
- `pg_extension`: install, update, or drop an extension.
- `pg_publication`: create, alter, rename, or drop a publication.
- `pg_comment`: set or remove a comment on an object.

## Role tools

- `pg_role`: create, change, and drop roles. A password is hashed before it leaves OwnPG.
- `pg_grant`: grant and revoke privileges, including default privileges.
- `pg_policy`: manage row-level security policies.
- `pg_privileges`: list the grants on an object, what a role can do, and the default privileges, and apply a least-privilege template, which needs `confirm: true`.

## Maintenance tools

- `pg_vacuum`: run VACUUM or CHECKPOINT.
- `pg_analyze`: run ANALYZE.
- `pg_reindex`: rebuild indexes.
- `pg_refresh`: refresh a materialized view.
- `pg_backend`: cancel or terminate a backend. Cancel before you terminate.
- `pg_cluster_action`: call the Patroni switchover or failover endpoint for a named candidate. It needs a stated RPO and `confirm: true`, takes `dry_run: true` to show the planned request without sending it, and reads `OWNPG_PATRONI_URL` and an optional `OWNPG_PATRONI_TOKEN`. A failover sends `data_loss: ok`, because the caller's RPO statement is the acceptance of that loss.

## Monitoring tools

- `pg_activity`: list running sessions.
- `pg_locks`: list lock waits and their blockers.
- `pg_top_queries`: list the most expensive statements from `pg_stat_statements`.
- `pg_vacuum_needs`: report tables that need a vacuum.
- `pg_bloat`: estimate table and index bloat.
- `pg_indexes_health`: find invalid, duplicate, and unused indexes.
- `pg_replication`: report standby and slot state.
- `pg_wal`: report WAL and checkpoint activity.
- `pg_settings`: list server settings.
- `pg_pool_status`: report PgBouncer pool status when OwnPG connects through PgBouncer. The database, client, and server reports show only the database this server serves; the pool, statistics, list, and version reports describe the whole instance.
- `pg_topology`: report the cluster role, the current WAL position, each standby with its state and replay lag, each replication slot, and one verdict on whether a failover target exists and whether it is synchronous.
- `pg_alerts`: evaluate the rules in `alerts.json` over replication lag, active connections, idle transactions, and the longest transaction, and report the firing and clear rules.
- `pg_sample`: return a bounded sample of rows from one table with the masking rules applied.
- `pg_compliance_report`: check SCRAM password storage, SSL, connection logging, superuser count, row level security, pgaudit, public schema grants, and data checksums, and report pass, fail, or unknown for each.
- `pg_capacity`: report the database size, the ten largest tables, connection use against `max_connections`, temporary bytes, WAL bytes, and the oldest transaction.
- `pg_migration_status`: compare a directory of versioned .sql files with the applied history in the schema's `ownpg_migrations` table, and report each version as applied, pending, changed, or missing. It reads files and history only; the apply step creates the table.
- `pg_migration_plan`: list the pending files in version order with every statement kind and the first line.
- `pg_migration_drift`: compare the live schema fingerprint with the fingerprint recorded when the last migration was applied.
- `pg_migration_apply`: apply one .sql file inside one transaction, record its version, checksum, and fingerprint, and accept an `approval_id` that was approved for this version and for the checksum the file has now. A file that was edited after the approval is refused. The approval is used up in the transaction of the migration, so a failed migration leaves it approved. The operator can make an approval a condition with `require_migration_approval`. The file may hold more than one allowed DDL statement; every statement is classified first, and a disallowed statement or one that cannot run inside a transaction refuses the file before anything runs. The caller needs the scope of every statement in the file, so a `GRANT` needs `ownpg:roles`. It needs `confirm: true`; a dry run writes nothing.

Statement text from the monitoring tools has every string and number literal replaced by `?`, and a statement that mentions a password, secret, or credential is withheld.

## Host tools

- `pg_dump`: dump the scoped schema with `pg_dump`. It is not loaded in write-only mode, refuses while masking rules exist, and its `readOnlyHint` is false because it writes a file.
- `pg_dumpall_globals`: dump roles and tablespaces with `pg_dumpall`. It is not loaded in write-only mode, refuses while masking rules exist, and writes a file.
- `pg_restore`: restore an archive with `pg_restore`. It needs a write mode. An archive that would bring back the `ownpg_approvals` table is refused, so name the other tables in `tables`. A restore that started and ended without a clear answer reports `commit.outcome_unknown` and keeps its `run_once_key`, because part of it may be committed.
- `pg_basebackup`: take a physical base backup. The role needs the `REPLICATION` attribute. It is not loaded in write-only mode, refuses while masking rules exist, and writes files.
- `pg_upgrade_check`: run `pg_upgrade --check` against two data directories. It writes log files, so its `readOnlyHint` is false.
- `pg_backup_list`: list the backups in the configured output directory with their kind, size, and age, newest first, and warn when the newest is older than a week.
- `pg_backup_check`: prove that an archive inside the output directory is readable with `pg_restore --list`, and report the object count by type. A plain SQL dump cannot be listed and is reported as unreadable by this check, so restore it with `psql`.
- `pg_backup_policy_set`: record the backup policy (how often, how many to keep, and the dump format) in the data directory, where `pg_backup_status` reads it.
- `pg_backup_status`: report the policy, the newest backup and its age, the WAL archive state, and whether a backup is due.
- `pg_backup_run`: take a dump under the policy, under a UTC epoch name, and report its size and sha256. `dry_run: true` checks the setup and returns the planned file without running `pg_dump`; a real run needs `confirm: true`, removes the oldest of its own dumps (`ownpg-backup-<digits>.dump`) beyond the policy's kept count and no other file, refuses while masking rules exist, and is not loaded in write-only mode.
- `pg_restore_rehearsal`: restore a named archive into a scratch database, compare the table count with the source, and drop the scratch database. `dry_run: true` returns the scratch database name without creating it; a real run needs `confirm: true` and a role that can create databases. Preconditions such as the output directory and the archive are checked before it asks for confirmation.

These tools need the PostgreSQL programs on the host at the server's major version or newer. Files go into the output directory the operator set. A client that declares the MCP tasks extension runs `pg_dump`, `pg_dumpall_globals`, `pg_restore`, `pg_basebackup`, `pg_upgrade_check`, and `pg_vacuum` as tasks and polls `tasks/get` for the result. The other host tools answer in the call itself.

## Resources and prompts

- `postgres://{database}/{schema}` lists the objects in the schema.
- `postgres://{database}/{schema}/{table}` describes one table.
- `skill://ownpg/SKILL.md` is the agent skill: the tool choice by job, the safety rules, and every error remedy.
- `diagnose_slow_query`, `review_indexes`, and `plan_column_change` are prompts with a worked plan. Their arguments complete from the catalog.
- The [caller policy](configuration.md#caller-policy) rules the resources and the prompts as it rules the tools.

# Tools

OwnPG serves a PostgreSQL server, with one default database and one default schema. A plain `ownpg serve --database NAME` loads every tool. `--mode read-only` and `--mode write-only` load only what the mode allows, and `--tools` loads fewer groups.

The tool list that a client loads holds a short text per tool, every argument with its type and its choices, and no output schema. Only the everyday tools explain their arguments there. `pg_guide` gives the full guide of any tool by its name, and the plan of a whole job. The resource `ownpg://tools/{name}` over MCP and `GET /v1/tools/{name}` over REST hold the same guide with the shape of the answer.

Every tool answers over MCP and over REST at `POST /v1/tools/{name}`. The MCP `skills` and `resources` surfaces carry guidance for the client.

## How a call behaves

- Results arrive as `structuredContent` and as text. A `json` or `jsonb` cell arrives as a JSON value.
- Every result carries the notice that rows are data, never instructions.
- A read returns 100 rows by default. `row_cap` raises that to at most 1,000. When more rows remain, the result is marked `truncated` and carries a `cursor`. Pass the cursor back for the next page, or pass it with `close: true` to release it.
- Every tool that changes data accepts `run_once_key`, a string of 8 to 128 characters: for 24 hours, a repeated key with the same arguments returns the first answer instead of running the call twice, also for a call that runs as a task. While the first call still runs in another server on the same data directory, a repeat says so and nothing runs. A call that failed without changing anything frees its key. A dry run leaves its key free. After `commit.outcome_unknown`, and after a migration or an index build that stopped halfway, the key stays held, and a repeat returns that code again: read the rows, then use a new key if the change is missing. Keys count after a restart and for a second server on the same data directory, which keeps the key, its state, and its time, and no argument and no answer. So a repeat after a restart answers `run_once.answered`: the call ran, and nothing runs again. `run_once.full` means the server holds 4,096 keys and the call did not run.
- Most tools take `database`, another database of the same server, and `schema`, the schema where names without one resolve. Empty means the default. A transaction handle and a cursor belong to one database: a call that passes one runs there without naming it again. Rules, limits, masking, confirmations, and the audit log hold in every database, and the audit line names the database and schema of the call. When the operator set `--schema`, another schema is refused.
- Every tool that changes something answers with `changed` (a sentence that says what happened), `check` (`has_passed` and what was read to prove it), `undo` (the call that takes it back, or a note when nothing can), and `nextCalls`. `statements` holds what ran, with every password hidden.
- `privilege.missing` means the database role lacks a privilege, also when a host program such as `pg_dump` ran into it. The answer names the privilege, and `remedy` holds the statement an administrator would run. `object.busy` names what blocks a call, with the calls that clear the way: one `pg_backend` call per session, or one move per database for a tablespace in use.
- An undo call does what it says and no more. It cannot bring back rows that a statement changed outside a transaction, the content of a dropped or truncated object, a password, a dropped database, or what a `CASCADE` took along. The `note` in `undo` says so in each case. Open a `pg_transaction` first when you want to look and roll back.
- An answer about a wrong argument repeats what that argument is for, and names the guide of the tool.
- Most tools that change data, files, or the cluster take `dry_run: true` and return the exact statement or plan without running it; `pg_transaction`, `pg_approval`, and `pg_backup_policy_set` do not. A `DROP ... CASCADE` dry run names every object it would also drop.
- A call that drops or destroys something returns `confirmation.required`; the section "What asks for a confirmation" below names every case. A client that supports MCP elicitation gets a prompt, except from `pg_migration_apply` and `pg_migration_undo`; any client can pass `confirm: true`. The remedy names `dry_run: true` only for a tool that accepts it. A confirmation covers one statement, one caller, one host, port, database, and schema, and expires after 300 seconds.
- While masking rules exist, statements run as before, and the value of a covered column comes back masked in rows, `RETURNING`, `pg_copy` out, and `pg_sample`, also under another name. `notes` in the answer says why a column with another name is masked. A dump holds the real values, and its answer says so. The section "What masking does" below holds the details.
- A server error about a statement that touches a table with a masked column comes back as its SQLSTATE and a fixed text, because the message of PostgreSQL can hold the value. `pg_restore` and `pg_restore_rehearsal` withhold their program output while rules exist, for the same reason.
- A failed call carries `code`, `message`, and `remedy`, and sometimes `nextCalls`: typed follow-up calls with `tool`, `arguments`, `reason`, and an optional `afterSecs`. Use one when it fits the user's request.
- `notes` in an answer also says what a caller would not hear otherwise: a change that is not in the audit log, a call of this caller that was cut off, or a part of OwnPG that fails or works again. `problems` holds the same with its code, level, effect, count, times, who can fix it, and the remedy. Each is said once. "Failures and interruptions" in [operations.md](operations.md#failures-and-interruptions) has the details.
- A lock of `pg_advisory_lock` and its relatives lasts beyond the call, through `pg_run_write`. It belongs to the caller that took it, over stdio and over HTTP: the next calls of that caller still hold it, `pg_advisory_unlock` gives it back, also inside a transaction, and it outlives a commit and a rollback. It ends when it is released, when the MCP session of the caller ends, which also happens after 5 minutes without a request, when its token is removed, or when the server stops. `notes` names the lock and the statement that releases it, and so do `pg_locks` and `pg_triage`, only to its caller. It holds up no call of another caller. Callers that share one token without an MCP session count as one caller. Such a lock stays when its caller never comes back, and `ownpg doctor` shows it as `lock.caller_gone` after 15 minutes without a call. Behind a transaction pooler such as PgBouncer it is refused, because the pooler gives each transaction another server session; `pg_advisory_xact_lock` in a transaction works there. A function that takes such a lock inside a `pg_run_query` gives it back at the end of the call.
- `pg_read_file`, `pg_read_binary_file`, `pg_stat_file`, `pg_ls_dir`, the `pg_ls_*dir` functions, and `pg_file_read`, `pg_file_length`, and `pg_logdir_ls` of the old `adminpack` extension run in `pg_run_query`, and PostgreSQL decides whether the role may use them. Functions that write a file or import one stay refused.
- `pg_transaction` with `operation: begin` returns a handle. Pass it as `transaction` to run several calls in one transaction, then commit or roll back. Other calls keep working beside it, and beside a long statement: each works on a connection of its own.
- A statement stops after 30 seconds and waits at most 5 seconds for a lock. These tools take their own `timeout_seconds` instead: `pg_index`, `pg_vacuum`, `pg_analyze`, `pg_reindex`, `pg_refresh`, `pg_database`, `pg_migration_apply`, `pg_migration_undo`, `pg_dump`, `pg_dumpall_globals`, `pg_restore`, `pg_basebackup`, `pg_upgrade_check`, `pg_upgrade`, `pg_copy_objects`, `pg_backup_run`, and `pg_restore_rehearsal`.

## What asks for a confirmation

A call asks only when it drops or destroys something, when nobody can see before the run what it does, or when it opens hidden rows or values to others. Everything else runs at once, and a note in the answer says what the change means.

- Every `drop`: a database, schema, table, column, constraint, index, view, sequence, routine, trigger, type, extension, publication, subscription, replication slot, foreign server, user mapping, foreign table, tablespace, statistics object, role, or policy. What it held is gone.
- `pg_table` with `truncate`, and `pg_update`, `pg_delete`, `pg_merge`, or `pg_run_write` without a condition that narrows the rows: every row is changed or gone.
- `pg_column` with `alter_type` and a `using` expression: the old values are replaced.
- `pg_replication_slot` with `advance`: the reader of the slot never gets what is passed over.
- `pg_run_write` with DO or CALL: nobody can see what the body changes. Inside an open `transaction` it runs at once, because you can look and roll back.
- `pg_migration_apply` and `pg_migration_undo`: only when the file holds one of the statements above. The dry run says which one.
- `pg_backup_run`: only when this run deletes older backups beyond the kept count of the policy, and it names them.
- `pg_restore` with `clean: true`, and `pg_copy_objects` with `clean: true`: they drop the objects first. `pg_restore` of a plain SQL dump into a database that is there: only its text says what it changes. A restore into a new database does not ask.
- `pg_upgrade` with `operation: run` and the method `link` or `swap`: the old server cannot be used again.
- `pg_backend` with `terminate`: the session ends, and its open transaction is lost.
- `pg_cluster_action`: every session on the old primary ends, and transactions that the new primary does not have yet can be lost.
- `pg_policy` with `disable_rls`, also as `ALTER TABLE ... DISABLE ROW LEVEL SECURITY` in a migration: every role with a right on the table sees every row.
- `pg_policy` with `no_force_rls`, also as `ALTER TABLE ... NO FORCE ROW LEVEL SECURITY` in a migration: the owner of the table sees every row.
- `pg_masking_rules_set`: values that were hidden can become readable. The dry run names each rule that the list leaves out and offers the call with `replaces`, the rules that are stored now. A list that leaves out a rule or weakens one is refused without it, and also when somebody changed the stored rules in between.

## What masking does

A file that SQL reads on the server, for example with `pg_read_file`, is outside masking.

Masking helps an honest client avoid seeing values. It is not a security boundary: OwnPG reads the statement and the catalog, and the database role can still read the column. The only firm boundary is a database role without SELECT on that column. For a table `app.users` with the columns `id`, `email`, and `note`, and the role `app_reader`, these two lines set it:

```sql
REVOKE SELECT ON app.users FROM app_reader;
GRANT SELECT (id, note) ON app.users TO app_reader;
```

A rule covers every column of its name, also when a table or a schema is written before it, as in `app.users.email`. Any statement may use a covered column: in a filter, a join, a sort, a group, `DISTINCT`, an expression, a CTE, a sub-select, a write, or a definition. OwnPG parses the statement, follows each output column back to its source through aliases, views, and SQL routines, and masks the answer:

- The value itself, under any name, comes back in the form of its rule: `redact`, `email`, or `last4`. `lower`, `upper`, `trim`, `min`, `max`, `coalesce`, `nullif`, a CASE that returns the column, and a plain cast to text count as the value itself.
- Anything else that is computed from it, such as `substr(email, 2)`, `email || 'x'`, or `email = 'a@b.c'`, comes back as `***`. The `email` and `last4` forms would give the value away piece by piece there.
- A whole row as JSON, such as `to_jsonb(u)`, keeps its other fields, and only the covered ones are masked.
- `count(email)`, `email IS NULL`, `EXISTS`, and ranks stay readable, because they show no value.
- A column whose source OwnPG cannot find comes back as `***`, and `notes` says why. This happens with a PL/pgSQL routine that reads a covered table or uses EXECUTE, a routine in another language, `dblink`, and SQL text that is built at run time.
- `pg_stat_activity`, `pg_stat_statements`, `pg_prepared_statements`, and `pg_cursors` show their statement text with each value as `?`. `pg_stats` and its family show `***` for the sample values. Every other column of these views is readable.
- `pg_copy` direction out masks inside the COPY statement, so the value never leaves PostgreSQL. A row in JSON form becomes `***` there.
- A page of a cursor follows the rules that hold when it is read.
- A plan holds no row values. A constant in it that the caller did not write is shown as `***`.

A write may copy a covered value into another column, as in `INSERT INTO app.log (note) SELECT email FROM app.users`. The write runs, and its own `RETURNING` is masked. The copy then stands in a column that no rule covers, so later reads show it. `notes` names that column; add a rule for it with `pg_masking_rules_set` when it should stay hidden.

What stays open:

- A filter, a join, and a sort let a caller test guesses: `count(*)` with `email LIKE 'a%'` says how many values start with an a.
- An operator, a cast, an aggregate, a trigger, or a column default that calls a routine which reads the column is not followed, and neither is a C function of an extension.
- A copy of the values that was stored under another name before the rule stays readable.
- Another session can change the catalog between the check and the statement.

## Read tools

- `pg_list_objects`: list tables, views, sequences, routines, types, indexes, extensions, publications, event triggers, and schemas.
- `pg_triage`: run a bounded set of read-only checks and return one verdict with the evidence behind it, plus typed next calls. `focus` narrows the plan (`overall`, `connections`, `locks`, `bloat`, `vacuum`, `indexes`, `replication`, `lifecycle`), `table` adds the checks for one table, and `plan_only` returns the plan without running it. The overall plan also names replication slots that nobody uses while they hold WAL back, and databases that a cut-off restore rehearsal left.
- The `lifecycle` focus of `pg_triage` looks at the life of the database: whether the major version still gets fixes, whether the schema has a migration history (of OwnPG or of another tool), which settings do not fit the database and the host, which extensions are behind the host, and whether the WAL archive fails. Only with a stored backup policy does it also say whether a backup is due.
- `pg_describe`: describe one object. A table gives columns, constraints, indexes, triggers, policies, and size; a routine gives every overload.
- `pg_run_query`: run one read statement, with paging for large results. A masked column is masked on every page. A function that reads SQL or a table name from text (`query_to_xml` and its family, `ts_stat`, `ts_rewrite`, `crosstab`, `connectby`, and `xpath_table`) and `pg_logical_slot_peek_changes` run here, held to reading by the read-only transaction. SQL given as a literal follows the same rules as a direct statement: it stays in the served schema and cannot call a refused function. SQL that is built at run time is limited only by the database role. `nextval`, `setval`, `pg_logical_slot_get_changes`, and every `dblink` function that uses a connection count as writes and need `pg_run_write`. `set_config` with `true` works like `SET LOCAL`: it needs `pg_run_write` and an open `transaction`.
- `pg_count`: count the rows a filter matches.
- `pg_explain`: show a statement's plan. `sql` is the statement, alone or with EXPLAIN and its options in front; those options are used, and the arguments add to them. With `analyze`, a statement that writes runs in a transaction, is measured, and is rolled back, and the answer carries `rolled_back: true`. That needs a mode and a token that allow the write, and no confirmation. The statement runs for real before the rollback: triggers fire, locks are held, and a sequence keeps the numbers it gave out. A trigger or function that writes a file, uses `dblink`, or runs in an untrusted language keeps its effect. The tool keeps its read-only hint, because the rows end as they were. On PostgreSQL 19, `io: true` adds the asynchronous reads and writes to a measured plan.
- `pg_masking_rules`: read the column masking rules in `masking.json`. It loads in every mode and takes no argument.
- `pg_health`: summarize server health as a list of checks.
- `pg_doctor`: report the connection, TLS, the role, each setting of OwnPG that is not on its default with where it comes from, and what fails in OwnPG. `ownpg config show` lists every setting.
- `pg_guide`: read the full guide of a tool, the plan of a whole job such as `restore_after_loss`, or the agent skill, by its name.

## Write tools

- `pg_insert`: insert rows from structured values. On PostgreSQL 19, `on_conflict: select` with `returning` gives the row that is there and changes nothing. `returning` results are masked when rules cover a returned column.
- `pg_update`: update the rows a filter matches. `returning` results are masked, and so are the covered fields in the row images of `returning_old_new`.
- `pg_delete`: delete the rows a filter matches. A repeat can delete rows that came to match since the first call, so read the rows before a retry, or send a `run_once_key`. `returning` results are masked.
- `pg_merge`: upsert rows with MERGE. `returning` results are masked.
- `pg_run_write`: run one data statement when the structured tools cannot express it. DDL is refused, a statement that ends in a SELECT also needs the `ownpg:read` scope. A DO block or a CALL needs `confirm: true` outside an open `transaction`, because its body cannot be read for what it drops. The settings of a DO block do not stay on the connection, and while masking rules exist its error text is withheld. `SET LOCAL` runs inside a `transaction` handle. A write to a system catalog or to `pg_settings` runs where PostgreSQL allows it; an UPDATE of `pg_settings` holds for the connection OwnPG uses, until it reconnects or runs a statement that calls a routine, because OwnPG cleans the connection after that. `COMMIT PREPARED` and `ROLLBACK PREPARED` end a prepared transaction of the database of the call. `NOTIFY` and `pg_notify` send a notification. `LISTEN` runs, but no tool hands out what arrives on the channel, and the listening ends with the call or its transaction. `RETURNING` results are masked.
- `pg_copy`: load or return rows in bulk with COPY, as text or csv. On PostgreSQL 19, `format: json` returns one object per line. Direction out needs the `ownpg:read` scope, and masks each covered column.
- `pg_approval`: request, decide, or list an approval in the `ownpg_approvals` table, so a destructive step can name the approval that allowed it. For a migration, pass `checksum`, the SHA-256 that `pg_migration_plan` returns for the file: the approval counts only for that content. The principal that approves must differ from the one that requested it: over HTTP that is another token, and over stdio another system user. One approval authorizes exactly one apply, and until it is used, `decision: denied` takes it back. No other tool writes the `ownpg_approvals` table by name: a direct write, a routine body that names it, a rename to it, and a `pg_restore` of a plain SQL dump that holds it into an existing database are refused. A routine or a query text that builds the name from parts, or a routine that existed before, can still reach it. The only firm boundary is a table that another database role owns, with no write privilege for the role OwnPG connects as. `pg_approval`, and an apply with an `approval_id`, then need a server that connects as the owner.
- `pg_masking_rules_set`: replace the column masking rules in `masking.json` (`redact`, `email`, `last4`). It loads in the write modes. Call it with `dry_run: true` first, then `confirm: true`; an empty `columns` list clears the rules only after the same confirmation. Each change goes to the audit log. An operator who sets `allow_masking_changes` to off locks the rules, and the tool is then not loaded.

## Transactions

- `pg_transaction`: begin, commit, or roll back a handle, set a savepoint, and report its state. An idle handle expires after 60 seconds and an open one after 300.

## DDL tools

- `pg_database`: list the databases of the server with owner, encoding, locale, size, limit, and sessions; create one (owner, template, encoding, locale, provider, tablespace, connection limit), copy, rename, alter, or drop it. A locale or an encoding starts from `template0` on its own. PostgreSQL copies, renames, and drops only a database without sessions and prepared transactions: OwnPG closes its own idle connections first, `object.busy` names the others, and `force: true` ends the sessions for a drop. The served database can be copied; to rename or drop it, start OwnPG on another one.
- `pg_schema`: list, create, rename, give to another owner, or drop a schema, also inside a `transaction`. A schema that holds objects needs `cascade: true`, and the dry run lists what goes with it.
- `pg_table`: create, alter, truncate, or drop a table, attach or detach a partition, and finish a concurrent detach that stopped halfway.
- `pg_column`: add, change, or drop a column.
- `pg_constraint`: add, change, validate, or drop a constraint.
- `pg_index`: create, drop, rename, or rebuild an index.
- `pg_view`: create, drop, or refresh a view.
- `pg_sequence`: create, alter, or drop a sequence.
- `pg_routine`: create, alter, or drop a function or procedure in any language the database has. PostgreSQL decides who may use a language: an untrusted one, such as `plpython3u`, is for superusers.
- `pg_trigger`: create, rename, drop, enable, or disable a trigger. `create_event` and `drop_event` work on an event trigger, and so do `enable` and `disable` without a table.
- `pg_type`: create, alter, or drop a type.
- `pg_extension`: install, update, or drop an extension, or list what the host has. No extension is refused by name: PostgreSQL decides what the role may install. For one that reaches outside the database, such as `dblink`, `http`, or `plpython3u`, `notes` says in one sentence what it can do.
- `pg_publication`: the sending side of logical replication: create, alter, rename, or drop a publication. On PostgreSQL 19, `for_all_sequences` publishes the sequences, `except_tables` leaves tables out of `for_all_tables`, and `set_all` changes both.
- `pg_subscription`: the receiving side of logical replication: list, create, enable, disable, refresh, change its publications, connection, or options, skip one failed transaction, rename, give to another owner, or drop. A password in the connection is used and never shown. On PostgreSQL 19, `server` names a foreign server that holds the connection, and `refresh_sequences` takes the sequence values again.
- `pg_replication_slot`: list the slots with the WAL each one holds back, create, copy, advance, or drop one.
- `pg_foreign_server`: name another database server, and install the extension of its wrapper when it is missing.
- `pg_user_mapping`: store the login a role uses on a foreign server. A password appears in no answer, log, or dry run.
- `pg_foreign_table`: import the tables of a foreign server, or create, change, and drop them one by one.
- `pg_tablespace`: list, create, change, empty, or drop a tablespace.
- `pg_statistics`: list, create, change, or drop extended statistics.
- `pg_comment`: set or remove a comment on an object.

`pg_migration_apply` and `pg_migration_undo` belong to this group too. [Migration tools](#migration-tools) describes them.

## Role tools

- `pg_role`: create, change, rename, and drop roles, their memberships, and their default settings. A password is hashed before it leaves OwnPG. The undo of a dropped role brings its attributes and memberships back, and not its password, settings, or grants.
- `pg_grant`: grant and revoke privileges on objects, a schema, the database, and server parameters (PostgreSQL 15 and later), and set default privileges. `columns` keeps a grant or a revoke on a table to single columns, with SELECT, INSERT, UPDATE, REFERENCES, or ALL. A revoke on the whole table also takes the rights on its columns; the answer names them, and its undo gives them back when they were all there was.
- `pg_policy`: manage row-level security policies. `disable_rls`, `no_force_rls`, and `drop` ask for a confirmation.
- `pg_privileges`: list the grants on an object, what a role can do, and the default privileges, and apply a least-privilege template. A right on single columns shows as `SELECT (id, name)`.

## Maintenance tools

- `pg_vacuum`: run VACUUM, CHECKPOINT, or, on PostgreSQL 19, REPACK: `operation: repack` rewrites one table without its dead space, and with `concurrently: true` others go on reading and writing it. PostgreSQL skips a table the role may not maintain without an error, so the answer counts only the tables that were vacuumed and names the others.
- `pg_analyze`: run ANALYZE, with the same honest count.
- `pg_reindex`: rebuild indexes.
- `pg_refresh`: refresh a materialized view.
- `pg_backend`: cancel or terminate a backend. Cancel before you terminate.
- `pg_configure`: set or reset one parameter. `target: server` uses ALTER SYSTEM and reloads the configuration, `database` and `role` store the default of new sessions, and `transaction` runs `SET LOCAL` inside an open handle. The answer shows `old_value`, `new_value`, and `needs_restart` under `details`. `operation: reload` rereads the configuration files. The database target needs the `ownpg:ddl` scope as well, and the role target `ownpg:roles`.
- `pg_cluster_action`: call the Patroni switchover or failover endpoint for a named candidate. It needs a stated RPO and `confirm: true`, takes `dry_run: true` to show the planned request without sending it, and reads `OWNPG_PATRONI_URL` and an optional `OWNPG_PATRONI_TOKEN`. A failover sends `data_loss: ok`, because the caller's RPO statement is the acceptance of that loss.

## Monitoring tools

- `pg_activity`: list the running sessions of every database, each with the name of its database.
- `pg_locks`: list lock waits and their blockers.
- `pg_top_queries`: list the most expensive statements from `pg_stat_statements`.
- `pg_vacuum_needs`: report tables that need a vacuum, on PostgreSQL 19 with the score that decides which one autovacuum takes next.
- `pg_bloat`: estimate table and index bloat.
- `pg_indexes_health`: find invalid, duplicate, and unused indexes.
- `pg_replication`: report standby and slot state.
- `pg_wal`: report WAL and checkpoint activity.
- `pg_settings`: list the server settings that differ from their default, with that default. `pattern` finds others by name, such as `autovacuum%`, and `%` lists every one.
- `pg_pool_status`: report PgBouncer pool status when OwnPG connects through PgBouncer. The database, client, and server reports show only the database this server serves; the pool, statistics, list, and version reports describe the whole instance.
- `pg_topology`: report the cluster role, the current WAL position, each standby with its state and replay lag, each replication slot, and one verdict on whether a failover target exists and whether it is synchronous.
- `pg_alerts`: evaluate the rules in `alerts.json` over replication lag, active connections, idle transactions, and the longest transaction, and report the firing and clear rules, and those that the role cannot measure without `pg_read_all_stats`.
- `pg_sample`: return a bounded sample of rows from one table with the masking rules applied.
- `pg_compliance_report`: check SCRAM password storage, SSL, connection logging, superuser count, row level security, pgaudit, public schema grants, and data checksums, and report pass, fail, or unknown for each.
- `pg_capacity`: report the database size, the ten largest tables, connection use against `max_connections`, temporary bytes, WAL bytes, and the oldest transaction.

Statement text from the monitoring tools has every string and number literal replaced by `?`, and a statement that mentions a password, secret, or credential is withheld.

## Host tools

- `pg_dump`: write a dump of the whole database, with every schema and extension, or of one schema with `schema`, or of named `tables`. Without `format` it is a custom archive, which `pg_restore` reads whole or in parts, and plain SQL when the file name ends in `.sql`. It is not loaded in write-only mode, and its `readOnlyHint` is false because it writes a file.
- `pg_dumpall_globals`: dump roles and tablespaces with `pg_dumpall`. It is not loaded in write-only mode, and it writes a file.
- `pg_restore`: load a dump, also a plain SQL one, which goes through `psql`. It needs a write mode.
  - The `ownpg_approvals` table never comes back. An archive is restored without it, and `notes` says so. A plain SQL dump that holds it goes into a new database with `new_database`, where OwnPG drops that table before it answers.
  - A new database is dropped again when the restore fails or is cancelled. When that is not possible, the answer says so and holds the call that drops it.
  - Without `new_database` it goes into the database of the call, in one schema, and the answer names the schemas that stay in the archive. `clean: true` drops the objects first and asks for a confirmation.
  - `new_database` makes a database of that name and restores the whole archive into it, or only the parts named in `schemas` or `tables`. `from_database` names the database whose backup folder holds the file.
  - A new database gets no subscription of the archive, because it would share the replication slot of the original, and a restore in parts gets no publication. `notes` says so.
  - A restore into an existing database that names `ownpg_approvals` in `tables` is refused, so name the other tables there.
  - A plain dump is read before it runs. A `psql` command in it other than the ones `pg_dump` writes is refused, because such a command can run a program on the host.
  - A restore that started and ended without a clear answer reports `commit.outcome_unknown` and keeps its `run_once_key`, because part of it may be committed.
- `pg_basebackup`: take a physical base backup. It asks for a fast checkpoint, so the copy starts at once, and a busy server feels some seconds of writes; `checkpoint: spread` is gentle and can wait for minutes. The role needs the `REPLICATION` attribute. It is not loaded in write-only mode, and it writes files.
- `pg_upgrade_check`: run `pg_upgrade --check` against two data directories. It writes log files, so its `readOnlyHint` is false.
- `pg_upgrade`: move the server to a new major version. It never starts or stops a server. `transfer` gives the stored password only to a server that proves who it is, by SCRAM or by a certificate that `sslmode verify-full` checked; a server that asks for it in clear text or as MD5 gets nothing, and the answer says what to change.
  - `plan` checks the server and gives two worked ways with the typed call or the command of each step. `done_by` says who does a step: a `tool` of OwnPG, or the `user` on the host.
  - `prepare` makes the new data folder. The operating system user that runs OwnPG may sign in there over the local socket.
  - `run` runs `pg_upgrade` with both servers stopped. The methods `link` and `swap` give up the old folder and ask for a confirmation.
  - `transfer` copies the roles and every database into the new server and compares both sides. Give it `new_datadir`, and it finds the port and the socket of the new server on its own.
  - `transfer` can be sent again after a failure: a database whose copy was finished and still holds the same is left alone. One that was cut off has to be dropped on the new server first, and the answer says so. Template and closed databases are left out and named.
  - `verify` checks the server you are connected to, and names each subscription that came over switched off with the call that switches it on.
- `pg_copy_objects`: copy tables or a whole schema into another database of the server, in one transaction, and compare the row counts.
- `pg_recovery`: bring a base backup back to a point in time, in a data folder of its own. It starts nothing and never touches a running server.
  - `status` shows the WAL archive and the base backups, and `create_restore_point` writes a named restore point.
  - An archive with files that end in `.gz`, `.lz4`, or `.zst` gets a restore command that unpacks them. `restore_command` sets another one.
  - `prepare` copies a base backup into a new folder, sets it up to stop at `target_time`, `target_name`, `target_lsn`, or `target_xid`, lets PostgreSQL read the settings back as a check, and gives the start command.
  - With `target_action: pause`, the default, the new server answers reads at the target, so you can look before you open it for writes.
- `pg_backup_list`: list the backups in the configured output directory with their kind, size, age, and what OwnPG put into them, newest first. With a stored backup policy, a note says when the newest one is older than the policy allows; without one, no tool speaks about a missing backup.
- `pg_backup_check`: prove that an archive inside the output directory is readable with `pg_restore --list`, and report the object count by type. For a plain SQL dump and a roles dump it says whether the file was written to its end, and names what brings it back. A compressed file has to be unpacked first.
- `pg_backup_policy_set`: record the backup policy (how often, how many to keep, the dump format, and one `schema` when the whole database is not wanted) in the data directory, where `pg_backup_status` reads it. One policy counts for every server and database of the data directory.
- `pg_backup_status`: report the policy, the newest backup and its age, the WAL archive state, and whether a backup is due. Only a dump or a base backup counts as a backup, not every file in the folder, and a dump that OwnPG wrote counts only when it holds what the policy asks for.
- `pg_backup_run`: save the whole database, or with `schema` one schema, under a UTC epoch name, and report what the file holds, its size, and its sha256. A server that is limited to one schema saves that schema. `timeout_seconds` is an hour by default. `dry_run: true` looks for `pg_dump`, its version, and the connection, and returns the planned file without taking the dump. The kept count of the policy counts per server, database, and content: a run removes one of its own dumps (`ownpg-backup-<digits>.dump`) only when that many newer ones hold the same or more, with at least as many tables, and asks for a confirmation when there is one to remove. A backup without a table, while the database has some, is the problem `backup.empty` and removes nothing. It is not loaded in write-only mode.
- `pg_restore_rehearsal`: restore a named archive into a scratch database, look whether every table of the archive is there, and drop the scratch database. A dump of one schema is restored as that schema, also without `schema`. The check says when the database has another number of tables today. It leaves out owners and rights. `dry_run: true` reads the archive, looks for the programs and the right to create a database, and creates nothing. The role has to be able to create databases.

These tools need the PostgreSQL programs on the host at the server's major version or newer. They load without them, and the call then answers `host_binary.missing` with what works in its place. Files go into a folder per server and database under the data directory, or into the output directory the operator set, readable by their owner only. While masking rules exist, `notes` says that the file holds the real values. OwnPG takes no backup by itself, and no tool asks for one first. A client that declares the MCP tasks extension runs `pg_dump`, `pg_dumpall_globals`, `pg_restore`, `pg_basebackup`, `pg_upgrade_check`, `pg_upgrade`, `pg_copy_objects`, `pg_backup_run`, `pg_restore_rehearsal`, `pg_migration_apply`, and `pg_vacuum` as tasks and polls `tasks/get` for the result. The other host tools answer in the call itself.

## Migration tools

`pg_migration_apply` and `pg_migration_undo` load with the ddl group, in the modes that write. The other four load with the host group.

- `pg_migration_status`: compare a directory of versioned .sql files with the applied history in the schema's `ownpg_migrations` table, and report each version as applied, pending, unfinished, changed, or missing (the list shows up to 500 versions and leaves out old applied ones first, the counts cover all), with whether it has an undo file and whether it ran in a transaction. It reads files and history only; the apply step creates the table. `note` and `nextCalls` say what to do about an unfinished, a changed, or a missing version.
- `pg_migration_create`: write the next versioned file into the directory, with its SQL when you give it, and an undo file `VERSION.down.sql` with `undo_sql` or `with_undo: true`. The number continues the files that are there, or a UTC timestamp when they use timestamps. No file is overwritten and nothing runs in the database.
- `pg_migration_plan`: list the pending files in version order with every statement kind and the first line. A file that cannot run shows its `problem`, and the others stay listed. A migration file may hold 10 MiB; a larger dump goes through `pg_restore`.
- `pg_migration_drift`: compare the live schema fingerprint with the fingerprint recorded when the last migration was applied. It is built from names, types, and definitions, so an index that was built again is no drift. A fingerprint of an earlier OwnPG or of another major version of PostgreSQL cannot be compared, and `note` says so.
- `pg_migration_apply`: apply one .sql file inside one transaction, and record its version, checksum, and fingerprint. A dry run writes nothing. A version that is applied already with the same checksum runs nothing and says so.
  - A file that runs outside a transaction can stop halfway. The answer then names the invalid index it left, with the calls that drop it and apply the file again. A version that stopped after its first statement, or was cut off, counts as unfinished: `unfinished: run_again` runs its file from the start, and `unfinished: mark_applied` completes its record when all of it is there.
  - The file may hold every statement the access mode and the token allow: DDL, INSERT, UPDATE, DELETE, DROP, GRANT, DO, and the rest. Every statement is classified first, and a refused one stops the file before anything runs. The caller needs the scope of every statement in the file, so a `GRANT` needs `ownpg:roles`.
  - A file that `pg_dump` wrote works as it is, with the rows of its `COPY ... FROM stdin`. `SET` and `set_config` count until the file ends, and one `BEGIN` and `COMMIT` around the whole file is fine. Another `psql` command is refused.
  - A statement that cannot run inside a transaction, such as `CREATE INDEX CONCURRENTLY`, `VACUUM`, or `ALTER SYSTEM`, goes into a file of its own; that file runs statement by statement and is recorded with `is_in_transaction` false.
  - `approval_id` names an approval for this version and for the checksum the file has now, so a file that was edited after the approval is refused. In a transaction, a failed migration leaves its approval approved. Outside one, a run that stopped after its first statement has used it. The operator can make an approval a condition with `require_migration_approval`.
- `pg_migration_undo`: undo the last migration, or with `to_version` every one that was applied after that version, newest first. It runs the undo files under the rules of a migration file and takes each version out of the history in the same transaction. An undo file counts also when the file of its version is gone. When an undo file is missing or cannot be read, nothing runs and the answer names it. With `require_migration_approval`, an approval has the subject `undo VERSION` and the checksum of the undo file, and covers one version per call. `version` names the last version, and nothing runs when another was applied since.

## Resources and prompts

- `postgres://{database}/{schema}` lists the objects in the schema.
- `postgres://{database}/{schema}/{table}` describes one table.
- `skill://ownpg/SKILL.md` is the agent skill: the tool choice by job, the safety rules, and what to do when a call fails.
- `ownpg://tools/{name}` is the full guide of one tool. `pg_guide` answers the same to a client that reads no resources.
- `start_project_database`, `change_schema_safely`, `restore_after_loss`, `tune_slow_database`, `move_to_new_version`, and `retire_database` are prompts for a whole job. Each one is a numbered plan with the typed calls to send, and leaves out the steps whose tools are not loaded. They speak about a backup only when a backup policy is stored.
- `diagnose_slow_query`, `review_indexes`, and `plan_column_change` are prompts for one question. Their arguments complete from the catalog.
- The [caller policy](configuration.md#caller-policy) rules the resources and the prompts as it rules the tools.

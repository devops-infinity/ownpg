#[must_use]
pub fn summary(tool: &str) -> &'static str {
    match tool {
        "pg_list_objects" => {
            "List the objects of a schema (tables, views, routines, types, indexes) and the extensions, publications, event triggers, and schemas of the database. Start here when you do not know a name."
        }
        "pg_describe" => {
            "Describe one object: the columns, constraints, indexes, triggers, policies, and size of a table, every overload of a routine, a type, a sequence, an extension, a role, or the grants on a relation."
        }
        "pg_run_query" => {
            "Run one read statement and return the rows, 100 by default. A truncated answer carries `cursor`; pass it back without sql for the next page."
        }
        "pg_count" => "Count rows: the planner's estimate at once, or the true count with exact.",
        "pg_explain" => {
            "Show the plan of one statement. analyze runs it and measures; a statement that writes is rolled back."
        }
        "pg_health" => {
            "Summarize connections, cache, transaction age, idle transactions, indexes, bloat, replication, and size, each as ok, warning, or critical."
        }
        "pg_doctor" => {
            "Report how OwnPG is connected and set up: role, TLS, version, mode, limits, server features, and the host programs it found."
        }
        "pg_guide" => {
            "Read the full guide of a tool, with every argument, or the plan of a whole job. The list explains the arguments of the everyday tools only."
        }
        "pg_masking_rules" => "Read the column masking rules.",
        "pg_triage" => {
            "Find out what is wrong: a bounded set of read-only checks, one verdict, and the calls that go deeper. Start here for a slow or sick database. focus lifecycle names the step that is missing in the life of the database."
        }
        "pg_insert" => {
            "Insert rows given as JSON objects, or upsert them with on_conflict. A column that a row leaves out becomes NULL when another row names it. Send a long decimal as a string."
        }
        "pg_update" => {
            "Update the rows a filter matches. Without a narrowing filter it needs confirm."
        }
        "pg_delete" => {
            "Delete the rows a filter matches. Without a narrowing filter it needs confirm."
        }
        "pg_merge" => {
            "Upsert rows with MERGE (PostgreSQL 15 and later). For writers that race on the same key, use pg_insert with on_conflict."
        }
        "pg_run_write" => {
            "Run one writing SQL statement that the structured tools cannot express: INSERT ... SELECT, CALL, DO, SET LOCAL, or a SELECT that writes, also through dblink. Schema changes go to their own tools."
        }
        "pg_copy" => {
            "Load or return many rows with COPY, as text or CSV, through this answer and never through a file on the server."
        }
        "pg_transaction" => {
            "Begin a transaction and get a handle; pass it as `transaction` to other tools, then commit or roll back. An idle handle ends by itself."
        }
        "pg_table" => "Create, change, truncate, or drop a table, and attach or detach partitions.",
        "pg_column" => "Add, change, rename, or drop a column.",
        "pg_constraint" => {
            "Add, validate, change, or drop a constraint: primary key, unique, check, foreign key, exclusion, or not null."
        }
        "pg_index" => {
            "Create, rebuild, rename, or drop an index. concurrently does not block writes."
        }
        "pg_view" => "Create, replace, refresh, rename, or drop a view or a materialized view.",
        "pg_sequence" => "Create, change, rename, or drop a sequence.",
        "pg_routine" => {
            "Create, replace, change, rename, or drop a function or procedure, in any language the database has."
        }
        "pg_trigger" => "Create, rename, enable, disable, or drop a trigger, or an event trigger.",
        "pg_type" => {
            "Create, change, rename, or drop an enum, composite, domain, or range type. A new enum value works only after its transaction commits."
        }
        "pg_extension" => "Install, update, or drop an extension, or list what the server has.",
        "pg_publication" => {
            "The sending side of logical replication: choose the tables whose changes go out. pg_subscription receives them."
        }
        "pg_comment" => "Set or remove the comment on an object, a role, or the database.",
        "pg_role" => {
            "Create, change, rename, or drop a role, its memberships, and its default settings. A password is hashed before it is sent."
        }
        "pg_grant" => {
            "Grant or revoke privileges on objects, single columns, a schema, the database, or a server parameter, and set the default privileges of future objects."
        }
        "pg_policy" => {
            "Turn row level security on or off for a table, and create, change, or drop its policies. disable_rls, no_force_rls, and drop need confirm."
        }
        "pg_privileges" => {
            "List the grants on an object, what a role may do, or the default privileges, or give a role the read_only, write_only, or read_write set."
        }
        "pg_vacuum" => {
            "Run VACUUM on the named tables, or on every table of the schema, or a CHECKPOINT. full rewrites and locks the table."
        }
        "pg_analyze" => {
            "Collect planner statistics for the named tables, or for every table of the schema."
        }
        "pg_reindex" => "Rebuild one index, or every index of a table or schema.",
        "pg_refresh" => "Refresh a materialized view.",
        "pg_vacuum_needs" => {
            "List the tables that need a vacuum or an analyze, most dead rows first."
        }
        "pg_backend" => "Cancel the statement of a session, or end the session. Cancel first.",
        "pg_activity" => "List the running sessions with their statement, wait, and age.",
        "pg_locks" => "List who waits for a lock and who blocks them.",
        "pg_replication" => "Report standbys, slots, and publications with state and lag.",
        "pg_wal" => "Report WAL, checkpoint, and I/O activity.",
        "pg_indexes_health" => "Find invalid, duplicate, and unused indexes.",
        "pg_bloat" => {
            "Estimate the wasted space of tables and indexes, or measure one table with exact_table."
        }
        "pg_settings" => {
            "List server settings with value, source, and pending restarts. pg_configure changes them."
        }
        "pg_top_queries" => "List the statements that cost the most, from pg_stat_statements.",
        "pg_pool_status" => {
            "Report the pools of PgBouncer from its admin console, when OwnPG connects through one."
        }
        "pg_dump" => {
            "Write a dump into the backup folder: the whole database, or with schema or tables a part of it. It holds the real values, also of masked columns."
        }
        "pg_dumpall_globals" => {
            "Write the roles and tablespaces of the server into a file in the backup folder."
        }
        "pg_restore" => {
            "Load a dump from the backup folder: into this database, or with new_database into a new one, whole or in parts. It runs in one transaction unless jobs or transaction_size is set."
        }
        "pg_basebackup" => {
            "Copy the whole server into the backup folder, the start for pg_recovery. The role needs REPLICATION."
        }
        "pg_upgrade_check" => {
            "Run pg_upgrade --check on two data folders. pg_upgrade plan gives the whole way."
        }
        "pg_backup_list" => "List the files in the backup folder with kind, size, and age.",
        "pg_backup_check" => {
            "Check that a dump or base backup can be read, and what it holds. pg_restore_rehearsal proves that it restores."
        }
        "pg_topology" => "Report primary, standbys, slots, and whether a failover target exists.",
        "pg_migration_status" => {
            "Compare a folder of migration files with the applied history: applied, pending, unfinished, changed, or missing."
        }
        "pg_backup_policy_set" => {
            "Store how often a backup is due, how many to keep, and the format. Only with a policy do other tools speak about a backup that is due."
        }
        "pg_backup_status" => "Report the backup policy, the newest backup, and the WAL archive.",
        "pg_backup_run" => {
            "Save the whole database under the policy, or with schema one schema, and remove older backups of the same content beyond the kept count."
        }
        "pg_restore_rehearsal" => {
            "Prove that a dump restores: load it into a scratch database, compare the tables, and drop it."
        }
        "pg_migration_plan" => {
            "List the pending migration files with their statements and checksums."
        }
        "pg_migration_apply" => {
            "Apply one migration file in one transaction and record it. The file may hold any statement the mode allows, and a file of pg_dump works. A statement such as CREATE INDEX CONCURRENTLY needs a file of its own."
        }
        "pg_migration_drift" => "Tell whether the live schema changed since the last migration.",
        "pg_approval" => {
            "Request, decide, or list an approval, which pg_migration_apply can demand."
        }
        "pg_alerts" => {
            "Evaluate the rules in alerts.json: replication lag, connections, idle and long transactions."
        }
        "pg_masking_rules_set" => {
            "Replace every column masking rule: send the rules that stay as well. Run dry_run first, then confirm."
        }
        "pg_sample" => "Return a few rows of a table with masking applied.",
        "pg_compliance_report" => {
            "Check password storage, TLS, logging, superusers, row level security, public grants, and checksums."
        }
        "pg_capacity" => {
            "Report database size, largest tables, connections, temporary and WAL bytes, and the oldest transaction."
        }
        "pg_cluster_action" => "Switch over or fail over a Patroni cluster to a named member.",
        "pg_database" => {
            "List, create, copy, rename, change, or drop a database. Name the one to work on in `name`; every other tool works in it with `database`."
        }
        "pg_schema" => "List, create, rename, hand over, or drop a schema.",
        "pg_configure" => {
            "Set or reset a setting for the server (ALTER SYSTEM with reload), a database, a role, or an open transaction. The answer says whether a restart is needed."
        }
        "pg_migration_create" => {
            "Write the next versioned migration file, with an undo file when wanted. pg_migration_apply runs it."
        }
        "pg_migration_undo" => {
            "Undo the last migration, or every one after to_version, with the undo files."
        }
        "pg_subscription" => {
            "The receiving side of logical replication: copy and follow the tables of a publication on another server. The tables must exist here first; pg_copy_objects or pg_dump with schema_only brings them. A password is never shown."
        }
        "pg_replication_slot" => {
            "List, create, copy, advance, or drop a replication slot. A slot that nobody reads keeps WAL until the disk is full."
        }
        "pg_foreign_server" => {
            "Name another database server for foreign tables; the wrapper is installed when it is missing. Then pg_user_mapping stores the login and pg_foreign_table brings the tables."
        }
        "pg_user_mapping" => {
            "Store the login a local role uses on a foreign server. A password is never shown."
        }
        "pg_foreign_table" => {
            "Import the tables of a foreign server, or create, change, and drop them one by one. Query them like any table."
        }
        "pg_tablespace" => {
            "List, create, change, empty (move), or drop a tablespace, a folder on another disk of the server."
        }
        "pg_statistics" => {
            "List, create, change, or drop extended statistics, for columns whose values belong together and mislead the row estimate. pg_analyze fills them."
        }
        "pg_copy_objects" => {
            "Copy tables or a whole schema into another database of this server and compare the row counts. The target is made when it is missing."
        }
        "pg_recovery" => {
            "Bring the server back to a point in time, in a new folder: status shows the WAL archive and base backups, create_restore_point names a moment, prepare builds the folder and gives the start command. It starts nothing."
        }
        "pg_upgrade" => {
            "Move the server to a new major version: plan gives the steps, prepare makes the new folder, run or transfer moves the data, verify checks the result. It starts and stops no server."
        }
        _ => "",
    }
}

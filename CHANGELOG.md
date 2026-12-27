# Changelog

All notable changes to this project are documented in this file.

The format follows [Keep a Changelog 2.0.0](https://keepachangelog.com/en/2.0.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [8.0.0] - 2026-12-27

Check two things first. A `commit` could answer that it saved every change after the connection behind the transaction was lost and replaced, and then nothing was saved. And `pg_upgrade` with `transfer` could take a copy that was cut off for a finished one. When you moved a server with `transfer` and a run was interrupted, compare the tables and indexes of each database before you delete the old server.

### Security

- **Breaking:** without authentication, the REST routes and `/metrics` accept only a local `Host` and `Origin`, as `/mcp` does. A web page that points its own name at this machine, or a proxy without a sign-in, could reach the database through them. A public name needs `--auth bearer` or `--auth oauth`.
- The HTTP server speaks HTTP/1 only. Idle HTTP/2 connections could use up every connection without a token.
- A connection string given as `--database`, `--host`, or `--user` is refused, and its password is no longer printed. The same holds for a password in a mistyped command line, in the Patroni address, in the address of the metrics collector, and in a panic report.
- A request body has a deadline as a whole, not only between two parts of it.
- With a token required, `/healthz/ready` no longer names the codes of open problems.
- **Breaking:** a remote server that offers no TLS no longer gets the password in clear text while `sslmode` is `prefer`, the default, or `allow`. Somebody on the way could take TLS away and ask for it. The PostgreSQL programs that OwnPG starts follow the same rule, and one older than version 16, which cannot refuse, does not run in that case. SCRAM works as before, and `sslmode=disable` still sends what the server asks for.
- An OAuth token whose header marks a parameter as critical is refused.
- `zvariant`, `zvariant_derive`, and `zbus_names`, which nobody maintains any more, are gone from the dependencies. OwnPG uses the keychain stores directly, and stored passwords stay where they are.
- The release workflow takes the signing keys from the protected environment `release`, and attests on GitHub which files it published.
- Failed sign-ins over IPv6 are counted per /64 network, and a trusted proxy is recognized on an address that serves IPv4 and IPv6.
- `ssh-agent` and `ssh-add` are taken from absolute folders of `PATH` only and get no variable of OwnPG.

### Changed

- **Breaking:** the message and the remedy of `handle.state` say what happened to the work of a transaction that ended: saved, rolled back, or unknown. `pg_transaction` with `status` has the new state `outcome_unknown` and the field `advice`.
- **Breaking:** a spent call budget is `policy.budget_spent` with the seconds to wait, a missing approval is `approval.required` with the request to send, and a "no" of the person at the client is `confirmation.declined`. The first two were `policy.refused` and the last one `statement.refused`. Over REST, a spent budget answers 429 with `Retry-After`.
- **Breaking:** the undo call that `pg_migration_apply` returns names its version, and `pg_migration_undo` refuses it when another version was applied since.
- **Breaking:** a migration outside a transaction that was cut off or stopped halfway is `unfinished`. `pg_migration_apply` and `pg_migration_undo` refuse it until `unfinished` says `run_again`, `mark_applied`, or `mark_undone`. The table `ownpg_migrations` gets the columns `state` and `started_at` by itself.
- **Breaking:** undoing several migrations in one call while approvals are required returns `argument.invalid`.
- **Breaking:** `pg_dump` refuses `compress` with plain SQL, because no tool could bring that file back. `pg_basebackup` refuses `wal_method: none` on a server that does not archive its WAL. `pg_restore` without `new_database` refuses an archive that holds nothing of the schema of the call.
- **Breaking:** `pg_backup_policy_set` refuses `schedule_hours: 0` and a schema that the database does not have. `alerts.json` with an unknown key or without `rules` counts as damaged.
- **Breaking:** `pg_health` has the status `unknown`, `pg_triage` answers `unknown` when nothing is wrong and a check could not run, and `pg_capacity` returns null for what the role may not see. They answered `ok` and zero.
- **Breaking:** a bearer caller sees in the tool list only the tools its token allows. A tool or a plan that this server does not load answers `tool.not_loaded` or `prompt.not_loaded`, with the cause and who can change it. `pg_guide` gives the guide of a tool only to a caller that may use that tool.
- **Breaking:** `pg_role alter` asks for `confirm: true` when the change would lock OwnPG out of the role it signs in with. `pg_pool_status` answers `config.invalid` when the settings do not lead to PgBouncer.
- **Breaking:** a port that is taken is `config.invalid` for `bind`, with exit code 2.
- **Breaking:** a service name without a section in the service file stops the start. A `hostaddr` no longer counts when the host comes from a source that ranks higher. A relative path in a profile counts from the folder of the profile file. A profile, service, or password file that cannot be reached is an error and no longer counts as absent.
- **Breaking:** `ownpg audit export` refuses a wrong `--since` or `--until` before it opens a file, and a damaged line in a time range is `audit.tampered`. `ownpg audit verify` answers `config.format` for a log of a newer format.
- **Breaking:** in `ownpg-core`, `ResultSet` has `first_row`, `HandleStatus` has `advice`, `RunQueryArgs` has `transaction`, `HandleState` and `HandleTrouble` have new values, and `verify_chain` returns a report.
- `pg_run_query` takes `transaction` and then sees the changes of that open transaction. Each page of a read says which row it starts from.
- The message of a failed statement carries the hint of PostgreSQL, and the message of a failed connection its cause. The remedy fits the cause: the sign-in, no free connection, a server that is starting, a certificate, or a standby.
- `pg_backup_run`, `pg_restore_rehearsal`, and `pg_migration_apply` run as MCP tasks.
- **Breaking:** `pg_masking_rules_set` refuses a list that leaves out a stored rule, or gives its column a weaker mask, until `replaces` holds the rules that are stored now. The dry run names each such rule and offers the call.
- **Breaking:** the JSON of `ownpg update` says `is_update_available` in place of `updateAvailable`.
- **Breaking:** in `ownpg-core`, `SessionDetails::is_tls_used` is a `bool`, `TlsPlan` holds `mode` in place of `driver_mode`, and `Connector::driver_config` takes only the candidate and needs the `Negotiator` of `Connector::negotiator`.
- `ownpg health`, `ownpg audit verify`, and `ownpg skill install` take `--format json`.
- A release archive holds the manual pages in `man` and the shell completions in `completions`, and Homebrew installs them.
- `pg_approval` with `list` shows how long each request waits, and `pg_health` names waiting requests. A dry run of a migration says which approval the real call needs.
- `pg_restore_rehearsal` restores without owners and rights, compares the tables by name, and no longer needs `createdb`. `pg_backup_list` and `pg_backup_status` show the last rehearsal.
- `pg_backup_check` says for a plain SQL dump and a roles dump whether the file was written to its end.
- `pg_table` takes `timeout_seconds`, and `finish_detach` ends a concurrent detach that stopped halfway.
- `pg_database list` marks a database that a cut-off drop left invalid, and `pg_tablespace list` shows in `home_of` which databases live in a tablespace.
- `pg_triage` checks subscriptions and the WAL archive, and `pg_upgrade_check` takes `user`. `pg_upgrade verify` takes `expected_version` and fails on a server of another major version.
- `ownpg doctor` checks the callers, masking, alert, and token files, and exits 1 when an audit log that cannot be written would stop the server. Its JSON gives a failed check its `code`.
- `ownpg man` lists each profile key with its meaning, type, default, flag, and variable. `ownpg update` names the upgrade command for the way OwnPG was installed.
- `RUST_LOG` adds to the default log filter. `CLICOLOR=0` and an unset `TERM` turn color off.
- `sha256.sum` of a release lists every file of it, and released programs no longer hold folder names of the machine that built them.
- OwnPG is built with Rust 1.101.0. The minimum to build it stays 1.89, and a musl build needs `make`.
- The dependencies moved to their newest releases, among them zbus 6.9.0, rpassword 8.0.0, thiserror 2.0.24, and curve25519-dalek 5.1.1.

### Fixed

- A `commit` no longer reports success for a transaction whose connection was replaced.
- When both call budgets are spent, the answer names the longer wait. It named the wait for the minute, and the same call was then refused for the day.
- A subscription that is switched off after an error is told to remove the cause, enable, and refresh, in that order. It was told to disable it again and to refresh, which PostgreSQL refuses.
- An answer 401 says what to do, such as how long to wait until the token counts or which audience it needs, and approving an approved request says who sends which call next.
- The Linux files named `musl` keep their memory flat. A server under load could grow past 1 GiB, because the C library held on to freed memory. They use jemalloc now, for the SQL parser too.
- A `commit` that loses its connection asks the server what happened also when the transaction wrote no row. It reported success, although a `NOTIFY` can be lost with the connection.
- `ownpg doctor`, `pg_doctor`, and the TLS warning know whether the connection is encrypted. With `sslmode=prefer` they could say the wrong one.
- The empty socket folder of a `pg_upgrade run` that outlived OwnPG is removed.
- The cleaning between calls no longer resets the settings of an open transaction or releases its advisory locks.
- `pg_upgrade` with `transfer` copies a database again that was cut off, and names the template, closed, and invalid databases that it leaves out. After a failed `pg_upgrade run`, the answer says step by step how the old server comes back.
- A stop of OwnPG no longer ends a running `pg_upgrade run`. A cancelled program is asked to end before it is killed, so parallel workers stop too.
- `pg_restore` names the schemas that stay in the archive, brings back a database that was dropped, and keeps the reason when an archive cannot be read.
- A database that a prepared transaction holds is named with the calls that end the transaction.
- `pg_database list` and the plan of `pg_upgrade` no longer fail when another session drops a database at that moment.
- `pg_tablespace move` moves the objects of every role that the connected role may act for, counts what really moved, and names the owners whose objects stay. A refused drop offers calls that empty the tablespace, also when it is the default of a whole database.
- The undo of a publication change on a subscription no longer copies the rows again. The undo of a dropped subscription keeps its options, and the undo of a dropped slot keeps its database. A publication with row filters, column lists, or schemas gets the exact statement in place of an undo call that would publish more.
- `pg_subscription` says what is wrong with a subscription that stands still, and offers `keep_slot` when the publisher does not answer.
- `pg_reindex` names the unfinished copies that a stopped concurrent run left. `pg_vacuum` and `pg_analyze` name the tables that `skip_locked` left out. Emptying a materialized view is no longer reported as filling it.
- A failed import of foreign tables names the missing login or the address.
- Two servers can no longer run the same undo file, or the same file outside a transaction, twice. A migration asks to correct the file only when the file is the cause.
- A repeated `run_once_key` says that the first call still runs in another server. It said that the outcome was unknown, so a write could be sent twice.
- A task is no longer stopped one hour after its start. Its result is kept for one hour after its end, and a shutdown over HTTP waits for running tasks.
- `pg_backup_check` no longer calls a tar base backup, a roles dump, or an archive of a newer `pg_dump` damaged. A backup that cannot run on this machine is told to the operator with the step that ends it.
- `pg_health`, `pg_triage`, `pg_alerts`, and `pg_activity` no longer answer that all is well when the role may not see the sessions of others, and name the right that is missing.
- A removed `masking.json` or `callers.json` is told as gone after a restart, and a removed `alerts.json` no longer switches every alert off in silence.
- An audit log that is emptied while the server writes is told as lost data, `ownpg audit verify` accepts a log that goes on after its checkpoint, and calls that an ended server could not record are counted.
- A repeated loss or internal error is told each time, and an open problem stays until it is solved.
- `ownpg audit export --out` never replaces an audit log. The rotation of `--log-file` removes only its own dated files; it could delete other logs in the same folder.
- `ownpg config init --force` no longer destroys its own backup, and the secret commands keep the comments, the order, and a link of the profile file.
- A profile with a keychain password works on a machine without a keychain, and a locked keychain no longer blocks a command.
- Host programs use the same address as OwnPG when `hostaddr` is set.
- After a key rotation, a valid OAuth token gets 503 with a wait time and no longer 401. An advisory lock that ends with an idle MCP session is told as `lock.lost`.
- A closed terminal stops the server with its normal cleanup, and a stop signal works while the server still connects. A silent SSH agent no longer blocks the start.
- A read-only standby, a lost connection, a changed SSH host key, and an unreadable known hosts file each name the way on.

## [7.0.1] - 2026-12-24

Check your masking rules first when one of them names a table, such as `app.people.email`, or stands in quotes. Until now such a rule masked nothing, while `pg_masking_rules_set` said that it counts, so the real values were shown to every caller. It masks from the start of this version. Call `pg_masking_rules`: it names each rule that fits no column of the database.

### Security

- A masking rule that names a table or a schema before the column, or that is written in quotes or in other upper and lower case, masks the column. It covers every column of that name in every table, and the answer says so. When two rules give one column different forms, the whole value is hidden.
- A masking rule that names no column, such as `people.*`, is refused. In `masking.json` it makes the file count as damaged, so no value is shown until it is correct. It counted as a rule before and masked nothing.
- The undo of `pg_grant` gives back exactly what the roles held. The undo of a revoke of `ALL` granted every right on the whole table to a role that held a few columns only. When one call cannot give it back, the note lists each right, and the undo of a grant names what was there before and would go with it.
- An empty variable about access, such as `OWNPG_MODE=`, is told as the problem `settings.access_ignored`, like a misspelled one. It counted as not set without a word, so the server was read-write. The defaults are the same as before.
- A misspelled `OWNPG_` variable about schemas, tools, or TLS, such as `OWNPG_ALLOWED_SCHEMAS`, counts as one about access.

### Changed

- The backups of a database lie in a folder of their own for each server, `output/HOST_PORT_IDENTIFIER/DATABASE/` in the data directory, and the existing files move there by themselves. The identifier is the one that PostgreSQL gave the server. A folder that you chose with `--output-dir` stays as it is.

### Fixed

- Two servers that are reached one after the other through the same address, such as a tunnel on one local port, no longer share the kept count of the backup policy, so one can no longer push out the backups of the other. The kept count deletes a backup only when OwnPG noted that it is of this server.
- A backup made before this version does not say which server it is of. It is not deleted by the kept count, and it does not count as the fresh backup that the policy asks for, so one is due at once. `pg_backup_run` names these files.
- A backup of another server at the same address is found by its name in `pg_restore`, `pg_backup_check`, and `pg_restore_rehearsal`, so it can still be restored after a server was made anew.
- A table with partitions counts each partition once in a dump. Each one counted twice before, so `pg_restore` said that a complete restore had failed and offered to drop the new database, the kept count of the backup policy left one backup too many, and a backup of one schema from 6.0.0 passed as the whole database, so no new backup was due.
- A backup that says nothing about its content, such as one of 6.0.0, no longer counts as a backup of the whole database. A file of another program still counts in a folder that you chose with `--output-dir`.
- `pg_restore_rehearsal` compares the restored tables with those that the backup holds, and takes the schema from the backup. It said that a good backup does not restore when the policy saves one schema, or when a table was added since.
- `pg_backup_run` offers a restore after a plain backup in place of a check that cannot read plain SQL.
- `pg_restore` with `new_database` makes the schema of a dump that holds only single tables, and says what to do when an extension is missing in the dump.
- `pg_column` with `operation: add` uses `default` and `identity`. It ignored them without a word, so the new column was empty in every row. `definition` works without a `name`.
- An RSA key without a passphrase in the older PEM form or in PKCS #8, as cloud providers hand out, signs in through the built-in SSH client. An encrypted key in an older form is answered with the command that renews its file, a wrong passphrase is named, and a server without a common algorithm is answered with `--ssh-transport system`.
- A role that may read only some columns gets their names in the error, not "a privilege this call could not name", and `pg_sample` no longer asks to make that role the owner of the table.
- A dump that row level security stops names `BYPASSRLS` as the missing right.
- `pg_upgrade` says what to do when OwnPG was started after the server had stopped, and why the stored password is not tried for another `user`.
- `pg_settings` without `pattern` no longer lists three file modes as changed, and says which rows are the settings of its own connection.

## [7.0.0] - 2026-12-23

Check your backups first when you used `pg_backup_run`. From 2.0.0 to 6.0.0 it saved only one schema, `public` unless the call or the settings named another, so the backup of a project with a schema of its own could hold none of its tables. The kept count then took such a backup for a full one and could delete an older backup that held more. `pg_backup_run` of this version saves the whole database and says what each backup holds. `pg_backup_check` proves that an old one can be read, and `pg_restore_rehearsal` restores it into a scratch database and compares the number of tables.

The first start of this version brings the profile file, `callers.json`, and `backup-policy.json` up to date by itself. [UPGRADING.md](https://github.com/devops-infinity/ownpg/blob/main/UPGRADING.md) has every step from 6.0.0.

### Changed

- **Breaking:** `pg_backup_run` saves the whole database, with every schema and extension. It saved only the schema of the call, which is `public` unless something else is named, so the backup of a project with a schema of its own could hold no table. Name `schema` for one schema. A server that the operator limited to one schema saves that schema.
- **Breaking:** `pg_dump` writes the whole database when neither `schema` nor `tables` is named, and the argument `whole_database` is gone. Without `format` it writes a custom archive, which `pg_restore` reads whole or in parts, and plain SQL when the file name ends in `.sql`. It was plain SQL of one schema.
- **Breaking:** the kept count of the backup policy counts per database and content. A backup is deleted only when that many newer ones hold the same or more, with at least as many tables. A backup without a table, while the database has some, is the problem `backup.empty` and deletes nothing. A stored policy covers the whole database, also one of an earlier version, unless it is stored with the new `schema`.
- **Breaking:** `pg_basebackup` asks for a fast checkpoint, so the copy starts at once. The spread checkpoint waited for minutes, 97 seconds for 49 MB in a trial. The answer says what the fast one means for a busy server; `checkpoint: spread` brings the gentle one back.
- **Breaking:** `pg_settings` without `pattern` lists the settings that differ from their default, with that default. `pattern: "%"` lists every one.
- **Breaking:** `pg_doctor` lists only the settings of OwnPG that are not on their default, and `settings_on_default` counts the others. `ownpg config show` lists every one.
- **Breaking:** the tool list is 68 KB for 86 tools; it was 97 KB for 85. It keeps every argument with its type, its choices, and what is required. The texts of the arguments stay for the everyday tools, `pg_guide` has the others, and the titles and the hints that only repeat a default are left out.
- **Breaking:** in `ownpg-core`, `BackupPolicy` and `PolicySetArgs` have `schema`, `BackupRun` has `holds` and `table_count`, `BackupEntry` has `holds`, `DumpArgs` lost `whole_database`, `DumpFormat` has `Unset`, `GrantArgs` has `columns`, `DoctorReport` has `settings_on_default`, and the default of `Checkpoint` changed.
- When OwnPG ends hard, the `pg_dump`, `pg_dumpall`, `pg_restore`, `pg_basebackup`, and `psql` that it started end with it on Linux. The notice about the cut-off call says what is true: the program was ended too, still runs, with its process id, or went on by itself and has ended since.
- `pg_upgrade` with `operation: verify` names the PostgreSQL programs of OwnPG that are older than the new server, and `run` names `pg_hba.conf` and `pg_ident.conf` among the things to carry over. The move from PostgreSQL 18 to 19 was tried with `pg_upgrade` and with a transfer.
- `pg_activity` names the database of each session in the new column `database`, so the sessions of one database can be told from the others.
- `pg_triage` on a healthy server offers `pg_top_queries`, so a slow page is followed further. On a table that was never analyzed it says so, and offers `pg_analyze`. The cache of a server that has just started, or read little, is no longer called critical.
- A dump or a backup of one schema names the other schemas that hold tables.
- `pg_recovery` with `operation: prepare` says when the WAL archive may end before the target, and offers `SELECT pg_switch_wal()`. Without that, the prepared server stopped at the start. The prompt `restore_after_loss` has the step too, and it copies rows back also into a table with a `GENERATED ALWAYS` identity column.
- A server over stdio that could not start tries again at the next call after a tenth of a second, so the first call after PostgreSQL is back works. It answered with the old fault for a second.
- The skill leads to `pg_guide` for the plans and the rarer tools, names `columns` for a part of the columns, and no longer asks for `pg_doctor` at the start of each job.

### Security

- `pg_upgrade` with `operation: transfer` never hands the stored password to a new server that has not proven who it is. It signs in by SCRAM, which proves both sides, or with a certificate that `sslmode verify-full` checked. A server that asks for the password in clear text or as MD5 gets nothing, and the answer says what to change there.
- A misspelled or unknown `OWNPG_` variable is told by its name, with the nearest right name and never with its value. One about access, such as `OWNPG_MOD` or `OWNPG_READ_ONLY`, is the problem `settings.access_ignored`, told in every new session until it is corrected. It did nothing before, without a word, so a server that was meant to be read-only could write.

### Added

- `pg_grant` has `columns` for rights on single columns of a table, for grant and revoke. `pg_privileges` shows them as `SELECT (id, name)`, for a role and for an object. A revoke on the whole table names the column rights that PostgreSQL takes with it, and its undo gives them back when they were all there was. A revoke that changes nothing, because a right on the whole table is left, says so.
- `pg_guide` reads the full guide of a tool, the plan of a whole job such as `restore_after_loss`, or the agent skill, by its name. It works in every client, also in one that reads no resources and fetches no prompts.
- The plan of a whole job is also the resource `ownpg://prompts/NAME` and `GET /v1/prompts/NAME`.
- Settings files keep themselves up to date. The first start of a new version removes a key that is gone, gives a renamed key its new name, removes a value that only wrote down an earlier default, and takes a tool that is gone out of the lists of `callers.json`. Every other line and comment stays, a setting about access is never removed or widened, the old file is kept for 30 days, and the next answer and `ownpg doctor` say what changed and why.
- An RSA key of 2048 to 4096 bits signs in through the built-in SSH client, with or without a passphrase, also on Windows. The program `ssh` is needed only for another size.
- `pg_backup_list`, `pg_backup_run`, and the reminder of a due backup know what a backup holds: the database, the schema or the whole database, and the number of tables.

### Fixed

- `pg_recovery` finds a base backup from every database, and its status no longer promises a point in time without a base backup or an archived WAL file.
- A backup that was just taken with `pg_basebackup` or `pg_dump` ends the reminder of a due backup in the same answer.
- A wrong argument is named with every argument the tool takes, also `database`, `schema`, and `run_once_key`, and a value of the wrong type names its argument.
- `pg_backend` with `cancel` on a session that runs no statement says that nothing was stopped, and offers to end the session when it holds a transaction open. It said that the statement was rolled back.
- `pg_update` with `returning_old_new` says that the old values are in the answer. It said that they are gone.
- The remedy for a role that still owns objects names `set_owner`, `pg_grant`, and a migration file with `REASSIGN OWNED`, not a `cascade` that `pg_role` does not have. A statement that no tool takes is led to a migration file.
- The remedies for a damaged `callers.json`, for bearer mode without a token file, for a value sent to an identity column, and for a message that masking withholds name a way that works.
- A connection error of a foreign server names its cause, such as a wrong password. A state file that cannot be written names the reason too.
- The message about a damaged `masking.json` names the file once, and says that reads are refused while no rules were read.
- `pg_upgrade` with `operation: verify` no longer says that a move is complete on a server that nothing was moved to.
- `pg_database` says that open sessions stay connected when `allow_connections` is turned off, and `pg_database` and `pg_schema` no longer offer a grant to a role that nobody named.
- Reads no longer fill `pg_stat_statements` with one entry per cursor name.
- The tests of the command line run in a home of their own. Two of them wrote start faults into the real data folder.

## [6.0.0] - 2026-12-23

The first start of this version removes the audit logs that are older than 7 days. Copy them first, or set `audit_keep_days` to 366, when you need them. OwnPG also no longer limits requests over HTTP, a call that changes data runs while the audit log cannot be written, and the example `docker-compose.yml` moves to PostgreSQL 19 on a new volume. [UPGRADING.md](https://github.com/devops-infinity/ownpg/blob/main/UPGRADING.md) has every step from 5.0.0.

### Security

- russh 0.67.1 for the connection through `--ssh`: a bastion that changes its host key in the middle of a connection is refused, and one that opens channels on its own can no longer fill the memory of OwnPG. The releases before it carry the advisories GHSA-2g9f-8rqf-xc75 and GHSA-m769-ww2m-fh88.

### Added

- PostgreSQL 19 is supported, and the live tests pass on every version from 14 to 19.
- Statements that are new in PostgreSQL 19 are read and classified: `REPACK`, `WAIT FOR LSN`, `CHECKPOINT` with options, `ON CONFLICT DO SELECT`, `IGNORE NULLS` and `RESPECT NULLS`, a setting set to `NULL`, `COPY` with `FORMAT json`, publications of all sequences or with `EXCEPT`, and subscriptions through a foreign server. They run in `pg_run_query`, `pg_run_write`, migration files, and plain dumps.
- For PostgreSQL 19, `pg_vacuum` has `operation: repack` with `index` and `concurrently`, `pg_insert` has `on_conflict: select`, `pg_copy` has `format: json` for rows out, `pg_explain` has `io`, `pg_publication` has `for_all_sequences`, `except_tables`, and `set_all`, and `pg_subscription` has `server`, `refresh_sequences`, `retain_dead_tuples`, `max_retention_duration`, and `wal_receiver_timeout`. `pg_vacuum_needs` shows the autovacuum score, `pg_wal` the bytes of full page images, and `pg_replication_slot` why a slot was not synchronized.
- `pg_upgrade` with `operation: plan` names what PostgreSQL 19 no longer takes: `btree_gist` indexes over `inet` and `cidr`, the encoding `MULE_INTERNAL`, and line breaks in names.
- A warning that PostgreSQL gives at the sign-in is a problem `login.warned`: a password that ends soon, one stored as MD5, or a changed collation version.
- `pg_doctor` and `ownpg doctor` name each PostgreSQL program that is older than the server, and a dump that fails for that reason says which programs to install.
- Locks that last beyond a call: `pg_advisory_lock` and its relatives run through `pg_run_write`. A lock stays with its caller, over stdio and over HTTP, until it is released, the MCP session ends, or the server stops. `notes` names it with the statement that releases it, and `pg_locks` and `pg_triage` show it to its caller.
- `pg_read_file`, `pg_read_binary_file`, `pg_stat_file`, `pg_ls_dir`, the `pg_ls_*dir` functions, and `pg_file_read`, `pg_file_length`, and `pg_logdir_ls` of `adminpack` run in every mode that reads. PostgreSQL decides whether the role may use them. Masking rules do not cover a server file.
- OwnPG tells what fails, was damaged, was lost, or was cut off in OwnPG itself. Each problem has a code, a level, its effect, the first and last time, a count, the version, who can fix it, and the remedy. The next answer holds it in `notes` and `problems`, the `instructions` of `initialize` name the open ones, clients with an `initialize` session get it at once as `notifications/message`, and `/healthz/ready`, `pg_doctor`, and `ownpg doctor` (also with `--format json`) list it. The record lasts 7 days and over a restart.
- `ownpg serve` over stdio always answers its client. With a wrong setting or flag, a damaged file, a missing password, or a database that does not answer, the instructions and every tool name the fault and the fix, and the next call works once it is gone, without a restart.
- A running server says when another version was installed in its place, and that a reconnect loads it.
- A lock over HTTP whose caller sent no call for 15 minutes is a problem for the operator, with its age and the statement that releases it.
- `pg_migration_status` says when `ownpg_migrations` has the form of an earlier release and this server only reads.
- An edit of `callers.json` and of the bearer token file counts at the next request, without a restart. A removed token stops at once.
- ECDSA keys sign in through the built-in SSH client, and an RSA key goes through the `ssh` program of the system on its own. Both were refused before.

### Changed

- **Breaking:** audit logs are removed after 7 days, not 366. The logs that are there now count too, so the older ones go at the first start. An open file is closed once its first line is a day old, and old files also go while the server runs and on a full disk. `audit_keep_days` and `audit_keep_file_count` count as before.
- **Breaking:** `docker-compose.yml` runs PostgreSQL 19.0 on the volume `ownpg-postgres-19-data`. The rows of PostgreSQL 18 go over in a dump; [UPGRADING.md](https://github.com/devops-infinity/ownpg/blob/main/UPGRADING.md#the-database-of-docker-composeyml) has the steps.
- **Breaking:** `scripts/install.sh` runs the gate only with `-- --gate`. `--check`, `--dry-run`, `--keep-brew`, and `--skip-setup` are new.
- **Breaking:** while the audit log cannot be written, every tool keeps working, and each answer that changed something says that the change was not recorded, and why. The tools that change something were refused before; `audit_on_failure = "refuse-writes"` brings that back. The gap line in the log also counts the missing changes, in `dropped_changes`.
- **Breaking:** a masking rules file that is deleted or cannot be read leaves the last good rules in force. Write an empty list to clear them.
- **Breaking:** `ownpg serve` over stdio no longer exits at a fault of its start once a client has sent a request. It still exits with the same code in a terminal and when stdin closes first.
- **Breaking:** `wal_bytes` of `pg_capacity` is null, with the reason in `wal_unread`, when the role may not read the WAL folder. It was 0 before.
- **Breaking:** a `masking.json` with an unknown field counts as damaged, so no value is shown until it is correct. A misspelled `columns` meant "no rules" before.
- **Breaking:** in `ownpg-core`, `stdio::serve` takes a `StdioFront`, `Server` keeps a `NoticeBoard`, which `Metrics::start`, `JwksClient::new`, `Authenticator::build`, `Policy::load`, `RunOnce::for_settings`, and `doctor_report` take or show. `Principal` has `session`, `audit::Entry` has `is_change`, `ToolOutput` and `FailureParts` have `remarks`, `Error` has `StartFailed`, `Counters::begin` returns a guard in place of `end`, `Context` holds the rules files, `Authenticator::Bearer` holds a `TokenList`, `Limiter::new` takes a `NonZeroU32`, `Gatekeeper` has `failed_sign_ins` in place of `limiter`, `HttpSettings` and `HttpEntry` lost `rate_limit_per_minute`, `DEFAULT_AUDIT_KEEP_DAYS` is 7, `program_report` takes the major version of the server, `HostProgram` has `note`, `VacuumNeed` has `autovacuum_score`, and the arguments and enums of the tools with new options have the new fields and values.
- `scripts/install.sh` installs OwnPG on the machine it runs on with nothing to set. It detects the system, the CPU, and the C library, builds this checkout, and without Rust, a C compiler, or libclang installs the released file after a check of its signature and checksum. The new program must start before it replaces the old one, and the old one comes back when it does not.
- `scripts/install.sh` also installs the agent skill, the shell completions, and the manual page. The completions and the manual page moved to the folders where bash, zsh, fish, and `man` look for them.
- `scripts/install.sh` names each server that still runs the old program, with its process id, version, transport, and start time, and says how it loads the new one. It stops none.
- `scripts/setup.sh` no longer fails on a machine where `ownpg` is not installed yet.
- The tables `ownpg_migrations` and `ownpg_approvals` of an earlier release get their new columns at the start of a server that may write.
- A damaged `backup-policy.json` is moved aside under a dated name, and a damaged `alerts.json` no longer fails `pg_alerts`.
- The output schema of every tool names `notes`, `problems`, and `nextCalls`.
- The agent skill has a part on problems of OwnPG itself, and it asks the user only where the server asks for a confirmation.

### Removed

- **Breaking:** the limit of requests per minute over HTTP, with `OWNPG_RATE_LIMIT_PER_MINUTE` and the profile key `rate_limit_per_minute`. A server that still has one of them starts, and the log and `ownpg doctor` say that it does nothing. Failed sign-ins stay limited per address.
- The start-up warning about `audit_on_failure = continue`, which is the default now.
- The Dependabot configuration of this repository.

### Fixed

- `pg_subscription` works on PostgreSQL 19, where a column of `pg_stat_subscription_stats` has another name.
- `pg_replication` no longer lists the tables that a publication of PostgreSQL 19 leaves out as published.
- `pg_restore` into a new database works on PostgreSQL 14 for a role that is no superuser. It failed at the schema `public`, which belongs to the superuser there.
- On PostgreSQL 14, an extension that is not installed on the host is answered with the way to see what is there.
- A `CLUSTER` statement without a table runs outside a transaction, as PostgreSQL asks.
- An advisory lock or a setting that a trigger of an UPDATE or a DELETE left on a shared connection is cleaned up at once.
- A panic in a tool is answered. The client waited forever for that call before.
- An answer says what it hid before: a used-up approval or an invalid index after a failed migration, a half filled database after a failed `pg_upgrade transfer`, the slot of a failed subscription, the empty schema of a failed copy, approvals past the newest 200, and backup entries that could not be read.
- A backup policy that cannot be read no longer counts as "no policy".
- `pg_upgrade prepare` no longer writes over a `pg_ident.conf` that it could not read.
- A `run_once_key` file stays in place when its key file cannot be read for a moment.
- An SSH key file with a passphrase opens in the built-in SSH client. `ownpg config set-ssh-passphrase` stored the passphrase before, and every encrypted key was still refused with "The key is encrypted".
- The hidden `.head` file of an audit log goes together with the log. It stayed behind forever before.

## [5.0.0] - 2026-12-23

An entry without `--mode` can now change data: a plain `ownpg serve --database NAME` runs read-write with every tool. Add `--mode read-only` to each entry that must only read. [UPGRADING.md](https://github.com/devops-infinity/ownpg/blob/main/UPGRADING.md) has the rest of the way from 4.0.0.

### Added

- `pg_database`: list, create, copy, rename, change, and drop the databases of the server. The sessions that block a copy, a rename, or a drop are named, with the call that ends each one.
- `pg_schema`: list, create, rename, give to another owner, and drop schemas, also inside a transaction.
- `pg_configure`: set or reset a parameter for the server (ALTER SYSTEM with a reload), a database, a role, or an open transaction. The answer shows the old value, the new one, and whether a restart is needed.
- `pg_migration_create` starts the next migration file, with an undo file when you want one, and `pg_migration_undo` undoes the last migration or goes back to a version.
- `pg_subscription` and `pg_replication_slot`: follow the publications of another server, see the state of each table, and manage the slots and the WAL they hold back.
- `pg_foreign_server`, `pg_user_mapping`, and `pg_foreign_table`: read and write the tables of another server, also with IMPORT FOREIGN SCHEMA.
- `pg_tablespace` and `pg_statistics`: tablespaces and extended statistics, from list to drop.
- `pg_copy_objects`: copy tables or a schema into another database of the server and compare the row counts.
- `pg_recovery`: see the WAL archive and the base backups, name a restore point, and prepare a new data folder that recovers to a time, a name, or a position.
- `pg_upgrade`: move the server to a new major version, by `pg_upgrade` or by dump and restore, with checks before and after.
- `pg_dump` takes `whole_database`, and `pg_restore` takes `new_database`, `schemas`, `from_database`, and plain SQL dumps.
- Six prompts that hold a whole job with its typed calls: `start_project_database`, `change_schema_safely`, `restore_after_loss`, `tune_slow_database`, `move_to_new_version`, and `retire_database`.
- `pg_triage` with `focus: lifecycle`: support of the major version, migration history, settings that do not fit, extensions behind the host, and, only with a stored policy, a backup that is due.
- The resource `ownpg://tools/{name}`: the full guide of one tool.
- `pg_trigger` enables and disables an event trigger.
- The arguments `database` and `schema` on most tools: a call works in another database or schema of the same server. Connections to another database are opened on demand, shared, capped at eight databases, and closed after two minutes without work.
- Every tool that changes something answers with `check`, `undo`, and `nextCalls`: a check of their own that it happened, the call that takes it back, and useful next calls.
- The error codes `privilege.missing`, with the exact privilege and the statement an administrator runs, and `object.busy`, with the sessions that block a call.
- `SET LOCAL` inside a transaction handle, with `pg_run_write` or `pg_configure`, and in a migration file.
- `notes` in the answer of a read, a write, and `pg_copy` out: which columns a masking rule changed and why, and which column now holds a copy of a masked value.
- `ownpg serve --database NAME` starts for a database that does not exist yet. A call answers `database.not_created` with the `pg_database` call that makes it, and the next call works without a restart.
- `run_once_key` values count after a restart and for a second server on the same data directory. The data directory keeps the caller, the tool, the key, a keyed fingerprint, the state, and the time, never an argument or an answer. The error code `run_once.answered` says that the call ran before.
- `pg_index` takes `timeout_seconds`, 600 by default, and a concurrent build that stops names the invalid index with the calls that rebuild or drop it. `pg_backup_run` and `pg_restore_rehearsal` take `timeout_seconds` in place of a fixed hour.
- `pg_run_write` runs `COMMIT PREPARED` and `ROLLBACK PREPARED`. `pg_database` with `operation: alter` and only a name records a changed collation version.
- `pg_triage` names unused replication slots that hold WAL back, and databases that a cut-off restore rehearsal left.
- `pg_recovery` writes the matching restore command for an archive of `.gz`, `.lz4`, or `.zst` files.
- `pg_upgrade` names the subscriptions in `plan`, and in `verify` each one that is switched off, with the call that enables it.
- The answers of `pg_migration_status` and `pg_migration_drift` carry `nextCalls` for changed, missing, and drifted schemas, and `pg_migration_plan` shows the `problem` of a file that cannot run.

### Changed

- **Breaking:** the default mode is `read-write`, and every tool group that the mode allows loads on its own. An entry without `--mode` can now change data; add `--mode read-only` to keep it reading. `--tools` names the groups to load when you want fewer.
- A tool asks for a confirmation only when it drops or destroys something, when nobody can see before what it does, when it switches row level security off or no longer forces it on the owner, or when it changes the masking rules. These run at once now, and a note in the answer says what they mean: making a function, `pg_privileges` with `apply_template`, `pg_vacuum` with `full`, a publication for all tables or with other tables, detaching a partition, `set_unlogged`, and `pg_restore_rehearsal`. A tool that never asks accepts `confirm: true` and ignores it.
- `pg_migration_apply` and `pg_migration_undo` ask only when a file drops or destroys something, or holds a DO block or a CALL, and the dry run says which. `pg_backup_run` asks only when the policy makes it delete older backups, and names them.
- A DO block or a CALL inside an open transaction handle runs without a confirmation, because it can be rolled back.
- `NOTIFY`, `LISTEN`, `UNLISTEN`, and `pg_notify` run through `pg_run_write`, and `pg_sleep` runs in every statement. No tool hands out what arrives on a channel, and the statement time limit holds.
- **Breaking:** `tools/list` and `GET /v1/tools` hold a short text per tool, every argument, and no output schema. In read-write mode the list went from 303 KB to 96 KB. The full guide of a tool, with its output schema, is `GET /v1/tools/{name}` or the resource `ownpg://tools/{name}`.
- **Breaking:** the follow-up calls of `pg_triage` are under `nextCalls`, as in every other answer, and no longer under `next_calls`.
- **Breaking:** the server instructions no longer list the tools and the features of the server version. `pg_doctor` reports the features.
- `pg_extension` refuses no extension by name, and `pg_routine` takes every language the database has. PostgreSQL decides what the role may use, and the answer says what an extension that reaches outside the database can do.
- The remedy of `sql.failed` names the next step for common errors, and an object that cannot be dropped lists what depends on it. The remedy of `argument.invalid` says what the argument is for.
- **Breaking:** without `--schema`, every schema the database role can reach is open, and `public` is only the default. With `--schema` set, that schema stays the limit, now in every database.
- **Breaking:** the dump and backup tools have an output folder without `--output-dir`: one per server and database under `output` in the data directory, with owner-only access.
- A host tool whose PostgreSQL program is missing loads, and its call says what is missing and what works in its place.
- **Breaking:** `pg_dump`, `pg_dumpall_globals`, `pg_basebackup`, and `pg_backup_run` run while masking rules exist. The file holds the real values, and `notes` in the answer says so.
- **Breaking:** a DO block runs through `pg_run_write`. A setting it changes does not stay on the connection, and its error text is withheld while masking rules exist.
- A migration file may hold every statement the access mode and the token allow, such as INSERT, UPDATE, DELETE, DROP, and DO. Statements that cannot run in a transaction run from a file of their own, and `ownpg_migrations` records it in the new column `in_transaction`, which OwnPG adds on its next apply.
- **Breaking:** a file named `VERSION.down.sql` in a migration directory is the way back of `VERSION` and no version of its own.
- `pg_migration_apply` and `pg_migration_undo` give a statement up to an hour, or `timeout_seconds`, in place of the 30 seconds of a normal call.
- The key of an unknown SSH host on a local address is recorded on first use. A changed key is refused as before, and a public host still needs `--ssh-trust-new-host`.
- An OAuth issuer and a key server on a local address may use plain HTTP.
- `pg_backup_list` speaks about an old backup only when a backup policy is stored. OwnPG takes no backup by itself, and no tool asks for one first.
- The `ownpg_approvals` table is protected by name in every schema.
- **Breaking:** statements that use a masked column run again: filters, joins, sorting, grouping, DISTINCT, aliases, expressions, CTEs, sub-selects, views, routines, writes, and definitions. The value is followed instead, and each output that holds it, or is computed from it, comes back masked under any name. A column whose source cannot be found is masked, and `notes` says so. A client that matched on `statement.refused` for such a statement gets an answer now.
- **Breaking:** a write may copy a masked value into another column. `notes` names the column, and later reads show it until a rule covers it.
- A masked read can be paged with its cursor, `pg_copy` out masks inside the COPY, and `returning_old_new` masks the covered fields of the row images.
- `pg_stat_activity`, `pg_stat_statements`, `pg_prepared_statements`, `pg_cursors`, and the `pg_stats` family can be read while masking rules exist. Their statement text shows each value as `?`, and their sample values are masked.
- **Breaking:** `allow_masking_changes` is on by default, so `pg_masking_rules_set` loads in the write modes. Set it to off to lock the rules. The audit log records the columns and the strategies of each change.
- **Breaking:** `query_to_xml` and its family, `ts_stat`, `ts_rewrite`, `crosstab`, `connectby`, `xpath_table`, and the peek functions of a logical replication slot run in every mode that reads. The `dblink` functions and `pg_logical_slot_get_changes` run in the write modes. SQL given to them as a literal is held to the served schema and the refused functions, as a direct statement is.
- A migration file may name another schema in `GRANT`, `COMMENT`, `CREATE TYPE`, `CREATE TRIGGER`, and `CREATE EXTENSION`, and a write mode may write to a system catalog and to `pg_settings`. The privileges of the database role decide.
- **Breaking:** `pg_explain` with `analyze: true` measures a statement that writes and rolls it back, where the mode and the token allow the write. It asks for no confirmation. Options of EXPLAIN inside `sql` are read and used.
- **Breaking:** `/v1` and `/metrics` accept any `Host` and `Origin` unless `OWNPG_ALLOWED_HOSTS` or `OWNPG_ALLOWED_ORIGINS` is set.
- `/mcp` accepts a local address or a local name in `Host` and `Origin` with nothing set, and the CORS answer covers local origins. A public host name still needs the public URL or the list.
- A `DELETE` or `UPDATE` whose filter names no column runs without a confirmation. One without a filter, or with a constant one, still asks.
- **Breaking:** `ownpg skill install` always replaces the copy that is there, also an edited one and one of a newer build, and keeps no copy of the old text. The startup install of an older build still keeps a newer copy, also an edited one.
- A linked skill folder or file is written through, the link stays, and the output names the real path.
- **Breaking:** the `ownpg-core` API changed. `SkillInstallOptions` has no `should_replace`, and `SkillCopy::Link` is gone. `ResultSet` and `CopyOutResult` have `notes`. `Classification` has no `named_schemas`. `Gatekeeper` holds the resolved host and origin lists, and `allowlist::refusal` takes them. `Engine::cursor_statement` is new. `Engine` is a view with shared connections, `Context` holds `databases`, `Route` has `brief`, `FailureParts` has `guide`, `Server::tools` returns the short list, `ToolSpec` has `place`, `SchemaScope` and `QualifiedName::parse` take a `Reach`, and `ConnectionSettings` has `password_file`. `ToolSpec` has no `deprecated` and no `description`, `Deprecation` and `ProfileFile::example` are gone, `Settings::profile` names its source, and `Settings` has `patroni`.
- `ownpg config show` prints `keychain_scope`, `patroni.url`, and `patroni.token` (only as `set`), and says that `strict_role` is on with `--http`. `ownpg man` lists `OWNPG_PATRONI_URL` and `OWNPG_PATRONI_TOKEN`.
- **Breaking:** `docker-compose.yml` connects as `app_owner` and runs read-write; it was `app_reader`, read-only. `OWNPG_PUBLIC_URL` defaults to `http://127.0.0.1:8765/mcp`, and the lists of hosts and origins are empty, so nothing has to be set for a client on the same machine.
- The dependencies moved to their newest releases, among them rmcp 3.17.0, tokio 1.55.0, russh 0.66.2, and ssh-key 0.7.1, which was a release candidate before.
- **Breaking:** the fingerprint of a schema is built from names, types, and definitions, and starts with its form and the major version of PostgreSQL. `pg_migration_drift` cannot compare one that 4.0.0 recorded; it says so in `note`, and the next migration records the new form.
- **Breaking:** `Error::HandleState` in `ownpg-core` has the field `trouble`, `Engine::details` and the counting functions of `Engine` are no longer async, and `Engine::cancel_running_statements` is `Engine::stop_every_call`.
- The `ownpg_approvals` table no longer stops a restore: an archive comes back without it, and a new database made from a plain SQL dump loses it before the answer.
- **Breaking:** a refusal under `/v1` and `/metrics` is an RFC 9457 problem body also for a missing or wrong token, a missing scope, and the rate limit, with the codes `token.missing`, `token.invalid`, `token.unchecked`, and `rate.limited`. A body that is too large answers 413, and one that is not `application/json` answers 415.
- **Breaking:** `GET /v1/openapi.json` describes what the server sends: the answer with `content`, `structuredContent`, and `isError`, every status, and only the tools the caller may call.
- **Breaking:** a `run_once_key` that is not text is refused with `argument.invalid`; it was ignored before.
- A bad line in a bearer token file, a name taken twice, and an open file mode no longer stop the server. The log names the line and never the token. A name of no tool in `callers.json` grants nothing and is named in the log.
- `/healthz/ready` stays 200 while every pooled connection is busy, and the text says so.
- An approval that is not used yet can be taken back with `decision: denied`, also by the one who asked.
- **Breaking:** in `ownpg-core`, `Engine::copy_in` takes a timeout, `Engine::is_alive` is `Engine::readiness`, `RunOnce` claims with a time in seconds and keeps a journal, `stdio::LineCapReader` is gone, `Context` has `policy`, `Statement` has `is_within`, and `recovery::suggestions` takes what the caller may call.

### Removed

- **Breaking:** the tool `pg_explain_write`. Use `pg_explain` with `analyze: true`. Write-only mode has no explain tool, as in 3.0.0.
- **Breaking:** the flag `--force` of `ownpg skill install`. The install replaces the copy without it.
- **Breaking:** the error code `skill.refused`.

### Fixed

- The guide of `pg_list_objects` names the value `summary` of `detail_level`; it called it `wants_summary` before, which no call accepts.
- The entry in the MCP Registry starts the server. Its command lacked `serve` and stopped with a usage error.
- The README gives every step to start `docker-compose.yml` from nothing: the secret files with their owner and mode, the role, and its rights. It says that the image holds no PostgreSQL client programs.
- `otel_endpoint` in the `http` table of a profile also receives the tracing spans; only the metrics went there before.
- `ownpg config show` names `OWNPG_PROFILE` as the source of a profile that it picked; it always said flag before.
- The prompt `start_project_database` gives the role of the application its rights on the tables of the first migration.
- Over stdio, a long statement no longer holds up the other calls. A read, a write, or a transaction that finds the connection busy works on another one, and `pg_locks`, `pg_activity`, and `pg_backend` answer while the statement runs. A long statement or a slow connection in another database holds up only the calls that go there.
- Over HTTP, a read of one caller no longer makes the cursor of another caller unknown, and a slow page no longer blocks the pool.
- A cancelled call cleans up after itself: its transaction is rolled back, and a database, a slot, or an approval it had taken is given back. A cancel also stops the programs behind `pg_backup_run`, `pg_backup_check`, `pg_restore_rehearsal`, and the copy steps.
- The transaction a tool opens for its own change is no longer offered to other calls, and each state of a handle has its own remedy and its own next calls.
- A database whose name holds `=` is no longer read as a connection string by `pg_dump`, `pg_restore`, `psql`, and `pg_dumpall`. The password file for these programs names the host and the port it is for.
- A line that is not UTF-8 no longer ends a dump.
- A dump of the schema `public` alone goes into a new database; it stopped with "schema public already exists" before.
- Hashing, counting, and removing large backup files no longer holds up other calls.
- A migration directory with more than 500 files lost the newest ones. Every file is read now, and only the list of `pg_migration_status` is cut, old applied versions first.
- `pg_migration_drift` no longer reports a drift after an index was built again or the approvals table was made.
- `pg_migration_apply` of a version that is applied already with the same checksum runs nothing and says so. A file that stopped outside a transaction gets the calls that lead on.
- `pg_database` with `operation: drop` names the subscriptions and the active slots that block it, and the `retire_database` prompt drops them while the database still accepts connections.
- The `table` argument of `pg_triage` runs the check of that table; it did nothing before. Its next calls start with the worst check and stay in the database of the call.
- `pg_role` with `set_config` takes a value with a unit, such as `8MB`, and a list for `search_path`.
- `pg_vacuum` and `pg_analyze` no longer count a table that PostgreSQL skipped because the role may not maintain it.
- `pg_restore_rehearsal` works for a dump of a whole database, also with publications and extensions.
- `pg_upgrade_check` shows the last lines of `pg_upgrade` when it fails, and works from a data directory with a long path.
- The tests of the release scripts no longer read the release settings of the caller, so the tag push of a release with `OWNPG_ALLOW_PARTIAL=1` passes the gate.
- The check of a plain SQL dump follows the text as `psql` reads it, so no line can hide a `psql` command: a `COPY` counts only as a statement of its own, and text over two lines, dollar quotes after a number, and what stands behind `\unrestrict` are read the same way.
- A password in an address or under the name of a secret parameter no longer shows in `pg_configure`, and passwords with quotes, backslashes, question marks, or dollar quotes are hidden in every answer, also in a migration file that makes a role.
- `pg_configure` says that a setting is written when only its reload fails, names both missing privileges at once, and names the line to delete when PostgreSQL does not start with the new value.
- Temporary files with passwords or dumps are removed after a crash, and a killed dump no longer blocks its file name for a day.
- A second signal also ends the last teardown.
- `timeout_seconds` holds for the `COPY` rows of a migration file, and a migration that stopped halfway keeps its `run_once_key`.
- The audit log names every statement and relation of a change, and the version and checksum of a migration that failed.
- `nextCalls` names no tool that the caller policy or the mode keeps from the caller, stays in the database and schema of the call, and fits the error: a type mismatch or a syntax error no longer points at the object list. A lost commit offers the query for the state of its transaction.
- Printed shell commands quote folders with spaces.
- `pg_upgrade transfer` can be sent again after a failure, also for the database `postgres`.
- The owner of a foreign server can change the login of another role.
- A drop of a subscription with `keep_slot: true` happens as a whole or not at all, and its undo call uses the slot that still stands. The slot of a subscription with an unknown outcome is removed only when the subscription is not there.
- `pg_recovery` checks `target_timeline` before it copies anything, and names the folder of the tablespaces it made.
- A function in a plain `SELECT` no longer leaves a setting or a session lock on the connection.
- One request over 16 MB on stdin fails alone and no longer ends the server.
- The features of the server version follow a major upgrade in place, without a restart of OwnPG.
- `pg_approval` alters its table only when a column is missing, `list` creates no table, and the text for the second person fits stdio.
- A backup reminder counts only dumps and base backups, and a damaged policy file is named. A damaged `masking.json` names the tool that writes it anew, and dumps run with a note.
- `pg_migration_undo` finds the undo file of a version whose own file is gone, and a file over 10 MiB is named with its size.
- A restore whose connection broke in the last moment reports `commit.outcome_unknown`, and a `pg_upgrade` that was stopped at its limit names the server that still runs.
- A dry run no longer uses up its `run_once_key`, and a dry run of `pg_cluster_action` needs no `confirm`.
- A panic is written to the log, and the task that ends expired handles starts again after one.

## [4.0.0] - 2026-12-22

### Added

- `ownpg skill install` and the startup install also cover Command Code: `--to commandcode` writes `~/.commandcode/skills`.
- `ownpg skill auto-install on`, `off`, and `status` set and show the switch for the startup install. `status --format json` prints it as JSON and names what decides it.
- `.ownpg-skill-build` beside the skill folder records the version that wrote the skill and the SHA-256 of its text. An older build keeps a copy that a newer build wrote and says so.
- `ownpg doctor` reports the skill switch and each installed copy: current, missing, differs, newer, or link.
- The error code `skill.refused`.
- The error codes `run_once.full`, for a call that did not run because the server holds 4,096 `run_once_key` values, and `source.refused`, for a REST request whose `Host` or `Origin` is not accepted.
- `pg_privileges` takes `confirm: true`, which `apply_template` asked for and could not accept.
- The audit log records the version and checksum of an applied migration, the approval that was requested or decided, the masked columns, and the cluster action.
- `--color auto|always|never` on every command. It also rules the help and the usage errors, and `NO_COLOR`, `CLICOLOR_FORCE`, and `TERM=dumb` are honored.
- `ownpg version --format json`.
- Help pages with examples, options in named groups, commands grouped by task, and one line per option with `-h`. The manual page has an EXAMPLES section.
- `ownpg audit export --out` says how many records it wrote, and an export with no match says so on stderr.
- `pg_explain_write` measures a statement that changes data and rolls it back. It needs the write scope and `confirm: true`.
- The settings `allow_masking_changes` and `require_migration_approval`, both off by default. The second one makes an approval a condition for `pg_migration_apply`.

### Changed

- **Breaking:** the text output of every command has a new shape: a report with sections, numbered problems, and a result line, aligned settings, and one form for a change. JSON output keeps its shape, and exit codes and streams stay as they were, except that `ownpg audit verify` exits 2 for a file it cannot open. A script that read the text of `doctor`, `config show`, `config path`, `version`, or `update` moves to `--format json`, and one that read `health` or `skill install` moves to the exit code.
- **Breaking:** an error on stderr reads `error:`, `cause:`, `tried:`, `fix:`, `code:`. The labels `caused by:` and `try:` are gone, and a usage error has the same shape and a code. A script that matched a label reads the `code:` line or the exit code.
- **Breaking:** `ownpg version` prints a record. Read `ownpg version --format json`, or `ownpg --version`, which still prints one line.
- **Breaking:** `pg_masking_rules` only reads the rules, takes no argument, and loads in every mode. `pg_masking_rules_set` replaces them and loads only when the operator sets `allow_masking_changes`. Without that setting, edit `masking.json` in the data directory.
- **Breaking:** masking is an allow-list. A masked column may only be a plain output column of the outermost SELECT or RETURNING, under its own name. It is refused in expressions, conditions, joins, sorting, grouping, DISTINCT, aliases, INSERT sources, routines, and definitions, also when the name stays the same, and in a migration file. The filter of an UPDATE or DELETE may compare it with a literal by `=`. `ON CONFLICT` may name it in a plain list of columns, with DO NOTHING or a DO UPDATE that neither tests it nor copies it to another column. Rewrite other statements to select the column under its own name and to filter on a column no rule covers.
- **Breaking:** an approval for a migration is bound to the checksum of its file. `pg_approval` takes `checksum`, and `pg_migration_apply` refuses an approval that names no checksum or another one. Request a pending approval again.
- **Breaking:** `pg_explain` with `analyze: true` refuses a statement that writes, in every mode. Use `pg_explain_write`.
- **Breaking:** the caller policy in `callers.json` also rules the MCP resources, prompts, completions, and subscriptions, and they count against its budget. A caller with a `tools` list needs the tools behind them: `pg_list_objects` for the schema resource, `pg_describe` for a table, and the tools each prompt works with.
- **Breaking:** `ownpg skill install` with a named target refuses to replace different content, and says whether a newer build wrote it. Pass `--force` to replace it.
- **Breaking:** `ownpg skill install --to auto` and the startup install write only for a tool whose own folder exists. With none, nothing is written, and `~/.claude` is no longer created. Name the tool, as in `--to claude`, to create its folder.
- **Breaking:** `OWNPG_SKILL_AUTO_INSTALL=on` wins over a switch file that says off. Unset the variable to let the file decide.
- **Breaking:** the skill install refuses a symbolic link at the tool folder or its `skills` folder too, not only at the skill's own folder and file. Pass the real path of the skills folder to `--to`.
- **Breaking:** the `ownpg-core` skill API changed. `skill::install` takes `SkillInstallOptions` and returns one `Result` per folder, `SkillTarget::Client` replaces `Claude` and `Agents`, `SkillChange` has the case `KeptNewer`, and `SkillInstall` has new fields. `SkillInstall::describe` is gone: build the text from `file` and `change`.
- **Breaking:** `/v1` and `/metrics` refuse a `Host` or `Origin` outside `OWNPG_ALLOWED_HOSTS` and `OWNPG_ALLOWED_ORIGINS`, as `/mcp` already did. A scraper that uses another host name needs that name in the list.
- **Breaking:** SQL that calls `query_to_xml` and its family, `ts_stat`, `ts_rewrite`, `crosstab`, `connectby`, `xpath_table`, any `dblink` function, or a function that reads a logical replication slot is refused in every mode. `nextval`, `setval`, and functions that change replication, backup, statistics, or cache state count as writes. A call in dot notation, such as `x.pg_sleep`, counts as the same call. Run the refused functions with another client, and use a write mode for the ones that count as writes.
- **Breaking:** `pg_explain` refuses `sql` that carries options of EXPLAIN, such as `(ANALYZE) SELECT 1`. Pass the statement alone, and the options as arguments of the tool.
- **Breaking:** a `pg_restore` that started and ended without a clear answer reports `commit.outcome_unknown` instead of `subprocess.failed`, and its `run_once_key` stays held. Check the database before a retry, and retry with a new key. The message of `commit.outcome_unknown` no longer speaks of a lost connection.
- **Breaking:** a repeat with a finished `run_once_key` needs the scope of the tool and spends the budget of its caller. Grant that scope to a token that repeats a call.
- **Breaking:** a write to a system catalog or to `pg_settings` is refused, and a `GRANT`, `COMMENT`, `CREATE TYPE`, `CREATE TRIGGER`, or `CREATE EXTENSION` that names another schema is refused in a migration file. Run such a statement with another client, or serve that schema.
- **Breaking:** `pg_copy` direction out, and a write statement that ends in a SELECT, need the `ownpg:read` scope. `pg_migration_apply` needs the scope of every statement in the file. Add the scope to the token, such as `ownpg:roles` for a file with a `GRANT`.
- **Breaking:** only `pg_approval` writes the `ownpg_approvals` table. A routine that names it, a rename to it, and a `pg_restore` that would bring it back are refused. Name the other tables in `tables` for such a restore.
- **Breaking:** while masking rules exist, a refused read answers with `statement.refused` instead of `argument.invalid`; `pg_explain` refuses a masked condition without `analyze` too; `pg_stat_activity`, `pg_stat_statements`, `pg_prepared_statements`, `pg_cursors`, and the `pg_stats` family are refused in SQL; a PL/pgSQL body with EXECUTE, `*`, or a row variable is refused; and a server error about a table with a masked column comes back as its SQLSTATE and a fixed text. Match on `statement.refused`, and use `pg_activity`, `pg_top_queries`, or `pg_describe` in place of the refused views.
- **Breaking:** the rest of the `ownpg-core` API changed. `Server::answer` and `Server::answer_to_the_end` replace `call`, `run_once_check`, `run_once_settle`, and `run_once_abandon`. `prompts::list_prompts` and `resources::list_templates` take a filter for the caller's tools. `MaskingSetArgs` replaces `MaskingArgs`. `run_once::Claim` has the cases `OutcomeUnknown` and `Full`. `Settings`, `ProfileEntry`, `ApprovalArgs`, `ApprovalRow`, `ApprovalResult`, `Classification`, `Gatekeeper`, and `PrivilegesArgs` have new fields, so code that builds one has to set them.
- The MCP hints of `pg_delete`, `pg_backend`, and `pg_cluster_action` say that a repeat has a further effect, and those of `pg_privileges` say that it is destructive (`destructiveHint: true`).
- A `DELETE` or `UPDATE` whose WHERE clause names no column needs confirmation.
- The agent skill is now under 5,000 characters.
- `scripts/verify.sh` checks the Markdown files with `~/.claude/scripts/check_banned_words.py` and stops when that script lists no words. Without the script it warns and goes on.
- `scripts/rehearse.sh` reuses a gate pass recorded for the same clean tree.
- `scripts/release.sh` reads the version of a built binary from `ownpg version --format json`.
- `ownpg skill install --dry-run` prints `Would create` or `Would replace`, and the file.
- A startup replacement logs the file, the reason, and how to switch it off.
- `scripts/release.sh` has named steps. `cut`, `resume`, `yank`, and `unyank` run only from a plan: `--dry-run` prints it with an id, and `--approve ID` runs it once.
- `scripts/rehearse.sh` has two steps, `end-to-end` and `artifacts`. The second one builds and tests every file a release sends, and `scripts/release.sh cut` sends only those files, so a target that does not build stops the work before anything is public. On Linux, `OWNPG_ALLOW_PARTIAL=1` leaves out the macOS and Windows ARM64 targets, and `release-platforms.yml` builds them after the release.
- `scripts/release.sh` commits nothing. The version bump of a hotfix branch is made with `prepare` and committed before the gate.
- The development scripts run on a newer kit: a test step that ran nothing fails, a step that publishes without approval is stopped, and `--last` shows the last result of a script.
- The agent skill grants read-only tools only, says what to do when the server is not there, asks before `pg_restore_rehearsal`, and hands the creation and removal of a local database to the `postgres-databases` skill.

### Fixed

- Text from a file or a server can no longer color, move, or reorder the terminal output of `ownpg`: control characters and direction marks are removed before it is printed.
- `ownpg audit verify` on a file that cannot be opened says so, with the code `config.unreadable` and exit code 2. It called the log tampered with before.
- `pg_masking_rules` no longer shows the data directory to a caller over HTTP.
- After `commit.outcome_unknown` a `run_once_key` stays held, so a retry cannot write twice. A call that stops before it answers holds its key too.
- A statement that touches no table with a masked column is no longer limited by masking: a literal that equals the name of a rule, a column with the name of its table, `RETURNING now()`, and a CTE or `UNION ALL` that keeps the names all run.
- A masked value no longer leaves through an error message, a row estimate, a function in dot notation, a `SELECT *` used as a value, a renamed CTE column, or a view and routine from before the rule.
- A caller policy file that cannot be reached stops the server. It started without limits before.
- `pg_approval` reads its answer from the write itself, so a connection that drops after the commit no longer looks like a failure that is safe to repeat.
- A migration that fails no longer uses up its approval.
- `pg_migration_plan` takes the checksum, the statement kinds, and the summary from one read of the file.
- A call that runs as a task honors its `run_once_key`.
- A write cut off by a lost connection, and a cluster action that Patroni never answered, report `commit.outcome_unknown` instead of a plain failure.
- A REST caller that hangs up no longer leaves a write without an audit line or a key that says "still running" for a day. The statement is cancelled, and the call is finished and audited.
- `pg_backup_run` removes only its own dumps. A file such as `ownpg-backup-before-upgrade.dump` no longer counts, which could remove the dump the run had just taken.
- `pg_restore_rehearsal` ignores the operator's `.psqlrc`, and the backup programs never wait for a password prompt.
- `pg_backup_status` and `pg_backup_list` find the newest backup in a directory with more than 200 items.
- `pg_migration_apply` records the schema fingerprint in the same transaction as the migration, so it no longer reports a failure after the migration was committed.
- `pg_trigger` and `pg_policy` can drop a trigger or a policy. The table name was read as a schema outside the served one.
- A call that the caller policy refuses is audited as refused.
- A bad command-line value points at `--help` instead of a tool schema, and `ownpg doctor` and the manual page no longer print internal names.
- A failed release prints the compiler errors first and keeps its logs under `target/release-logs/`.
- `scripts/rehearse.sh` gives the server a home with a `.claude` folder, so the skill install case can pass.
- One skills folder that cannot be written no longer stops the skill install for the other AI tools.
- A failed skill write leaves no staging file, and a replaced copy keeps its file mode.
- The agent skill no longer says that a `pg_delete` retry after a timeout does no harm.

## [3.0.0] - 2026-12-15

### Added

- `pg_backup_run`, `pg_restore_rehearsal`, `pg_cluster_action`, and `pg_masking_rules` set take `dry_run: true`.
- Write tools advertise `run_once_key` under `properties` in their input schema.
- `ownpg serve --help` and the manual page list `OWNPG_SKILL_AUTO_INSTALL`.

### Changed

- **Breaking:** `pg_masking_rules` with `operation: set` is destructive, takes `dry_run: true`, and needs `confirm: true`; an empty column list clears the rules only after the same confirmation.
- **Breaking:** write-only mode does not load `pg_dump`, `pg_dumpall_globals`, `pg_basebackup`, or `pg_backup_run`, and `pg_copy` direction out is refused there.
- **Breaking:** `pg_migration_plan` and `pg_migration_apply` return `statement_kinds` in place of `statement_kind`; plan lists every statement kind, and apply runs a multi-statement file and its registry row in one transaction while refusing a statement that cannot run inside a transaction before anything runs.
- **Breaking:** the `ownpg-core` public API changed: error variants carry a reason and optional file context, and tool argument and result structs gained new fields.
- **Breaking:** `audit_keep_file_count` defaults to 30 closed files per profile, so older closed audit files beyond the cap are removed at startup.
- Dump tools and `pg_upgrade_check` report `readOnlyHint: false`.
- A loopback address or Unix socket logs no TLS warning.
- `confirmation.required` names only the tool as the operation, carries the reason in its own field, and offers `dry_run` only when the tool accepts it.
- Configuration errors name the flag and environment variable that set the value, and schema errors name the field rather than `arguments`.
- The agent skill gives one rule for migrations: versioned files use `pg_migration_apply`, and the DDL tools are for changes without a migration file.

### Fixed

- Masking rules apply to `pg_copy` out and `RETURNING` results from the write tools, and dumps refuse while rules exist.
- `pg_dump`, `pg_dumpall_globals`, and `pg_basebackup` are no longer marked read-only.
- `pg_migration_plan` and `pg_migration_apply` accept files with multiple statements.
- A bad migration file returns a statement error with its file name and no SQL text.
- `pg_count` names the `table` argument when the table is missing.
- `pg_backup_run` and `pg_restore_rehearsal` check their preconditions before asking for confirmation.

## [2.0.1] - 2026-12-15

### Added

- `ownpg sbom` emits CycloneDX 1.7 with tool metadata, license ids for every component, and the dependency graph.
- Releases publish the CycloneDX 1.7 SBOM as `ownpg.cdx.xml`.

### Changed

- Release archives carry `THIRD_PARTY_NOTICES` in place of `THIRD-PARTY.txt`.

### Fixed

- Third-party notices exclude the project's own crates and dev-only dependencies, and each entry names its SPDX id, copyright, source URL, and direct or transitive position.

## [2.0.0] - 2026-12-14

### Added

- `pg_topology` reports the cluster role, standby lag, replication slots, and whether a synchronous failover target exists.
- `pg_backup_list` and `pg_backup_check` list the backups in `output_dir` and prove an archive is readable without restoring it.
- `pg_migration_status` compares versioned .sql files with the applied history in `ownpg_migrations`.
- `GET /metrics/prometheus` serves the process counters in Prometheus text format for a scrape.
- `ownpg skill install --to claude|agents|auto|FOLDER` writes the built agent skill into an AI tool's skills folder, and `serve` installs it at startup unless it is switched off.
- Backup lifecycle: `pg_backup_policy_set`, `pg_backup_status`, `pg_backup_run`, and `pg_restore_rehearsal`, which restores into a scratch database, compares the table count, and drops it.
- Schema lifecycle: `pg_migration_plan`, `pg_migration_apply` with a checksum and fingerprint registry, and `pg_migration_drift`.
- `pg_approval` records a request, a decision, and the list, and a migration can name an approved id.
- `pg_alerts` evaluates the alert rules against the database.
- `pg_masking_rules` reads or sets the column masking rules.
- `pg_sample` samples rows from a table with masking applied.
- `pg_capacity` reports sizes, connections, and the oldest transaction.
- `pg_compliance_report` reports the security-relevant settings and their state.
- `pg_cluster_action` calls the Patroni switchover or failover endpoint with a stated RPO and confirmation.
- `GET /metrics/history` returns the recent counter samples.
- `ownpg audit export` writes the audit lines in a time range.
- `ownpg version` prints the version line, the same as `--version`.

### Changed

- `ownpg update` takes `--format text|json`.
- The installer leaves another installed copy alone when `--dir` or `OWNPG_INSTALL_DIR` is set.
- The installer reads cargo's bin directory from `CARGO_HOME`.
- SSH connect, port forward, and session setup are bounded by `connect_timeout`.
- A malformed SSH config is reported.
- **Breaking:** the migration read tools `pg_migration_status`, `pg_migration_plan`, and `pg_migration_drift` require a token with `ownpg:host` instead of `ownpg:read`.
- **Breaking:** concurrent HTTP connections default to 256 instead of unlimited, and `/healthz/ready` is limited to 600 requests per minute per client instead of unlimited.
- **Breaking:** free-form SQL refuses `DO` bodies; create the routine with `pg_routine` and call it, or send each statement in its own call.
- **Breaking:** `ALTER TABLE ... DISABLE ROW LEVEL SECURITY` and `ALTER TABLE ... NO FORCE ROW LEVEL SECURITY` require confirmation.
- **Breaking:** `pg_grant` refuses `SET` or `ALTER SYSTEM` on a setting whose context is not `user`.
- **Breaking:** a quoted identifier that contains a dot is refused, because it cannot be checked against the served schema.
- **Breaking:** `pg_temp` relations are refused in pooled mode.
- **Breaking:** an approval must be decided by a principal different from the one that requested it.
- **Breaking:** an approval authorizes exactly one apply.
- **Breaking:** a migration directory that group or other users can write is refused.
- **Breaking:** `pg_upgrade_check` refuses a bindir that group or other users can write.
- **Breaking:** a keychain password saved before this release must be stored again when `hostaddr` is set.

### Removed

- **Breaking:** `ownpg update --json`; use `ownpg update --format json`.
- **Breaking:** the MD5 password path in `pg_role`; role creation sends only a SCRAM-SHA-256 verifier, so use a server with `password_encryption = scram-sha-256`.

### Fixed

- Masking masks an aliased column and refuses a masked column used outside a plain projection.
- A stored keychain password and a `.pgpass` entry bind to the address actually dialed.
- Write-only mode refuses `COPY` that returns rows.
- The run-once cache holds at most 4,096 entries.
- The task ledger holds at most 1,024 owned tasks.
- An unknown tool name is refused before the run-once cache is read.
- A migration applies the exact bytes that were hashed.
- The skill staging file is created with mode 0600.
- Server error text is stripped of control characters and escaped.
- A refused libpq setting or an unknown DSN keyword value is never echoed.
- Large-object and WAL functions count as writes.
- Approvals record the requester and the decider.
- The audit records the operation and target for backup, rehearsal, policy, and triage.
- A truncated audit log tail is detected.
- The pooler reports filter to the database this server serves.
- The MCP subscription stores are capped at 1,024 older-client subscriptions, 64 per peer, and 256 sinks.
- A table URI must exist before it is accepted.

### Security

- Bypasses in column masking, credential binding, `COPY` in write-only mode, SQL statement refusal, and file-permission checks are closed.

## [1.0.0] - 2026-12-13

### Added

- `ownpg skill` prints the agent skill that teaches an MCP client the tool choice, the safety rules, and every error remedy.
- `ownpg sbom` prints a CycloneDX bill of materials for the locked dependencies.
- `ownpg update` checks the published release and prints the upgrade command, and never upgrades anything itself.
- A REST view of the tools beside the MCP endpoint: `GET /v1/tools`, `GET /v1/tools/{name}`, `POST /v1/tools/{name}`, `GET /v1/openapi.json`, `GET /v1/capabilities`, and `GET /v1/skill`. A failed call returns an RFC 9457 problem body with the same code and remedy as the MCP surface.
- MCP tasks: the host-program tools and `pg_vacuum` run as tasks that a client starts, polls, and cancels.
- Run-once keys: a write tool called with a `run_once_key` returns the first answer when the same key and arguments arrive again.
- A caller policy file, `callers.json` in the data directory, that limits a named caller's tools, calls per minute, and calls per day.
- `GET /metrics`, a JSON snapshot of call, error, refusal, rejection, and in-flight counts.
- CORS for the REST routes, set with `http.allowed_origins`.
- OpenTelemetry spans over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set, beside the metrics.
- `pg_triage`, a bounded read-only set of checks that returns one verdict with the evidence behind it and typed next calls.
- Recovery hints: a failed tool result carries `nextCalls`, the tools that can answer the same question.

### Changed

- The release script pushes the container image to `ghcr.io/devops-infinity/ownpg` under the version and `latest`, as `linux/amd64`, beside the crates, npm, Homebrew, and GitHub release steps. `OWNPG_SKIP_CONTAINER=1` skips it on a host without docker or without a `ghcr.io` login.
- **Breaking:** tool result keys carry new names. `cascades_to` becomes `cascade_targets`, `destructive` becomes `destructive_reason`, `statements` becomes `statement_count`, `open_cursors` becomes `open_cursor_count`, `member_of` becomes `member_roles`, `plan` becomes `plan_steps`, `value` becomes `measured` on a check and `text` on a settings line, `count` becomes `row_count`, `output` becomes `output_path`, and `object` becomes `target`.
- **Breaking:** request arguments carry new names. `pg_index` takes `include_columns` instead of `include`, `pg_type` takes `label` and `new_label` instead of `value` and `new_value`, and the `pg_role` `set_config` argument takes `parameter_value` instead of `value`.
- **Breaking:** the REST tool list reports `isReadOnly`, `isDestructive`, and `tool_count` instead of `readOnly`, `destructive`, and `count`.
- **Breaking:** the profile keys are `http.allow_older_client_sessions` and `audit_keep_file_count` instead of `http.older_client_sessions` and `audit_keep_files`, and the `ownpg health` flag is `--timeout-seconds` instead of `--timeout`.
- **Breaking:** the library exports are `CatalogColumn`, `CatalogConstraint`, `CatalogIndex`, `CatalogTrigger`, `CatalogPolicy`, and `CatalogPartition` instead of the six `*Info` types, `SessionDetails` instead of `SessionInfo`, `HandleStatus` instead of `HandleInfo`, and `SessionFactory` instead of `SessionManager`. The doctor error names `tried_addresses` instead of `tried`.
- A caller that used an old name from the entries above moves to the new one, with no alias kept.

### Fixed

- A numeric environment value above 4294967295 now stops startup with its variable named, instead of being clamped to the 32-bit maximum.

## [0.1.2] - 2026-09-24

### Added

- The MCP Registry lists the crates.io package under `io.github.devops-infinity/ownpg`.
- OwnPG installs from npm with `npm install -g @devops-infinity/ownpg`.

### Fixed

- The description in `server.json` fits the MCP Registry's 100-character limit.

## [0.1.1] - 2026-09-24

### Added

- `minisign.pub` at the repository root, the public key that checks the minisign signature on each release's `sha256.sum`.

### Fixed

- `ownpg --version` on a crates.io install shows the build date, not `built unknown`.
- A build from a git worktree shows its commit and build date, not `unknown`.
- OwnPG builds for Windows. There, a Unix socket directory as `--host` and `--ssh-transport system` each report that they need macOS or Linux.

## [0.1.0] - 2026-09-24

### Added

- An MCP (Model Context Protocol) server that serves one PostgreSQL database and one schema, over stdio by default or over Streamable HTTP with `--http`.
- Three access modes, `read-only` (the default), `write-only`, and `read-write`, set with `--mode`.
- Statement checking with PostgreSQL's own parser: a statement the access mode does not allow, a statement that names an object outside the served schema, and a call carrying more than one statement are refused.
- `SELECT ... FOR UPDATE` and transaction-scoped advisory locks count as writes, and write-only mode refuses a `SELECT` that returns rows.
- A confirmation gate for destructive statements, answered with `confirm: true` or an MCP elicitation prompt, and bound to the statement, the caller, and the host, port, database, and schema for 300 seconds.
- `dry_run` on the write tools, which shows the exact statement and every object a `DROP ... CASCADE` would also drop.
- A `DROP ... CASCADE` that would reach outside the served schema is refused.
- The default read tools: `pg_list_objects`, `pg_describe`, `pg_run_query`, `pg_count`, `pg_explain`, `pg_health`, and `pg_doctor`.
- Write and transaction tools that load in `write-only` and `read-write` modes.
- Five optional tool groups, loaded with `--tools`: `ddl`, `roles`, `maintenance`, `monitoring`, and `host`.
- Paged reads: 100 rows by default, up to 1,000 with `row_cap`, and a cursor for the next page.
- `json` and `jsonb` cells returned as JSON values, unless a number in them would lose precision or a key repeats.
- Transaction handles through `pg_transaction`. A handle rolls back after 60 seconds without a call (`handle_expiry_seconds`) or 300 seconds after it begins (`transaction_timeout_seconds`).
- A `COMMIT` cut off by a dropped connection reports whether the transaction committed or rolled back. `commit.outcome_unknown` comes back, with the transaction ID, only when the server gives no answer.
- Host-program tools that run the PostgreSQL programs on the host and write into `--output-dir`: `pg_dump`, `pg_dumpall_globals`, `pg_restore`, `pg_basebackup`, and `pg_upgrade_check`.
- `pg_restore` runs as one transaction by default.
- `pg_restore` adds `--if-exists` when `clean` is set, unless `if_exists` is `false`.
- `pg_dumpall_globals` leaves role password hashes out unless `no_role_passwords` is `false`.
- `pg_role` hashes a password with the server's `password_encryption` method before sending it.
- `pg_activity`, `pg_locks`, and `pg_top_queries` show `?` for every literal in statement text and withhold a statement that mentions a password, secret, or credential.
- `pg_list_objects` lists publications and event triggers, `pg_replication` reports what each publication covers, and `pg_privileges` lists default privileges with `list_defaults`.
- Resource templates `postgres://{database}/{schema}` and `postgres://{database}/{schema}/{table}`, listed 1,000 per page with a cursor.
- Three prompts: `diagnose_slow_query`, `review_indexes`, and `plan_column_change`.
- Three HTTP authentication modes: `none` (loopback only), bearer token, and OAuth, set with `--auth`.
- In OAuth mode, an outage of the key endpoint answers `503` with `Retry-After`.
- A per-caller HTTP rate limit of 300 requests a minute by default, set with `OWNPG_RATE_LIMIT_PER_MINUTE`, where `0` turns it off.
- `/healthz/live` and `/healthz/ready`, and `ownpg health`, which asks a running HTTP server whether it is ready and exits 0 or 1.
- A container image whose health check runs `ownpg health`.
- `docker-compose.yml`, an example deployment with PostgreSQL on an internal network and Docker secrets.
- OpenTelemetry metrics over OTLP/HTTP in HTTP mode when `OTEL_EXPORTER_OTLP_ENDPOINT` is set: `ownpg.calls`, `ownpg.refusals`, `ownpg.call.duration`, `ownpg.open_handles`, `ownpg.audit.dropped`, `ownpg.audit.degraded`, `ownpg.http.rejections`, `db.client.connection.count`, `db.client.connection.max`, and `db.client.connection.pending_requests`.
- `result_text` (`full` by default, or `summary`), which replaces the text copy of a long tool result with one line.
- A strict-role check that refuses to start on a superuser, an `rds_superuser` member, or a role with `BYPASSRLS`, on by default in HTTP mode and controlled with `--strict-role`.
- Connections over TCP, a Unix socket, or an SSH bastion host, with the in-process SSH client or the system `ssh` command selected by `--ssh-transport`.
- TLS with the libpq `sslmode` values and `--sslrootcert`, which also takes `system` for the platform trust store.
- An append-only, hash-chained audit log, on by default, checked with `ownpg audit verify`, and controlled with `--no-audit` and `--audit-path`.
- `audit_on_failure` (`refuse-writes` by default, or `refuse-all` or `continue`), which decides what runs while the audit log can't be written; a gap marker in the chain counts the lines that were lost.
- `audit_keep_days` (366 by default), which removes closed audit files of the same profile after that many days and records each removal in the chain.
- An audit line for every transaction handle the server closes on its own: after its idle expiry, at `transaction_timeout_seconds`, when its connection drops, and at shutdown.
- `ownpg doctor`, a connection and settings check with text or JSON output.
- `ownpg config`, connection-profile management with OS-keychain storage for passwords and SSH passphrases.
- `keychain_scope`: `file` (the default) binds a stored secret to the profile file and the server, and `target` binds it to the server alone.
- `ownpg man`, a manual page for the whole tool or one subcommand.
- `ownpg completions`, shell completion scripts for bash, elvish, fish, powershell, and zsh.
- `--log-file`, which also writes logs to a file rotated daily with the newest eight kept, and `--log-format text|json`.

[Unreleased]: https://github.com/devops-infinity/ownpg/compare/v8.0.0...HEAD
[8.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v8.0.0
[7.0.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v7.0.1
[7.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v7.0.0
[6.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v6.0.0
[5.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v5.0.0
[4.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v4.0.0
[3.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v3.0.0
[2.0.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v2.0.1
[2.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v2.0.0
[1.0.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v1.0.0
[0.1.2]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.2
[0.1.1]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.1
[0.1.0]: https://github.com/devops-infinity/ownpg-releases/releases/tag/v0.1.0

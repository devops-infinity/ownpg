# Architecture

OwnPG serves a PostgreSQL server to an AI client, with one default database and one default schema. The same tools answer over MCP over stdio, MCP over HTTP, and REST. The commands beside them cover the connection check, the profile, the audit log, and the manual. This page maps the code and states the rules a change must respect.

## Contents

- Repository layout
- Path of a tool call
- The single registries
- Surfaces
- Boundaries
- Cross-cutting concerns
- Adding a tool

## Repository layout

- `crates/ownpg-core`: the library. It holds the classifier, the engine, the MCP server, the HTTP and REST surfaces, the tools, the audit log, and configuration resolution.
- `crates/ownpg`: the binary. It parses the command line, prints the answer, and holds the runtime glue. `src/ui/` draws every text answer, `src/guide.rs` holds the examples and groups of each help page, and `src/output.rs` turns an `Error` into the shape a person reads.
- `crates/ownpg-core/skill/SKILL.md`: the agent skill, built into the binary.
- `docs/`: the operator and tool reference.
- `scripts/`: the launchers, `devkit.py`, `devkit.toml`, the task files under `tasks/`, and the Bats tests.

## Path of a tool call

1. A surface receives the call: MCP over stdio, or MCP or REST over HTTP.
2. `tool_specs::TOOLS` names the tool and its access rules.
3. `tools::route` builds the MCP `Tool`, parses the arguments into the handler's type, and runs it.
4. `Server::context_for` takes `database`, `schema`, and an open handle from the arguments and picks the engine of the call. A handler never sees where it runs: `call.engine()` and `call.settings()` are already those of the call.
5. `Server::answer` checks the caller policy and the scope, claims the call's `run_once_key`, `Server::call` checks the caller's scope and the audit admission and runs the handler under a request id, and the key is then settled, freed, or held when the outcome is unknown. MCP calls, MCP tasks, and REST calls all go through `answer`; tasks and REST use `answer_to_the_end`, which finishes and audits a call whose caller hung up.
6. The engine parses and classifies every SQL statement before it reaches PostgreSQL.
7. `shape.rs` sanitizes every string, and the result is returned as `structuredContent` plus text.

## The single registries

Each fact lives in one place, and every surface reads it from there.

- Tools: `TOOLS` in `crates/ownpg-core/src/tool_specs.rs`. It holds the name, title, group, modes, scope, and the read-only, destructive, and repeat-safety flags.
- Short texts of the tool list: `summary` in `crates/ownpg-core/src/tool_summaries.rs`. `tools/brief.rs` makes the short schema from the full one, so an argument is described once. It keeps the texts of the arguments only for the tools in `EXPLAINED_TOOLS`; `pg_guide` (`tools/guide.rs`) gives the full guide of the others. A test holds the list to a size.
- Tool schemas: `tools::route` builds the input schema from the handler's argument type and the output schema from its result type.
- Error codes: `ErrorId` and `Error::remedy` in `crates/ownpg-core/src/error.rs`.
- Old forms of the settings: `config/upkeep/table.rs`, the keys that are gone and the defaults that changed. A test compares the keys and defaults of today with `every_default.txt`, so a change without its entry fails.
- Names of the variables: `VARIABLES` in `config/variables.rs`, which also finds the nearest name for an unknown one.
- Settings: `config/resolve.rs` and `config/http.rs`. `ownpg man` lists every setting and its environment variable, and a test keeps that list complete.
- Skill text: `crates/ownpg-core/skill/SKILL.md`, embedded with `include_str!` in `skill/mod.rs`.
- AI tool folders that receive the skill: `SkillClient` in `skill/copy.rs`, which the install, the startup install, and `ownpg doctor` read.
- REST paths: `server/http/rest.rs` derives `/v1/tools/{name}` from the tool name.
- Exit codes: `ExitClass` in `error.rs`, applied by the binary.
- Text shapes: `crates/ownpg/src/ui/`. A report, a record, a list, a change, an error, and a help page each have one function there, and it knows nothing about PostgreSQL. A command never formats a line of its own.

## Surfaces

- MCP over stdio: `server/stdio.rs`, started by `ownpg serve`.
- MCP over HTTP: `/mcp` in `server/http/mod.rs`, with health at `/healthz/live` and `/healthz/ready`, and OAuth protected-resource metadata.
- REST: `server/http/rest.rs`, mounted beside `/mcp` on the same listener.
  - `GET /v1/tools` lists the tools the caller may call, in the short form of `tools/list`.
  - `GET /v1/tools/{name}` describes one tool in full, with its input and output schema. The resource `ownpg://tools/{name}` holds the same over MCP.
  - `POST /v1/tools/{name}` calls it with a JSON object body.
  - `GET /v1/openapi.json` publishes the OpenAPI 3.1 document built from the registry.
  - `GET /v1/capabilities` reports the version, protocol versions, and routes.
  - `GET /v1/skill` returns the agent skill as Markdown.
  - `GET /v1/prompts/{name}` returns the plan of one prompt as Markdown, the same text as the resource `ownpg://prompts/{name}`.
- Skills: MCP `skills/list` and `skills/get`, the resource `skill://ownpg/SKILL.md`, the REST route, and `ownpg skill`.
- Command line: `serve`, `doctor`, `health`, `config`, `audit`, `man`, `skill`, `sbom`, `update`, `completions`, and `version`.

## Boundaries

- Behavior lives in `ownpg-core`. The binary parses arguments, calls the library, and renders the answer.
- A tool is defined once: a `ToolSpec`, an argument type, and a handler exposed by its group's `routes()` list, which `tools::all_routes` collects. The MCP list, the REST route, the OpenAPI path, and the docs follow from that entry.
- Every failure is the one `Error` type, with a stable dotted code and a remedy. Clients depend on those strings.
- Data from the database is untrusted. Every string passes `shape::sanitize`, and monitoring statements have their literals replaced before they are shown.
- `Settings::reach` says whether a schema is a limit: it is one only when the operator set it. Every schema check goes through `Reach::admits`, in the classifier also for SQL that a function gets as a literal, and the caller's token scope is checked in `Server::call` and in the HTTP guard before the tool runs.
- No secret comes from a flag, and no secret is printed. `config show` masks every secret.
- The workspace lints forbid `unsafe` and deny `unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `integer_division`, `todo`, `unimplemented`, `dbg_macro`, `print_stdout`, and `print_stderr`.

## Cross-cutting concerns

### Errors

- MCP returns `structuredContent` with `code`, `message`, `remedy`, `rule` or `sqlstate` when they apply, and `nextCalls` with a safe follow-up when one exists, plus `isError: true`.
- REST returns an RFC 9457 problem body with `application/problem+json`, a status from the error code, and the same `code` and `remedy`.
- The command line prints the message and the remedy on stderr and exits with the class from `error.rs`.

### Configuration

Flags beat environment variables, which beat the profile file, which beat the libpq environment and files, which beat defaults. Every resolved setting records its origin, and `config show` prints it with secrets masked.

### Upkeep of the settings files

`config/upkeep/` runs before the settings are read, at the start of every command that uses them. `toml_edit_in_place.rs` and `json_edit_in_place.rs` take text and give text: they cut or rename only what the table names, and a result that does not read back as the wanted settings is never written. `mod.rs` does the file work under a lock, keeps the old file, and remembers in `settings-upkeep.json` in the data directory which version looked at which file, with a fingerprint. A value that equals an old default goes only when the file is older than that change, or when the version that looked last still had it. A key that opens or closes something, or whose removal deletes data, stays: `KEYS_THAT_STAY` in `table.rs` names them with the reason.

### Databases and schemas

`Engine` is a view: it holds the settings of a call and shares its connections with every other view of the same database, so `Engine::for_schema` costs nothing. A session switches its search path before a statement when the call works in another schema. `databases.rs` opens an engine per extra database on demand, shares it between calls, keeps at most eight, closes one after two minutes without work, and finds the engine that holds a transaction handle or a cursor. `Settings::for_database` reads the password line of that database and gives it an output folder of its own.

### Connections, locks, and what ends a call

`engine/lanes.rs` owns every connection. A lane is one connection with its open cursors behind one async lock, and a call holds that lock from its first statement to its last. A call holds one lane at a time and never waits for a second one while it holds the first.

- `Engine::start_to_serve` starts also when the database does not exist yet: the first lane stays empty, and a tool for the whole server works through `postgres` or `template1` until the database is there.
- After a statement that can leave a setting or a session lock behind (a DO block, a CALL, or a function outside a short list), the connection is cleaned before it goes back, unless a cursor is open on it. A read releases every session lock.
- After a write, `engine/session_locks.rs` asks PostgreSQL which advisory locks the connection still holds. With one left, the connection leaves the pool or the list of lanes and belongs to its caller, the principal with its MCP session. Later writes and transactions of that caller go there, no other call does, and the lane is given back once the last lock is released. It ends with the MCP session, with a removed token, when the connection is lost, and with the server. `server/lock_notes.rs` reports a lock over HTTP whose caller sent no call for 15 minutes; nothing releases it.
- Over stdio, the first lane is the connection from the start. A call waits 50 milliseconds for it, then takes another free lane or opens one, up to eight per database; when none can be opened, it waits. Idle extra lanes close at the next sweep.
- With a pool, a call takes a connection from the pool and gives it back at its end. A lane with an open cursor stays out of the pool and is listed as pinned; other reads share it only when the pool is full.
- `HandleRegistry` says who holds what: the open transaction handles with their lane, the handles that ended, and the cursors with theirs. It sits behind a plain mutex that is never held across an `await`, so the owner of a handle, the state of a cursor, and the session details can be read while a statement runs. The list of other databases in `databases.rs` follows the same rule, and each of them opens through a `OnceCell` of its own.
- The order is always lane first, then handle registry, then the list of pinned lanes. A handle enters and leaves the handle registry only while its lane is held. The sweeper takes only lanes that are free.
- A handle that a tool opened for its own change is marked. It never counts as the handle of the caller, and no other call is told its id.

What ends a call early:

- A cancel marks the call, stops the statement that runs, and stops the program that runs; every later statement of that call is refused, also a commit. The tool then cleans up under `engine::outside_the_call`, which the cancel does not reach: it rolls back, drops the database or the slot it made, and gives an approval back. A migration outside a transaction whose statements all ran still writes its record. `pg_upgrade run` cannot be stopped once `pg_upgrade` has started.
- A lost connection ends the handle and the cursors of that lane only, and the next call opens the lane again. A connection lost during COMMIT is settled by asking the server for the state of the transaction; when that fails, the answer is `commit.outcome_unknown`.
- A shutdown refuses every new statement of a call, cancels the running ones, and rolls back every lane at the same time, within its deadline. PostgreSQL rolls back what is left when the connections close. A database that a call was still filling can stay behind when the process ends first.

### Run-once keys

`tools/run_once.rs` holds the keys of 24 hours with their answers in memory. `run_once/journal.rs` keeps the caller, the tool, the key, a keyed fingerprint, the state, and the time in the data directory, in one file per server and database, behind a lock file that every server of that directory takes for a moment. A key that another process or an earlier run claimed is never run again. A line names the run of its server, and a locked `.live` file shows whether that server still works. A file that cannot be written costs only the memory across restarts, and a damaged one is moved aside.

### Problems

`notices/` keeps what a caller would not hear otherwise: a part of the service that fails, damaged or lost data, work that was cut off, and the end of each. It is the one system for this; add no second one.

- `kinds.rs` lists every kind with its code, area, level, effect, remedy, and who can fix it. A test asks for each code in `docs/troubleshooting.md` and in the guide of `pg_doctor`.
- `record.rs` holds the stored record, the `Report` that makes one, and the `Problem` that a caller sees.
- `store.rs` keeps the records in `notices/` in the data directory, in one file per server and database, behind a lock file, a solved record for 7 days and an open one until it is solved. `start.json` is for a start whose settings could not be read. Each process holds a lock on a `.live` file of its own; work that still says running when nobody holds that lock is interrupted. A record that cannot be written stays in memory, is a problem itself, and never fails a call.
- `mod.rs` is the `NoticeBoard`: who was told, what a new session hears again, and the channel for `notifications/message`.
- `outside.rs` takes reports from places without a board: the panic hook, the trace exporter, the log file, and the SSH client. The board of the server takes them in before each answer.

Report a new background failure with a kind of its own: `notices.failing(KIND.report("what happened").because(&cause))`, and `notices.recovered(&KIND, "...")` once it works again. Use `happened` for one event, such as a damaged file. Put no value of a caller into a message.

`Server::answer` adds the news of its caller to `notes`, `problems`, and `nextCalls`, and turns a panic into an answer. `server/opening.rs` writes the `instructions` with the open problems, `server/log_stream.rs` sends the log messages, and `server/replaced_program.rs` compares the program file with the one that runs.

`server/interrupted_work.rs` says which calls are noted while they run: the long ones at once, every other change after two seconds.

### A start over stdio

`server/stdio_front.rs` answers the client from the first moment. It starts the server in a task of its own, waits up to 4 seconds for it before `initialize` answers, and passes every request on once the server is there. Until then it answers each tool call with the fault, and the next call starts a new attempt. The settings are read again at each attempt, so a corrected file counts without a restart. HTTP has no such front: a server that could open access wrongly must not start.

### Files read again

`watched_file.rs` holds `callers.json`, `masking.json`, `alerts.json`, and the bearer token file. Each use compares the file with what was read last and reads it again when it changed. A version that cannot be read, or a file that is gone, leaves the last good one in force and becomes a problem. Only a file that is not there counts as absent; a folder that cannot be read does not. After a restart without the file, nothing of it counts, and the problem stays open and says so.

### Saved state of earlier releases

`server/saved_tables.rs` gives the tables `ownpg_migrations` and `ownpg_approvals` of an earlier release the columns they lack, when a server that may write starts or a migration tool first writes there. It is the one place that knows the older forms.

### Statements newer than the parser

`pg_query` reads the grammar of PostgreSQL 18. `newer_syntax.rs` is the one entrance to it for the classifier, the masking, and SQL files. When a statement does not parse, it replaces the words that PostgreSQL 19 added with older ones of the same effect and parses that. `REPACK` becomes `CLUSTER`, for example. Only the tree comes from the replaced text: PostgreSQL gets the statement as written, and so does the audit line, without its constants. Remove a rule once a release of `pg_query` reads its statement.

### Programs that end with OwnPG

`tied_programs.rs` starts `pg_dump`, `pg_dumpall`, `pg_restore`, `pg_basebackup`, and `psql`. On Linux it starts them through OwnPG itself, with the hidden first word `start-tied-program`: that process asks the kernel for SIGTERM at the death of its parent and then becomes the program. The kernel means the thread that started it, so one thread that lasts as long as the process starts them all. `pg_upgrade` is never tied, because a half-moved folder is worse than a program that goes on. `NoticeBoard::program_started` writes the process id and its start time beside the running call, and `Record::follow_its_program` says after a hard end whether the program ended too, still runs, or went on and has ended since.

### What a backup holds

`tools/backup_contents.rs` writes a hidden description beside each dump: the server, the database, the schema or none for the whole database, the number of tables, whether it missed the tables of the database, and whether it is a part. The reminder of a due backup, the list of backups, and the kept count read it. `beyond_the_kept` decides what a run may delete: only a backup that enough newer ones cover with at least as many tables. A dump of an earlier version gets its description from `pg_restore --list` at the next run.

### Files of a dead run

`tools/leftover_files.rs` marks each temporary file and each partial output with a file lock that ends with the process. What carries no lock and is a minute old belongs to a run that is dead, and is removed at the start, before a host program runs, and once an hour. Create a temporary file of a tool through `host::private_file`, and add the prefix of a new one to that list.

### Who is protected from whom

A request passes these layers in this order, and each one trusts only what the earlier ones settled:

1. The HTTP server caps connections, the header time, the body time, and the body size.
2. `guard` in `server/http/mod.rs` checks `Host` and `Origin`, then the token, then the scope of the named tool, then the owner of the MCP session. Failed sign-ins are counted per address.
3. `Server::answer` checks the caller policy and the scope again, because stdio and older MCP clients reach it without the guard, then the audit log when `audit_on_failure` refuses calls, then the `run_once_key`.
4. The tool classifies every statement and holds it to the access mode, the schema limit, and the scope of its class, and asks for a confirmation where something is dropped.
5. PostgreSQL decides with the privileges of the database role.
6. On the way back, masking, `shape::sanitize`, and `secrets.rs` clean the answer, the error, and the audit line.

That protects callers from each other (handles, cursors, sessions, tasks, budgets, and run-once keys belong to one caller), the database from a caller (mode, scope, schema, role), the machine from a file (a plain dump is read as `psql` reads it before `psql` runs it), and an agent from content (rows are marked as data). It does not protect the operating system user that runs OwnPG from itself, and masking is no wall against a caller who may run SQL.

### Answers of a change

`tools/change.rs` is the one way a changing tool answers: `Report` names what changed, the `Probe` that proves it, the `Undo`, and the next calls. `change::run` checks the scopes, runs the statements (more than one inside a transaction of its own), turns SQLSTATE 42501 into `privilege.missing` with the exact privilege, runs the probe, and builds the answer. `next_call` fills in `database` and `schema` and leaves out a tool the caller may not use.

The newer tools build their statements and call `change::run`. The older ones keep their own fields: `tools/added_reports/` reads the state before the change and builds an `AddedReport`, and `change::add_report` puts the check, the undo call, and the next calls beside those fields.

### Missing privileges

`Server::call` passes every failure to `tools/missing_privileges.rs`. It turns SQLSTATE 42501, and the same refusal in the output of a host program, into `privilege.missing` with the exact privilege and the statement that gives it.

### Passwords of other servers

`secrets.rs` finds connection strings and password options in statements, catalog rows, and error texts, and replaces the value. It runs before an answer, a dry run, or an audit line is written.

### SQL files

`tools/sql_file.rs` reads a migration file or a plain dump: it takes the rows of `COPY ... FROM stdin`, the settings, and one `BEGIN` and `COMMIT` around the file, and refuses every other `psql` command. `pg_migration_apply` and `pg_restore` share it.

### Prompts

`server/prompts.rs` holds the prompts for one question and serves all of them. `server/jobs.rs` holds the prompts for a whole job as steps with typed calls. A test checks each call against the schema of its tool, and a step without a loaded tool is left out.

### Agent skill install

`skill/copy.rs` finds each copy and compares it with the built-in text and with the build record beside it. `skill/install.rs` decides per folder and writes through a staging file that is flushed before the rename. `skill/switch.rs` reads the environment variable and the switch file. `serve` logs what `install_on_start` returns, and the binary's `skill_cmd.rs` prints what `install` returns. At startup an older build never replaces a copy a newer build recorded; `ownpg skill install` always writes. A write replaces the copy that is there, follows a symbolic link to its real place, and leaves the link.

### Masking

`tools/mask_guard.rs` reads a statement and the catalog and gives each output column an origin: clean, a masked column, computed from one, a whole row, statement text, or unknown. `tools/masking.rs` turns the origins into masks by position, on rows, on each page of a cursor, inside a `COPY ... TO STDOUT`, and on a plan, and writes the notes of the answer. Neither refuses a statement.

### Audit

Each tool call writes one hash-chained line with the caller, the tool, the decision, the statement hash, the duration, and the outcome. `audit/verify.rs` checks the chain for `ownpg audit verify`, and `audit/export.rs` writes a time range. While the log cannot be written, calls go on: `Server::run` waits for the audit line of a call that changed something and puts the cause into its answer, and the first line that can be written again is a gap marker with the number of missing lines and changes. `Sink::tend` runs at the start and once an hour. It removes old files before it opens or writes one, so a full disk gets its space back, and closes a file whose first line is a day old.

### Build profiles

`dist` is the profile of the released files, with the whole program optimized at once and the symbols stripped. It keeps `panic = "unwind"`, because `main` catches a panic to save the problems that wait, and it keeps the overflow checks, because a wrong number in a database tool is worse than a slower one. `release` is lighter, so that `cargo install` ends in a reasonable time.

### Observability

Tracing goes to stderr and to an optional rotated file; with `OTEL_EXPORTER_OTLP_ENDPOINT` set or an endpoint in the profile, tracing spans go over OTLP/HTTP to `/v1/traces`, and HTTP mode sends OpenTelemetry metrics over OTLP/HTTP: calls, refusals, HTTP rejections, duration, open handles, audit drops, and the connection pool.

### Testing

- Unit tests sit beside their modules.
- Live database integration tests live in `crates/ownpg-core/tests/live/` and need `OWNPG_TEST_DSN`. Those that need a superuser are marked `ignored` with that reason, and [DEVELOPMENT.md](DEVELOPMENT.md) shows how to run them on a throwaway server. Command-line integration tests live in `crates/ownpg/tests/cli.rs` and need no DSN.
- Schema and help output are pinned with snapshots.
- `scripts/verify.sh` is the gate, with an 80 percent line-coverage floor when `cargo-llvm-cov` is installed and the live tests run.

## Adding a tool

1. Add a `ToolSpec` to `TOOLS` in `tool_specs.rs`, and a short text to `tool_summaries.rs`.
2. Add an argument type and a handler, and expose them from the group's `routes()` list.
3. Name the tool in `docs/tools.md`. A test fails when it is missing there. Add it to `skill/SKILL.md` only when it is the first choice for a common job: the skill stays under 5,000 characters, and a test fails when it names a tool that does not exist.
4. Pin the schema snapshot with the snapshot test.
5. Run `scripts/verify.sh`.

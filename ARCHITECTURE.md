# Architecture

OwnPG serves one PostgreSQL database and one schema to an AI client. The same tools answer over MCP over stdio, MCP over HTTP, and REST. The commands beside them cover the connection check, the profile, the audit log, and the manual. This page maps the code and states the rules a change must respect.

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
4. `Server::answer` claims the call's `run_once_key`, `Server::call` checks the caller's scope and the audit admission and runs the handler under a request id, and the key is then settled, freed, or held when the outcome is unknown. MCP calls, MCP tasks, and REST calls all go through `answer`; tasks and REST use `answer_to_the_end`, which finishes and audits a call whose caller hung up.
5. The engine parses and classifies every SQL statement before it reaches PostgreSQL.
6. `shape.rs` sanitizes every string, and the result is returned as `structuredContent` plus text.

## The single registries

Each fact lives in one place, and every surface reads it from there.

- Tools: `TOOLS` in `crates/ownpg-core/src/tool_specs.rs`. It holds the name, title, group, modes, scope, and the read-only, destructive, and repeat-safety flags.
- Tool schemas: `tools::route` builds the input schema from the handler's argument type and the output schema from its result type.
- Error codes: `ErrorId` and `Error::remedy` in `crates/ownpg-core/src/error.rs`.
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
  - `GET /v1/tools` lists the tools the caller may call.
  - `GET /v1/tools/{name}` describes one tool with its input and output schema.
  - `POST /v1/tools/{name}` calls it with a JSON object body.
  - `GET /v1/openapi.json` publishes the OpenAPI 3.1 document built from the registry.
  - `GET /v1/capabilities` reports the version, protocol versions, and routes.
  - `GET /v1/skill` returns the agent skill as Markdown.
- Skills: MCP `skills/list` and `skills/get`, the resource `skill://ownpg/SKILL.md`, the REST route, and `ownpg skill`.
- Command line: `serve`, `doctor`, `health`, `config`, `audit`, `man`, `skill`, `sbom`, `update`, `completions`, and `version`.

## Boundaries

- Behavior lives in `ownpg-core`. The binary parses arguments, calls the library, and renders the answer.
- A tool is defined once: a `ToolSpec`, an argument type, and a handler exposed by its group's `routes()` list, which `tools::all_routes` collects. The MCP list, the REST route, the OpenAPI path, and the docs follow from that entry.
- Every failure is the one `Error` type, with a stable dotted code and a remedy. Clients depend on those strings.
- Data from the database is untrusted. Every string passes `shape::sanitize`, and monitoring statements have their literals replaced before they are shown.
- The served schema is enforced in the classifier, and the caller's token scope is checked in `Server::call` and in the HTTP guard before the tool runs.
- No secret comes from a flag, and no secret is printed. `config show` masks every secret.
- The workspace lints forbid `unsafe` and deny `unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `integer_division`, `todo`, `unimplemented`, `dbg_macro`, `print_stdout`, and `print_stderr`.

## Cross-cutting concerns

### Errors

- MCP returns `structuredContent` with `code`, `message`, `remedy`, `rule` or `sqlstate` when they apply, and `nextCalls` with a safe follow-up when one exists, plus `isError: true`.
- REST returns an RFC 9457 problem body with `application/problem+json`, a status from the error code, and the same `code` and `remedy`.
- The command line prints the message and the remedy on stderr and exits with the class from `error.rs`.

### Configuration

Flags beat environment variables, which beat the profile file, which beat the libpq environment and files, which beat defaults. Every resolved setting records its origin, and `config show` prints it with secrets masked.

### Agent skill install

`skill/copy.rs` finds each copy and compares it with the built-in text and with the build record beside it. `skill/install.rs` decides per folder and writes through a staging file that is flushed before the rename. `skill/switch.rs` reads the environment variable and the switch file. `serve` logs what `install_on_start` returns, and the binary's `skill_cmd.rs` prints what `install` returns. An older build never replaces a copy a newer build recorded, and no write goes through a symbolic link.

### Audit

Each tool call writes one hash-chained line with the caller, the tool, the decision, the statement hash, the duration, and the outcome. `ownpg audit verify` checks the chain. A write is refused while the audit log cannot be written, unless `audit_on_failure` says otherwise.

### Observability

Tracing goes to stderr and to an optional rotated file; with `OTEL_EXPORTER_OTLP_ENDPOINT` set, tracing spans go over OTLP/HTTP to `/v1/traces`, and HTTP mode sends OpenTelemetry metrics over OTLP/HTTP: calls, refusals, HTTP rejections, duration, open handles, audit drops, and the connection pool.

### Testing

- Unit tests sit beside their modules.
- Live database integration tests live in `crates/ownpg-core/tests/live/` and need `OWNPG_TEST_DSN`. Command-line integration tests live in `crates/ownpg/tests/cli.rs` and need no DSN.
- Schema and help output are pinned with snapshots.
- `scripts/verify.sh` is the gate, with an 80 percent line-coverage floor when `cargo-llvm-cov` is installed and the live tests run.

## Adding a tool

1. Add a `ToolSpec` to `TOOLS` in `tool_specs.rs`.
2. Add an argument type and a handler, and expose them from the group's `routes()` list.
3. Name the tool in `docs/tools.md`. A test fails when it is missing there. Add it to `skill/SKILL.md` only when it is the first choice for a common job: the skill stays under 5,000 characters, and a test fails when it names a tool that does not exist.
4. Pin the schema snapshot with the snapshot test.
5. Run `scripts/verify.sh`.

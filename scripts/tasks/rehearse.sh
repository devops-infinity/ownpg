#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/rehearse.sh" "$@"
shopt -s inherit_errexit

PORT=8765
PG_PORT=5432
DATABASE="${OWNPG_REHEARSE_DATABASE:-postgres}"
ROLE="${OWNPG_REHEARSE_USER:-claude_dev}"
BINARY=""
SKIP_GATE=0
KEEP=0
CHECK_ONLY=0
SERVER_PID=""
WORK=""

usage() {
	cat <<'USAGE'
Usage: scripts/rehearse.sh end-to-end -- [options]
Rehearse an installed OwnPG on this machine, the way the rehearsal skill says.
It installs the current checkout into a temporary directory, starts the HTTP
server on 127.0.0.1:8765 against the local PostgreSQL, runs the smoke test and
a set of CLI cases, stops the server, and removes everything it made.
Options:
  --binary <path>     rehearse this installed copy instead of installing
  --database <name>   the database to serve (default postgres)
  --user <role>       the role to connect as (default claude_dev)
  --pg-port <port>    the PostgreSQL port (default 5432)
  --skip-gate         install without running the verification gate first; a gate
                      that scripts/verify.sh recorded for this clean tree is
                      reused without this option
  --keep              keep the temporary folder and the server log
  --check             print the plan and change nothing
  -h, --help          show this
Environment:
  OWNPG_REHEARSE_DATABASE  same as --database
  OWNPG_REHEARSE_USER      same as --user
Exit codes:
  0  every case passed
  1  a case failed
  2  the command line was wrong
USAGE
}

usage_error() {
	usage >&2
	say FAILED "$1"
	exit 2
}

while [[ $# -gt 0 ]]; do
	case "$1" in
	--binary)
		[[ $# -ge 2 ]] || usage_error "--binary needs a path"
		BINARY="$2"
		shift 2
		;;
	--database)
		[[ $# -ge 2 ]] || usage_error "--database needs a name"
		DATABASE="$2"
		shift 2
		;;
	--user)
		[[ $# -ge 2 ]] || usage_error "--user needs a role"
		ROLE="$2"
		shift 2
		;;
	--pg-port)
		[[ $# -ge 2 ]] || usage_error "--pg-port needs a port"
		PG_PORT="$2"
		shift 2
		;;
	--skip-gate)
		SKIP_GATE=1
		shift
		;;
	--keep)
		KEEP=1
		shift
		;;
	--check)
		CHECK_ONLY=1
		shift
		;;
	-h | --help)
		usage
		exit 0
		;;
	*)
		usage_error "unknown option: $1"
		;;
	esac
done

BASE="http://127.0.0.1:$PORT"

plan() {
	local bin="${BINARY:-<a temporary install>}"
	cat <<PLAN
rehearsal plan
  binary:      $bin
  server:      $BASE, database $DATABASE, role $ROLE, PostgreSQL port $PG_PORT
  install:     ${BINARY:-scripts/install.sh -- --dir <temporary folder> --skip-setup}$([[ "$SKIP_GATE" -eq 1 ]] && printf ' --skip-gate' || printf ' --gate')
  cases:       --version, --help, man, skill, skill install, completions bash, doctor, health, a dump, a backup check, the backup status, the migration status, alerts, capacity, compliance, the Prometheus counters
  smoke:       scripts/smoke.sh -- $BASE
  cleanup:     stop the server and $([[ "$KEEP" -eq 1 ]] && printf 'keep' || printf 'remove') the temporary folder
PLAN
}

if [[ "$CHECK_ONLY" -eq 1 ]]; then
	plan
	exit 0
fi

port_busy() {
	if command -v lsof >/dev/null 2>&1; then
		lsof -nP -iTCP:"$PORT" -sTCP:LISTEN >/dev/null 2>&1
		return
	fi
	if command -v ss >/dev/null 2>&1; then
		grep -q LISTEN < <(ss -ltn "sport = :$PORT" 2>/dev/null)
		return
	fi
	(exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null || return 1
	exec 3>&-
	return 0
}

cleanup() {
	if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
		kill -TERM "$SERVER_PID" 2>/dev/null || true
		wait "$SERVER_PID" 2>/dev/null || true
	fi
	if [[ -n "$WORK" ]]; then
		if [[ "$KEEP" -eq 1 ]]; then
			say INFO "kept $WORK"
		else
			rm -rf "$WORK"
		fi
	fi
}
trap cleanup EXIT

port_busy && die "port $PORT is already in use; stop that process first"
for tool in curl jq; do
	command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed; install it with: brew install $tool"
done

if [[ -z "$BINARY" && "$SKIP_GATE" -eq 0 ]] && gate_passed_on_this_tree "$REPO"; then
	say SUCCESS "the verification gate already passed on this exact tree, so it is not run again"
	SKIP_GATE=1
fi

WORK="$(mktemp -d /tmp/ownpg-rehearsal.XXXXXX)"
mkdir -p "$WORK/home/.claude" "$WORK/config" "$WORK/data" "$WORK/state" "$WORK/cache" "$WORK/bin"
isolate_home "$WORK/home"
export XDG_CONFIG_HOME="$WORK/config"
export XDG_DATA_HOME="$WORK/data"
export XDG_STATE_HOME="$WORK/state"
export XDG_CACHE_HOME="$WORK/cache"

if [[ -z "$BINARY" ]]; then
	INSTALL_ARGS=(--dir "$WORK/bin" --skip-setup)
	if [[ "$SKIP_GATE" -eq 0 ]]; then
		INSTALL_ARGS+=(--gate)
	else
		INSTALL_ARGS+=(--skip-gate)
	fi
	"$REPO/scripts/install.sh" -- "${INSTALL_ARGS[@]}"
	BINARY="$WORK/bin/ownpg"
fi
[[ -x "$BINARY" ]] || die "$BINARY is not executable"

"$BINARY" skill install --to "$WORK/skills" >/dev/null || die "the skill install case failed"
[[ -f "$WORK/skills/ownpg/SKILL.md" ]] || die "the skill install wrote no file"
cmp <("$BINARY" skill) "$WORK/skills/ownpg/SKILL.md" ||
	die "the installed skill differs from the printed one"
say SUCCESS "skill install"

"$BINARY" serve --http --auth none \
	--database "$DATABASE" --user "$ROLE" \
	--host 127.0.0.1 --port "$PG_PORT" --bind "127.0.0.1:$PORT" \
	--audit-path "$WORK/audit.jsonl" >"$WORK/server.out" 2>"$WORK/server.err" &
SERVER_PID=$!
for ((attempt = 0; attempt < 30; attempt++)); do
	curl -fsS "$BASE/healthz/live" >/dev/null 2>&1 && break
	kill -0 "$SERVER_PID" 2>/dev/null || {
		tail -n 20 "$WORK/server.err" >&2 || true
		die "the server exited before it answered"
	}
	sleep 1
done
curl -fsS "$BASE/healthz/live" >/dev/null 2>&1 || {
	tail -n 20 "$WORK/server.err" >&2 || true
	die "the server did not answer at $BASE/healthz/live"
}
say SUCCESS "server is ready at $BASE"
[[ -f "$WORK/home/.claude/skills/ownpg/SKILL.md" ]] ||
	die "the server did not install the agent skill in HOME"
cmp <("$BINARY" skill) "$WORK/home/.claude/skills/ownpg/SKILL.md" ||
	die "the skill installed by the server differs from the printed one"
say SUCCESS "skill auto install on serve"
EXPECTED_TOOLS="$(jq '.tools | length' "$REPO/mcpb/manifest.json")"
LOADED_TOOLS="$(curl -fsS "$BASE/v1/tools" | jq '.tool_count')"
[[ "$LOADED_TOOLS" == "$EXPECTED_TOOLS" ]] ||
	die "a plain start loaded $LOADED_TOOLS tools, and there are $EXPECTED_TOOLS"
say SUCCESS "a plain start loads all $LOADED_TOOLS tools"

case_ok() {
	local name="$1"
	shift
	if "$@" >/dev/null 2>&1; then
		say SUCCESS "$name"
	else
		die "$name failed"
	fi
}
case_ok "--version" "$BINARY" --version
case_ok "--help" "$BINARY" --help
case_ok "man" "$BINARY" man
case_ok "skill" "$BINARY" skill
case_ok "completions bash" "$BINARY" completions bash
case_ok "doctor" "$BINARY" doctor --database "$DATABASE" --user "$ROLE" --host 127.0.0.1 --port "$PG_PORT"
case_ok "health" "$BINARY" health --bind "127.0.0.1:$PORT"

say INFO "rehearsing the backup and migration tools"
mkdir -p "$WORK/migrations"
chmod 700 "$WORK/migrations"
printf 'SELECT 1;\n' >"$WORK/migrations/0001_smoke.sql"
curl -fsS -X POST "$BASE/v1/tools/pg_dump" \
	-H 'content-type: application/json' \
	-d '{"file":"rehearse.dump","format":"custom","schema":"public"}' >"$WORK/dump.json" ||
	die "the backup rehearsal could not take a dump"
curl -fsS -X POST "$BASE/v1/tools/pg_backup_list" \
	-H 'content-type: application/json' \
	-d '{}' >"$WORK/backup-list.json" ||
	die "the backup rehearsal could not list the backups"
curl -fsS -X POST "$BASE/v1/tools/pg_backup_check" \
	-H 'content-type: application/json' \
	-d '{"file":"rehearse.dump"}' >"$WORK/backup-check.json" ||
	die "the backup rehearsal could not check the archive"
curl -fsS -X POST "$BASE/v1/tools/pg_migration_status" \
	-H 'content-type: application/json' \
	-d "{\"directory\":\"$WORK/migrations\"}" >"$WORK/migration.json" ||
	die "the migration status rehearsal failed"
curl -fsS -X POST "$BASE/v1/tools/pg_backup_status" \
	-H 'content-type: application/json' \
	-d '{}' >"$WORK/backup-status.json" ||
	die "the backup status rehearsal failed"
curl -fsS -X POST "$BASE/v1/tools/pg_alerts" \
	-H 'content-type: application/json' \
	-d '{}' >"$WORK/alerts.json" ||
	die "the alerts rehearsal failed"
curl -fsS -X POST "$BASE/v1/tools/pg_capacity" \
	-H 'content-type: application/json' \
	-d '{}' >"$WORK/capacity.json" ||
	die "the capacity rehearsal failed"
curl -fsS -X POST "$BASE/v1/tools/pg_compliance_report" \
	-H 'content-type: application/json' \
	-d '{}' >"$WORK/compliance.json" ||
	die "the compliance rehearsal failed"
backup_bad_code=$(curl -sS -o "$WORK/backup-bad.json" -w '%{http_code}' \
	-X POST "$BASE/v1/tools/pg_backup_check" -H 'content-type: application/json' \
	-d '{"file":"../outside.dump"}')
migration_bad_code=$(curl -sS -o "$WORK/migration-bad.json" -w '%{http_code}' \
	-X POST "$BASE/v1/tools/pg_migration_status" -H 'content-type: application/json' \
	-d '{"directory":"relative"}')
printf '%s %s\n' "$backup_bad_code" "$migration_bad_code" >"$WORK/bad-status.txt"
python3 - "$WORK" <<'PYJSON'
import json
import pathlib
import sys

root = pathlib.Path(sys.argv[1])


def content(name):
    with (root / name).open() as handle:
        answer = json.load(handle)
    if answer.get("isError") is True:
        raise SystemExit(f"{name} failed: {answer}")
    return answer.get("structuredContent") or {}


dump = content("dump.json")
if dump.get("exit_code") != 0:
    raise SystemExit(f"pg_dump did not exit 0: {dump.get('stderr_tail')}")
listing = content("backup-list.json")
if not any(backup_entry.get("name") == "rehearse.dump" for backup_entry in listing.get("backup_entries", [])):
    raise SystemExit("pg_backup_list does not name rehearse.dump")
check = content("backup-check.json")
if check.get("readable") is not True or check.get("object_count", 0) < 1:
    raise SystemExit(f"pg_backup_check did not read the archive: {check.get('detail')}")
migration = content("migration.json")
if migration.get("pending", 0) < 1:
    raise SystemExit("pg_migration_status did not report the sample file as pending")
status = content("backup-status.json")
if "directory" not in status or "archive" not in status:
    raise SystemExit("pg_backup_status answered without a directory or archive state")
alerts = content("alerts.json")
if not all(key in alerts for key in ("rule_count", "firing_rules", "unknown_rules")):
    raise SystemExit(f"pg_alerts answered without its rule report: {alerts}")
if content("capacity.json").get("database_bytes", 0) <= 0:
    raise SystemExit("pg_capacity answered without a database size")
if not content("compliance.json").get("checks"):
    raise SystemExit("pg_compliance_report answered without checks")
codes = (root / "bad-status.txt").read_text().split()
if codes != ["400", "400"]:
    raise SystemExit(f"a bad argument did not answer 400: {codes}")
for name in ("backup-bad.json", "migration-bad.json"):
    body = json.loads((root / name).read_text())
    if body.get("code") != "argument.invalid":
        raise SystemExit(f"{name} did not carry argument.invalid: {body}")
print(f"backup holds {check.get('object_count')} objects, migrations pending {migration.get('pending')}")
PYJSON
say SUCCESS "backup and migration tools answered"

"$REPO/scripts/smoke.sh" -- "$BASE"

kill -TERM "$SERVER_PID"
wait "$SERVER_PID"
SERVER_PID=""
say SUCCESS "server stopped cleanly"
say SUCCESS "rehearsal passed"

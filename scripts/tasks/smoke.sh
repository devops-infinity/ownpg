#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/smoke.sh" "$@"
shopt -s inherit_errexit

usage() {
	cat <<'USAGE'
Usage: scripts/smoke.sh -- [--help] [BASE_URL]
Call a running OwnPG server (default http://127.0.0.1:8765) and check its
health routes, the MCP handshake and tool list, the REST tool list and one
tool, the OpenAPI document, the capabilities, the agent skill, and the
Prometheus counters. When the server loads the monitoring or host group, it
also checks pg_topology, pg_backup_list, and pg_migration_status. The server
may run on another machine. It starts no server and changes nothing in the
database.
Environment:
  OWNPG_BEARER_TOKENS    the server's own value: entries separated by a semicolon,
                         each holding the token, then the grant, then a name;
                         the token of the first entry is sent
  OWNPG_PROTOCOL_VERSION the MCP revision to negotiate (default 2025-11-25)
Exit codes:
  0  every check passed
  1  a check failed
  2  the command line was wrong
USAGE
}

BASE=""
usage_error() {
	usage >&2
	say FAILED "$1"
	exit 2
}

while [[ $# -gt 0 ]]; do
	case "$1" in
	-h | --help)
		usage
		exit 0
		;;
	-*)
		usage_error "unknown option: $1"
		;;
	*)
		[[ -z "$BASE" ]] || usage_error "give at most one base URL"
		BASE="$1"
		shift
		;;
	esac
done
BASE="${BASE:-http://127.0.0.1:8765}"

command -v curl >/dev/null 2>&1 || die "curl is not installed; install it with: brew install curl"
command -v python3 >/dev/null 2>&1 || die "python3 is not installed; install it with: brew install python3"

TOKEN_HEADER=()
if [[ -n "${OWNPG_BEARER_TOKENS:-}" ]]; then
	token_entry="${OWNPG_BEARER_TOKENS%%;*}"
	token_entry="${token_entry#"${token_entry%%[![:space:]]*}"}"
	token="${token_entry%%[[:space:]]*}"
	[[ -z "$token" ]] || TOKEN_HEADER=(-H "Authorization: Bearer $token")
fi
PROTOCOL_VERSION="${OWNPG_PROTOCOL_VERSION:-2025-11-25}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

check() {
	local name="$1"
	shift
	if "$@" >/dev/null 2>&1; then
		say SUCCESS "$name"
	else
		die "$name failed against $BASE"
	fi
}

has_tool() {
	python3 - "$WORK/rest-tools.json" "$1" <<'PY'
import json
import sys

with open(sys.argv[1]) as handle:
    tools = json.load(handle).get("tools", [])
print("yes" if any(tool.get("name") == sys.argv[2] for tool in tools) else "no")
PY
}

check "healthz" curl -fsS "$BASE/healthz/live"
check "readyz" curl -fsS "$BASE/healthz/ready"

curl -fsS -X POST "$BASE/mcp" \
	"${TOKEN_HEADER[@]}" \
	-H 'content-type: application/json' \
	-H 'accept: application/json, text/event-stream' \
	-d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"$PROTOCOL_VERSION\",\"capabilities\":{},\"clientInfo\":{\"name\":\"ownpg-smoke\",\"version\":\"0\"}}}" \
	>"$WORK/initialize.json"

curl -fsS -X POST "$BASE/mcp" \
	"${TOKEN_HEADER[@]}" \
	-H 'content-type: application/json' \
	-H 'accept: application/json, text/event-stream' \
	-H "MCP-Protocol-Version: $PROTOCOL_VERSION" \
	-d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
	>"$WORK/tools.json"

curl -fsS "${TOKEN_HEADER[@]}" "$BASE/v1/tools" >"$WORK/rest-tools.json"
curl -fsS "${TOKEN_HEADER[@]}" "$BASE/v1/tools/pg_health" >"$WORK/rest-tool.json"
curl -fsS "${TOKEN_HEADER[@]}" "$BASE/v1/openapi.json" >"$WORK/openapi.json"
curl -fsS "${TOKEN_HEADER[@]}" "$BASE/v1/capabilities" >"$WORK/capabilities.json"
curl -fsS "${TOKEN_HEADER[@]}" "$BASE/v1/skill" >"$WORK/skill.md"
curl -fsS -X POST "${TOKEN_HEADER[@]}" \
	-H 'content-type: application/json' \
	-d '{}' "$BASE/v1/tools/pg_health" >"$WORK/rest-call.json"
curl -fsS "${TOKEN_HEADER[@]}" "$BASE/metrics" >"$WORK/metrics.json"
curl -fsS "${TOKEN_HEADER[@]}" "$BASE/metrics/prometheus" >"$WORK/prometheus.txt"
mkdir -p "$WORK/migrations"
chmod 700 "$WORK/migrations"
printf 'SELECT 1;\n' >"$WORK/migrations/0001_smoke.sql"
if [[ "$(has_tool pg_topology)" == yes ]]; then
	curl -fsS -X POST "${TOKEN_HEADER[@]}" \
		-H 'content-type: application/json' \
		-d '{}' "$BASE/v1/tools/pg_topology" >"$WORK/topology.json"
fi
if [[ "$(has_tool pg_backup_list)" == yes ]]; then
	curl -fsS -X POST "${TOKEN_HEADER[@]}" \
		-H 'content-type: application/json' \
		-d '{}' "$BASE/v1/tools/pg_backup_list" >"$WORK/backup-list.json"
fi
if [[ "$(has_tool pg_migration_status)" == yes ]]; then
	curl -sS -X POST "${TOKEN_HEADER[@]}" \
		-H 'content-type: application/json' \
		-d "{\"directory\":\"$WORK/migrations\"}" "$BASE/v1/tools/pg_migration_status" >"$WORK/migration.json"
fi

python3 - "$WORK" <<'PYJSON'
import json
import pathlib
import sys

root = pathlib.Path(sys.argv[1])


def load(name):
    with (root / name).open() as handle:
        return json.load(handle)


handshake = load("initialize.json")
server = handshake.get("result", {}).get("serverInfo", {})
if not server.get("version"):
    raise SystemExit("initialize answered without a server version")

listing = load("tools.json")
tools = listing.get("result", {}).get("tools", [])
if not tools:
    raise SystemExit("tools/list answered with no tools")

rest = load("rest-tools.json")
if rest.get("tool_count", 0) < 1 or not rest.get("tools"):
    raise SystemExit("GET /v1/tools answered with no tools")
names = {tool.get("name") for tool in rest["tools"]}
if "pg_health" not in names:
    raise SystemExit("GET /v1/tools does not list pg_health")

one = load("rest-tool.json")
if one.get("name") != "pg_health":
    raise SystemExit("GET /v1/tools/pg_health did not describe pg_health")

openapi = load("openapi.json")
if openapi.get("openapi") != "3.1.0":
    raise SystemExit("GET /v1/openapi.json is not OpenAPI 3.1")
if "/v1/tools/pg_health" not in openapi.get("paths", {}):
    raise SystemExit("the OpenAPI document has no pg_health path")

capabilities = load("capabilities.json")
if capabilities.get("name") != "ownpg":
    raise SystemExit("GET /v1/capabilities does not name ownpg")

skill = (root / "skill.md").read_text()
if "# OwnPG" not in skill:
    raise SystemExit("GET /v1/skill did not return the agent skill")

metrics = load("metrics.json")
if metrics.get("calls", 0) < 1:
    raise SystemExit("GET /metrics counted no calls")

prometheus = (root / "prometheus.txt").read_text()
if "# TYPE ownpg_calls_total counter" not in prometheus or "ownpg_calls_total " not in prometheus:
    raise SystemExit("GET /metrics/prometheus did not return the call counter")


def content(name):
    answer = load(name)
    if answer.get("isError") is True:
        raise SystemExit(f"{name} failed: {answer}")
    return answer.get("structuredContent") or {}


if (root / "topology.json").exists():
    topology = content("topology.json")
    if topology.get("row_count", 0) < 1:
        raise SystemExit("pg_topology answered with no rows")
if (root / "backup-list.json").exists():
    listing = content("backup-list.json")
    if "directory" not in listing:
        raise SystemExit("pg_backup_list answered without a directory")
if (root / "migration.json").exists():
    answer = load("migration.json")
    is_elsewhere = answer.get("code") == "argument.invalid" and "existing directory" in answer.get("detail", "")
    if is_elsewhere:
        print("pg_migration_status answered; the server runs on another machine or in a container and does not see the sample folder")
    elif "code" in answer:
        raise SystemExit(f"pg_migration_status failed: {answer}")
    elif content("migration.json").get("pending", 0) < 1:
        raise SystemExit("pg_migration_status did not report the sample file as pending")

call = load("rest-call.json")
if call.get("isError") is True:
    raise SystemExit(f"POST /v1/tools/pg_health failed: {call}")
if "structuredContent" not in call:
    raise SystemExit("POST /v1/tools/pg_health returned no structuredContent")

print(f"server {server['version']}, {len(tools)} MCP tools, {rest['tool_count']} REST tools")
PYJSON
say SUCCESS "mcp handshake and tools/list"
say SUCCESS "rest tools, openapi, capabilities, skill, and one call"
say SUCCESS "prometheus counters, topology, backups, and migrations where loaded"
say SUCCESS "smoke test passed against $BASE"

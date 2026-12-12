#!/usr/bin/env bash
set -Eeuo pipefail

REPO="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
source "$REPO/tools/lib.sh"
require_bash 4.4 "$REPO/tools/rehearse.sh" "$@"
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
Usage: tools/rehearse.sh [options]
Rehearse an installed OwnPG on this machine, the way the rehearsal skill says.
It installs the current checkout into a temporary directory, starts the HTTP
server on 127.0.0.1:8765 against the local PostgreSQL, runs the smoke test and
a set of CLI cases, stops the server, and removes everything it made.
Options:
  --binary <path>     rehearse this installed copy instead of installing
  --database <name>   the database to serve (default postgres)
  --user <role>       the role to connect as (default claude_dev)
  --pg-port <port>    the PostgreSQL port (default 5432)
  --skip-gate         install without running the verification gate first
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
  install:     ${BINARY:-tools/reinstall.sh --dir <temporary folder>}$([[ "$SKIP_GATE" -eq 1 ]] && printf ' --skip-gate')
  cases:       --version, --help, man, skill, completions bash, doctor, health
  smoke:       tools/smoke.sh $BASE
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
command -v curl >/dev/null 2>&1 || die "curl is not installed; install it with: brew install curl"

WORK="$(mktemp -d /tmp/ownpg-rehearsal.XXXXXX)"
mkdir -p "$WORK/home" "$WORK/config" "$WORK/data" "$WORK/state" "$WORK/cache" "$WORK/bin"
export HOME="$WORK/home"
export XDG_CONFIG_HOME="$WORK/config"
export XDG_DATA_HOME="$WORK/data"
export XDG_STATE_HOME="$WORK/state"
export XDG_CACHE_HOME="$WORK/cache"

if [[ -z "$BINARY" ]]; then
	INSTALL_ARGS=(--dir "$WORK/bin")
	[[ "$SKIP_GATE" -eq 0 ]] || INSTALL_ARGS+=(--skip-gate)
	"$REPO/tools/reinstall.sh" "${INSTALL_ARGS[@]}"
	BINARY="$WORK/bin/ownpg"
fi
[[ -x "$BINARY" ]] || die "$BINARY is not executable"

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

"$REPO/tools/smoke.sh" "$BASE"

kill -TERM "$SERVER_PID"
wait "$SERVER_PID"
SERVER_PID=""
say SUCCESS "server stopped cleanly"
say SUCCESS "rehearsal passed"

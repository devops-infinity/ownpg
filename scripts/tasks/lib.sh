#!/usr/bin/env bash

say() {
	if [[ -n "${DEVKIT_VERB:-}" ]]; then
		printf '[%s] %s\n' "$1" "$2" >&2
	else
		printf '%s [%s] %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$1" "$2" >&2
	fi
}
die() {
	say FAILED "$1"
	exit 1
}

version_at_least() {
	local have="$1" want="$2" i left right
	local -a have_parts=() want_parts=()
	[[ "$have" =~ ^[0-9]+(\.[0-9]+)*$ && "$want" =~ ^[0-9]+(\.[0-9]+)*$ ]] || return 1
	IFS=. read -r -a have_parts <<<"$have"
	IFS=. read -r -a want_parts <<<"$want"
	for i in 0 1 2; do
		left="${have_parts[i]:-0}"
		right="${want_parts[i]:-0}"
		if ((10#$left > 10#$right)); then
			return 0
		fi
		if ((10#$left < 10#$right)); then
			return 1
		fi
	done
	return 0
}

require_bash() {
	local want="$1" candidate found
	shift
	version_at_least "${BASH_VERSINFO[0]}.${BASH_VERSINFO[1]}" "$want" && return 0
	if [[ $# -gt 0 && -z "${OWNPG_BASH_REEXEC:-}" ]]; then
		for candidate in /opt/homebrew/bin/bash /usr/local/bin/bash /home/linuxbrew/.linuxbrew/bin/bash; do
			[[ -x "$candidate" && "$candidate" != "$BASH" ]] || continue
			found="$("$candidate" -c "printf '%s.%s' \"\${BASH_VERSINFO[0]}\" \"\${BASH_VERSINFO[1]}\"")" || continue
			if version_at_least "$found" "$want"; then
				OWNPG_BASH_REEXEC=1 exec "$candidate" "$@"
			fi
		done
	fi
	die "bash $want or newer is required, but $BASH is bash $BASH_VERSION; install a newer bash (for example: brew install bash)"
}

compiler_error_lines() {
	sed $'s/\x1b\\[[0-9;]*[A-Za-z]//g' -- "$1" | awk '
		/(^|[^[:alnum:]_])error(\[E[0-9]+\])?:/ { left = 6 }
		left > 0 && shown < 80 { print; shown++ }
		left > 0 { left-- }
	'
}

check_banned_words() {
	local checker="$1" terms
	shift
	if ! terms="$(python3 "$checker" --list)" || [[ -z "$terms" ]]; then
		say FAILED "no banned term came back from $checker --list"
		return 1
	fi
	if [[ $# -eq 0 ]]; then
		say FAILED "no file was named for $checker"
		return 1
	fi
	python3 "$checker" "$@"
}

report_failed_log() {
	local log="$1" errors
	errors="$(compiler_error_lines "$log")"
	if [[ -n "$errors" ]]; then
		say INFO "compiler errors in the output:"
		printf '%s\n' "$errors" >&2
	fi
	say INFO "last 40 lines of output:"
	tail -n 40 "$log" >&2
}

keep_failed_logs() {
	local from="$1" under="$2" kept
	kept="$under/$(basename -- "$from")"
	if mkdir -p -- "$under" && mv -- "$from" "$kept"; then
		printf '%s\n' "$kept"
	else
		printf '%s\n' "$from"
	fi
}

gate_passed_on_this_tree() {
	local repository="$1" record tree
	record="$(git -C "$repository" rev-parse --path-format=absolute --git-path devkit/verify-passed.json 2>/dev/null)" || return 1
	[[ -f "$record" ]] || return 1
	tree="$(git -C "$repository" status --porcelain 2>/dev/null)" || return 1
	[[ -z "$tree" ]] || return 1
	tree="$(git -C "$repository" rev-parse 'HEAD^{tree}' 2>/dev/null)" || return 1
	[[ "$(jq -r '.tree // empty' "$record" 2>/dev/null)" == "$tree" ]]
}

workspace_version() {
	awk '
		/^\[/ { section = $0 }
		section == "[workspace.package]" && /^version[[:space:]]*=/ {
			if (match($0, /"[^"]*"/)) {
				print substr($0, RSTART + 1, RLENGTH - 2)
				exit
			}
		}
	' "$1"
}

declared_rust_version() {
	awk '
		/^\[/ { section = $0 }
		section == "[workspace.package]" && /^rust-version[[:space:]]*=/ {
			if (match($0, /"[^"]*"/)) {
				print substr($0, RSTART + 1, RLENGTH - 2)
				exit
			}
		}
	' "$1"
}

installed_toolchain() {
	rustup toolchain list 2>/dev/null | awk -v wanted="$1" '$1 == wanted || index($1, wanted "-") == 1 || index($1, wanted ".") == 1 { print $1; exit }'
}

advisory_ignores() {
	awk '/^ignore = \[$/ { inside = 1; next } inside && /^\]/ { exit } inside' deny.toml |
		sed -nE 's/^[^"]*id = "(RUSTSEC-[0-9]+-[0-9]+)".*/--ignore\n\1/p'
}

target_installed() {
	local installed
	installed="$(rustup target list --installed 2>/dev/null)" || return 1
	grep -qxF -- "$1" <<<"$installed"
}

project_files() {
	git ls-files -z --cached --others --exclude-standard -- "$@"
}

orphaned_snapshots() {
	local file name stem
	while IFS= read -r -d '' file; do
		name="$(basename -- "$file" .snap)"
		name="${name##*__}"
		stem="$name"
		while ! git grep --untracked -qF -e "\"$name\"" -e "\"$stem-{" -- '*.rs'; do
			[[ "$stem" == *-* ]] || {
				printf '%s\n' "$file"
				break
			}
			stem="${stem%-*}"
		done
	done < <(project_files '*.snap')
}

test_summary_lines() {
	grep -E '^[[:space:]]*Summary \[|^test result: ok\.' -- "$1" || true
}

live_tests_enabled() {
	local dsn="${OWNPG_TEST_DSN:-}"
	if [[ -n "${dsn//[[:space:]]/}" ]]; then
		return 0
	fi
	if [[ "${OWNPG_SKIP_LIVE_TESTS:-}" == "1" ]]; then
		return 1
	fi
	die "OWNPG_TEST_DSN is not set, so the live database tests would pass without running; set it to a libpq connection string (postgresql://... or host=... user=... dbname=...) for a role that can create databases, or set OWNPG_SKIP_LIVE_TESTS=1 to skip the live tests"
}

existing_files_from_stdin() {
	local file
	while IFS= read -r -d '' file; do
		[[ -f "$file" ]] && printf '%s\0' "$file"
	done
	return 0
}

rust_comment_lines() {
	local file
	local -a files=()
	while IFS= read -r -d '' file; do
		files+=("$file")
	done < <(existing_files_from_stdin)
	[[ ${#files[@]} -gt 0 ]] || return 0
	grep -HnE '^\s*//|[[:space:]]//|(^|[[:space:]])/\*' -- "${files[@]}" || true
}

hash_comment_lines() {
	local file
	local -a files=()
	while IFS= read -r -d '' file; do
		files+=("$file")
	done < <(existing_files_from_stdin)
	[[ ${#files[@]} -gt 0 ]] || return 0
	awk 'FNR == 1 && /^#!/ { next } /^[[:space:]]*#/ { printf "%s:%d:%s\n", FILENAME, FNR, $0 }' "${files[@]}"
}

isolate_home() {
	local new_home="$1" real_home="$HOME"
	export HOME="$new_home"
	export RUSTUP_HOME="${RUSTUP_HOME:-$real_home/.rustup}"
	export CARGO_HOME="${CARGO_HOME:-$real_home/.cargo}"
}

json_version_filter() {
	local filter="." path
	for path in "$@"; do
		filter+=" | ($path) = \$version"
	done
	printf '%s\n' "$filter"
}

json_versions_match() {
	local file="$1" version="$2" filter wanted current
	shift 2
	filter="$(json_version_filter "$@")"
	wanted="$(jq -S --arg version "$version" "$filter" "$file")" || return 1
	current="$(jq -S . "$file")" || return 1
	[[ "$wanted" == "$current" ]]
}

set_json_versions() {
	local file="$1" version="$2" out="$3" filter wanted
	shift 3
	filter="$(json_version_filter "$@")"
	wanted="$(jq -S --arg version "$version" "$filter" "$file")" || return 1
	awk -v new="$version" '
		match($0, /"version"[[:space:]]*:[[:space:]]*"/) {
			head = substr($0, 1, RSTART + RLENGTH - 1)
			tail = substr($0, RSTART + RLENGTH)
			sub(/^[^"]*/, "", tail)
			print head new tail
			next
		}
		{ print }
	' "$file" >"$out" || return 1
	[[ "$(jq -S . "$out" 2>/dev/null)" == "$wanted" ]]
}

clean_build_data() {
	local repository="$1"
	shift
	python3 "$repository/scripts/tasks/clean-build-data.py" --limit-gb 40 "$@" ||
		say WARNING "the build data in $repository/target was not cleaned; the run goes on"
}

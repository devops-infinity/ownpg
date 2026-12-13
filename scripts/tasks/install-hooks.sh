#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
cd "$REPO"

source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/install-hooks.sh" "$@"
shopt -s inherit_errexit

command -v git >/dev/null 2>&1 || die "git is not on PATH"

git config core.hooksPath .githooks || die "could not set core.hooksPath; is this a git repository?"
chmod +x .githooks/pre-commit .githooks/pre-push scripts/verify.sh ||
	die "could not make the hook scripts executable"
say SUCCESS "git now runs .githooks/pre-commit and .githooks/pre-push from this repository"

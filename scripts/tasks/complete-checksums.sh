#!/usr/bin/env bash
set -Eeuo pipefail

FOLDER="${1:?usage: scripts/tasks/complete-checksums.sh FOLDER}"
cd -- "$FOLDER"
[[ -f sha256.sum ]] || {
	printf '%s/sha256.sum is missing\n' "$FOLDER" >&2
	exit 1
}

for file in *; do
	[[ -f "$file" ]] || continue
	case "$file" in
	sha256.sum | *.minisig | *.sha256 | *-dist-manifest.json) continue ;;
	esac
	awk -v name="$file" '{ listed = $2; sub(/^\*/, "", listed); if (listed == name) found = 1 } END { exit !found }' sha256.sum ||
		printf '%s *%s\n' "$(shasum -a 256 -- "$file" | awk '{ print $1 }')" "$file" >>sha256.sum
done
shasum -a 256 -c sha256.sum

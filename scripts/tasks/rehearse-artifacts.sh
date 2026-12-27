#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/rehearse-artifacts.sh" "$@"
shopt -s inherit_errexit
source "$REPO/scripts/tasks/release-lib.sh"
source "$REPO/scripts/tasks/release-build-env.sh"

PUBLIC_RELEASE_REPO="devops-infinity/ownpg-releases"
MINISIGN_PUB="${OWNPG_MINISIGN_PUB:-minisign.pub}"
DISTRIBUTION_DIR="target/distrib"
GLIBC_FLOOR=2.35
BUILT=()

usage() {
	cat <<'USAGE'
Usage: scripts/rehearse.sh artifacts

Build every file a release sends into target/distrib and test it: the archives
of the eight targets, the installers, the Homebrew formula, the npm package,
the MCPB bundles, the SBOM, the notices, the registry manifest, the checksums
of every file, and, where docker is there, the container image. The archive for this machine is unpacked, its version is checked,
and the whole end-to-end rehearsal runs with it. The version is the one the
manifests carry. Nothing is published, tagged, or pushed.

Environment:
  OWNPG_CODESIGN_IDENTITY   Developer ID Application identity for the macOS binaries
  OWNPG_NOTARY_PROFILE      notarytool keychain profile; unset skips signing with a warning
  OWNPG_WINDOWS_SIGN_CERT   PKCS#12 certificate for the Windows binaries, signed with osslsigncode
  OWNPG_WINDOWS_SIGN_PASS   the password of that certificate; unset skips signing with a warning
  OWNPG_MINISIGN_PUB        the minisign public key file name (default minisign.pub)
  OWNPG_ALLOW_PARTIAL       set to 1 to continue past a missing cross toolchain instead of stopping
USAGE
}

skip_reason() {
	if grep -qF 'tools are required to run this task, but are missing' "$1"; then
		printf 'missing cross-compile tool'
	elif grep -qE 'Cross-compilation from .* is not supported' "$1"; then
		printf 'cross-compilation is not supported'
	elif grep -qE 'linker .* not found|error: linking with .* failed|error: toolchain .* does not support|no such file or directory.*(gcc|cc1|link\.exe)' "$1"; then
		printf 'missing linker'
	elif grep -q 'failed to run custom build command for .pg_query v' "$1" && grep -qF -- '--target=aarch64-pc-windows-msvc' "$1" && grep -qF 'initializer element is not a compile-time constant' "$1"; then
		printf 'the C code of pg_query builds for it only on Windows; release-platforms.yml does that'
	else
		return 1
	fi
}

build_archives() {
	export XWIN_INCLUDE_DEBUG_SYMBOLS=true
	export_release_build_env "$REPO"
	local target log manifest reason
	local -a targets=() skipped=()
	mapfile -t targets < <(distribution_targets)
	[[ ${#targets[@]} -gt 0 ]] || die "dist plan returned no targets to build"
	say INFO "building local artifacts for: ${targets[*]}"
	for target in "${targets[@]}"; do
		log="$WORK_DIR/dist-build-$target.log"
		manifest="$WORK_DIR/dist-build-$target.json"
		use_the_older_glibc "$target"
		if CFLAGS="$(c_flags_for "$target")" XWIN_CROSS_COMPILER="$(xwin_compiler_for "$target")" dist build --tag="v$VERSION" --artifacts=local --target="$target" --no-local-paths \
			--output-format=json >"$manifest" 2>"$log"; then
			mkdir -p -- "$DISTRIBUTION_DIR"
			cp -- "$manifest" "$DISTRIBUTION_DIR/$target-dist-manifest.json"
			BUILT+=("$target")
			say SUCCESS "built $target"
		elif reason="$(skip_reason "$log")"; then
			skipped+=("$target")
			say WARNING "$target skipped ($reason); last 15 lines:"
			tail -n 15 "$log" | sed 's/^/    /'
		else
			report_failed_log "$log"
			die "$target failed to build and it does not look like a missing cross toolchain; this may be a real defect, not something safe to skip"
		fi
	done
	[[ ${#BUILT[@]} -gt 0 ]] || die "no target built; nothing to rehearse"
	if [[ ${#skipped[@]} -gt 0 ]]; then
		say WARNING "skipped target(s): ${skipped[*]}"
		say WARNING "the shell and PowerShell installers still offer every configured target, so"
		say WARNING "a user on a skipped target gets a failed download, not a clear message"
		[[ "${OWNPG_ALLOW_PARTIAL:-0}" == "1" ]] ||
			die "built ${#BUILT[@]} of ${#targets[@]} targets; install the missing cross toolchains, or set OWNPG_ALLOW_PARTIAL=1 for this run and for the release to publish this partial set on purpose"
	fi
}

record_new_archive() {
	local target="$1" archive="$2" name sum manifest
	name="$(basename -- "$archive")"
	manifest="$DISTRIBUTION_DIR/$target-dist-manifest.json"
	sum="$(shasum -a 256 -- "$archive" | awk '{ print $1 }')"
	[[ -n "$sum" ]] || die "could not read the checksum of $archive"
	printf '%s *%s\n' "$sum" "$name" >"$archive.sha256" || die "could not write $archive.sha256"
	jq --arg name "$name" --arg sum "$sum" '.artifacts[$name].checksums.sha256 = $sum' "$manifest" >"$WORK_DIR/manifest.json" ||
		die "could not put the new checksum of $name into $manifest"
	mv -- "$WORK_DIR/manifest.json" "$manifest" || die "could not replace $manifest"
}

report_program_facts() {
	local program="$1" started ended
	local -a ignores=()
	if grep -qF -- "$HOME/" "$program"; then
		say WARNING "the program holds paths of this machine under $HOME; look at them with: strings $program | grep $HOME"
	fi
	started="$(date +%s%N)"
	"$program" version >/dev/null || die "$program did not start"
	ended="$(date +%s%N)"
	[[ ! "$started$ended" =~ ^[0-9]+$ ]] ||
		say INFO "the program has $(wc -c <"$program" | tr -d ' ') bytes, and ownpg version took $(((ended - started) / 1000000)) ms"
	mapfile -t ignores < <(advisory_ignores)
	run "cargo audit bin" cargo audit --deny warnings "${ignores[@]}" bin "$program"
}

use_the_older_glibc() {
	local target="$1" compiler
	[[ "$target" == "$(host_triple)" && "$target" == *-linux-gnu ]] || return 0
	command -v cargo-zigbuild >/dev/null 2>&1 && command -v zig >/dev/null 2>&1 || return 0
	compiler="$WORK_DIR/cc-for-glibc-$GLIBC_FLOOR"
	printf '#!/usr/bin/env bash\nexec cargo-zigbuild zig cc -- -target %s.%s "$@"\n' "${target/-unknown/}" "$GLIBC_FLOOR" >"$compiler"
	chmod 0755 "$compiler"
	export "CC_${target//-/_}=$compiler"
	target="${target//-/_}"
	export "CARGO_TARGET_${target^^}_LINKER=$compiler"
}

newest_glibc_in() {
	LC_ALL=C grep -aoE 'GLIBC_[0-9]+\.[0-9]+' -- "$1" | sed 's/GLIBC_//' | sort -Vu | tail -n 1
}

check_glibc_floor() {
	local target stage needed
	for target in "$@"; do
		[[ "$target" == *-linux-gnu ]] || continue
		stage="$WORK_DIR/glibc-$target"
		mkdir -p -- "$stage"
		tar -xzf "$DISTRIBUTION_DIR/$BIN_CRATE-$target.tar.gz" -C "$stage" || die "could not unpack the archive for $target"
		needed="$(newest_glibc_in "$stage/$BIN_CRATE-$target/$BIN_CRATE")"
		version_at_least "$GLIBC_FLOOR" "$needed" ||
			die "the $target program needs glibc $needed, and a release promises $GLIBC_FLOOR; install the older compiler with: brew install zig && cargo install --locked cargo-zigbuild"
		say SUCCESS "the $target program runs on glibc $needed and newer"
	done
}

write_shell_help() {
	run "build the program for its help files" cargo build --locked -p "$BIN_CRATE"
	run "manual pages and completions" python3 "$REPO/scripts/tasks/shell-help.py" "${CARGO_TARGET_DIR:-$REPO/target}/debug/$BIN_CRATE" "$REPO"
}

test_host_archive() {
	local host target archive stage printed
	host="$(host_triple)"
	for target in "$@"; do
		[[ "$target" == "$host" ]] || continue
		archive="$DISTRIBUTION_DIR/$BIN_CRATE-$target.tar.gz"
		[[ -f "$archive" ]] || die "$archive is missing; dist did not produce the archive for $host"
		stage="$WORK_DIR/smoke-$target"
		rm -rf -- "$stage"
		mkdir -p -- "$stage"
		tar -xzf "$archive" -C "$stage" || die "could not unpack $archive for the smoke test"
		printed="$("$stage/$BIN_CRATE-$target/$BIN_CRATE" version --format json 2>&1 || true)"
		[[ "$(jq -r '.version' <<<"$printed" 2>/dev/null || true)" == "$VERSION" ]] ||
			die "the shipped $target binary prints '$printed', expected JSON with the version $VERSION"
		[[ "$printed" != *'"unknown"'* ]] ||
			die "the shipped $target binary carries an unknown build stamp: $printed"
		[[ -s "$stage/$BIN_CRATE-$target/man/$BIN_CRATE.1" && -s "$stage/$BIN_CRATE-$target/completions/$BIN_CRATE.bash" ]] ||
			die "$archive holds no manual page or no completions"
		report_program_facts "$stage/$BIN_CRATE-$target/$BIN_CRATE"
		say SUCCESS "the shipped $target archive runs and reports $VERSION"
		run "rehearse the shipped binary" bash "$REPO/scripts/tasks/rehearse.sh" --binary "$stage/$BIN_CRATE-$target/$BIN_CRATE"
		return 0
	done
	say WARNING "no archive was built for this host ($host); the shipped binary was not run here"
}

sign_macos_binaries() {
	local identity="${OWNPG_CODESIGN_IDENTITY:-}" profile="${OWNPG_NOTARY_PROFILE:-}"
	if [[ -z "$identity" || -z "$profile" ]]; then
		say WARNING "OWNPG_CODESIGN_IDENTITY or OWNPG_NOTARY_PROFILE is unset; the macOS binaries ship unsigned and Gatekeeper will warn on first run"
		return 0
	fi
	[[ "$(uname -s)" == "Darwin" ]] || die "macOS signing needs codesign and notarytool, which only exist on macOS"
	require_tools codesign
	local target archive stage
	for target in "$@"; do
		[[ "$target" == *-apple-darwin ]] || continue
		archive="$DISTRIBUTION_DIR/$BIN_CRATE-$target.tar.gz"
		[[ -f "$archive" ]] || die "$archive is missing; dist did not produce the macOS archive for $target"
		stage="$WORK_DIR/sign-$target"
		rm -rf -- "$stage"
		mkdir -p -- "$stage"
		tar -xzf "$archive" -C "$stage" || die "could not unpack $archive"
		run "codesign ($target)" codesign --sign "$identity" --timestamp --options=runtime --force "$stage/$BIN_CRATE-$target/$BIN_CRATE"
		run "codesign --verify ($target)" codesign --verify --strict --verbose=2 "$stage/$BIN_CRATE-$target/$BIN_CRATE"
		tar -czf "$archive" -C "$stage" "$BIN_CRATE-$target" || die "could not repack $archive after signing"
		record_new_archive "$target" "$archive"
		say SUCCESS "signed $target; the release sends it to Apple for notarization"
	done
}

sign_windows_binaries() {
	local cert="${OWNPG_WINDOWS_SIGN_CERT:-}" pass="${OWNPG_WINDOWS_SIGN_PASS:-}"
	if [[ -z "$cert" || -z "$pass" ]]; then
		say WARNING "OWNPG_WINDOWS_SIGN_CERT or OWNPG_WINDOWS_SIGN_PASS is unset; the Windows binaries ship unsigned and SmartScreen will warn on first run"
		return 0
	fi
	[[ -f "$cert" ]] || die "OWNPG_WINDOWS_SIGN_CERT points at $cert, which does not exist"
	require_tools osslsigncode
	local pass_file="$WORK_DIR/windows-sign.pass"
	(umask 077 && printf '%s' "$pass" >"$pass_file") || die "could not stage the signing password"
	unset OWNPG_WINDOWS_SIGN_PASS pass
	local target archive stage exe
	for target in "$@"; do
		[[ "$target" == *-pc-windows-msvc ]] || continue
		archive="$DISTRIBUTION_DIR/$BIN_CRATE-$target.zip"
		[[ -f "$archive" ]] || die "$archive is missing; dist did not produce the Windows archive for $target"
		stage="$WORK_DIR/sign-$target"
		rm -rf -- "$stage"
		mkdir -p -- "$stage"
		unzip -q "$archive" -d "$stage" || die "could not unpack $archive"
		exe="$(find "$stage" -type f -name "$BIN_CRATE.exe" | head -n 1)"
		[[ -n "$exe" ]] || die "$archive holds no $BIN_CRATE.exe"
		run "osslsigncode ($target)" osslsigncode sign -pkcs12 "$cert" -readpass "$pass_file" -n "OwnPG" -i "$RELEASE_URL_BASE" -t http://timestamp.digicert.com -in "$exe" -out "$exe.signed"
		mv -f -- "$exe.signed" "$exe" || die "could not replace $exe with the signed binary"
		run "osslsigncode verify ($target)" osslsigncode verify -in "$exe"
		rm -f -- "$archive"
		(cd "$stage" && zip -q -r "$REPO/$archive" .) || die "could not repack $archive after signing"
		record_new_archive "$target" "$archive"
		say SUCCESS "signed $target"
	done
	rm -f -- "$pass_file"
}

mcpb_platform() {
	case "$1" in
	aarch64-apple-darwin) printf 'darwin arm64\n' ;;
	x86_64-apple-darwin) printf 'darwin x64\n' ;;
	x86_64-unknown-linux-gnu) printf 'linux x64\n' ;;
	aarch64-unknown-linux-gnu) printf 'linux arm64\n' ;;
	x86_64-pc-windows-msvc) printf 'win32 x64\n' ;;
	aarch64-pc-windows-msvc) printf 'win32 arm64\n' ;;
	*) return 1 ;;
	esac
}

build_mcpb_bundles() {
	local target archive platform arch stage bundle binary
	local -a bundles=()
	for target in "$@"; do
		if ! read -r platform arch < <(mcpb_platform "$target" || true); then
			say INFO "$target has no MCPB platform; skipping the bundle"
			continue
		fi
		stage="$WORK_DIR/mcpb-$target"
		rm -rf -- "$stage"
		mkdir -p -- "$stage/bin"
		case "$platform" in
		win32)
			archive="$DISTRIBUTION_DIR/$BIN_CRATE-$target.zip"
			binary="$BIN_CRATE.exe"
			[[ -f "$archive" ]] || die "$archive is missing; dist did not produce the Windows archive for $target"
			unzip -q -o -j "$archive" "$binary" -d "$stage/bin" || die "could not extract $binary from $archive"
			;;
		*)
			archive="$DISTRIBUTION_DIR/$BIN_CRATE-$target.tar.gz"
			binary="$BIN_CRATE"
			[[ -f "$archive" ]] || die "$archive is missing; dist did not produce the archive for $target"
			tar -xzf "$archive" -C "$stage/bin" --strip-components=1 "$BIN_CRATE-$target/$binary" || die "could not extract $binary from $archive"
			chmod 0755 "$stage/bin/$binary"
			;;
		esac
		jq --arg version "$VERSION" --arg platform "$platform" --arg entry "bin/$binary" \
			'.version = $version | .compatibility.platforms = [$platform] | .server.entry_point = $entry | .server.mcp_config.command = ("${__dirname}/" + $entry)' \
			"$MCPB_MANIFEST" >"$stage/manifest.json" || die "could not write the manifest for $target"
		run "mcpb validate ($target)" mcpb validate "$stage/manifest.json"
		bundle="$DISTRIBUTION_DIR/$BIN_CRATE-$VERSION-$platform-$arch.mcpb"
		run "mcpb pack ($target)" mcpb pack "$stage" "$bundle"
		[[ -f "$bundle" ]] || die "mcpb did not write $bundle"
		bundles+=("$bundle")
	done
	[[ ${#bundles[@]} -gt 0 ]] || die "no MCPB bundle was built"
	say SUCCESS "built ${#bundles[@]} MCPB bundle(s)"
}

write_sbom() {
	local file
	run "cargo cyclonedx" cargo cyclonedx --format xml --spec-version 1.7
	mkdir -p -- "$DISTRIBUTION_DIR"
	while IFS= read -r file; do
		if [[ "$(basename -- "$file")" == "$BIN_CRATE.cdx.xml" ]]; then
			mv -- "$file" "$DISTRIBUTION_DIR/$BIN_CRATE.cdx.xml" ||
				die "could not place $BIN_CRATE.cdx.xml next to the archives"
		else
			mv -- "$file" "$WORK_DIR/$(basename -- "$file")" ||
				die "could not move $file out of the source tree"
		fi
	done < <(find crates -name '*.cdx.xml' -type f)
	[[ -f "$DISTRIBUTION_DIR/$BIN_CRATE.cdx.xml" ]] ||
		die "$DISTRIBUTION_DIR/$BIN_CRATE.cdx.xml was not generated"
}

write_registry_manifest() {
	local bundle name sha packages
	packages="$(jq -c --arg version "$VERSION" '.packages | map(select(.registryType == "cargo") | .version = $version)' "$REGISTRY_MANIFEST")"
	shopt -s nullglob
	for bundle in "$DISTRIBUTION_DIR"/*.mcpb; do
		name="$(basename "$bundle")"
		sha="$(shasum -a 256 "$bundle" | awk '{print $1}')"
		packages="$(jq -c --arg version "$VERSION" --arg url "https://github.com/$PUBLIC_RELEASE_REPO/releases/download/v$VERSION/$name" --arg sha "$sha" \
			'. + [{registryType: "mcpb", identifier: $url, version: $version, fileSha256: $sha, transport: {type: "stdio"}}]' <<<"$packages")"
	done
	shopt -u nullglob
	jq --arg version "$VERSION" --argjson packages "$packages" '.version = $version | .packages = $packages' "$REGISTRY_MANIFEST" >"$DISTRIBUTION_DIR/$REGISTRY_MANIFEST" || die "could not write the filled $REGISTRY_MANIFEST"
	say SUCCESS "$DISTRIBUTION_DIR/$REGISTRY_MANIFEST carries $VERSION and $(jq '.packages | length' "$DISTRIBUTION_DIR/$REGISTRY_MANIFEST") package entries"
}

place_public_key() {
	if [[ -f "$MINISIGN_PUB" ]]; then
		cp -- "$MINISIGN_PUB" "$DISTRIBUTION_DIR/minisign.pub" || die "could not place the minisign public key next to the checksums"
		say SUCCESS "minisign.pub ships next to the checksums"
	else
		say WARNING "$MINISIGN_PUB is missing; users get a signature they cannot check until the public key is committed at the repository root"
	fi
}

build_container_image() {
	local image="$BIN_CRATE-rehearsal:$VERSION" printed
	if ! command -v docker >/dev/null 2>&1; then
		say WARNING "docker is not installed, so the container image was not built or tested here"
		return 0
	fi
	run "container image" docker buildx build --platform linux/amd64 \
		--build-arg OWNPG_VERSION="$VERSION" \
		--build-arg OWNPG_BUILD_COMMIT="$(git rev-parse HEAD)" \
		--build-arg SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)" \
		-t "$image" --load .
	printed="$(docker run --rm --platform linux/amd64 "$image" version --format json 2>&1 || true)"
	[[ "$(jq -r '.version' <<<"$printed" 2>/dev/null || true)" == "$VERSION" ]] ||
		die "the container image prints '$printed', expected JSON with the version $VERSION"
	say SUCCESS "the container image starts and reports $VERSION"
}

on_exit() {
	close_work_folder "$?"
}

case "${1:-}" in
"") ;;
-h | --help)
	usage
	exit 0
	;;
*)
	usage
	die "unknown option: $1"
	;;
esac

cd "$REPO"
trap 'on_error $?' ERR
trap on_exit EXIT
make_work_folder
say INFO "repository $REPO"

step "pre-flight"
require_tools git cargo jq awk shasum unzip tar python3 cargo-about cargo-auditable cargo-cyclonedx dist mcpb
check_distribution_version
require_llvm_tools
load_current_version
VERSION="$CURRENT_VERSION"
say INFO "the manifests carry $VERSION"

step "third-party notices"
write_attribution

step "manual pages and completions"
write_shell_help

step "container image"
build_container_image

step "archives"
rm -rf -- "$DISTRIBUTION_DIR"
build_archives
check_glibc_floor "${BUILT[@]}"

step "binary signatures"
sign_macos_binaries "${BUILT[@]}"
sign_windows_binaries "${BUILT[@]}"

step "bundles, installers, and checksums"
build_mcpb_bundles "${BUILT[@]}"
run "dist build --artifacts=global" dist build --tag="v$VERSION" --artifacts=global --no-local-paths
run "help files in the Homebrew formula" python3 "$REPO/scripts/tasks/complete-formula.py" "$DISTRIBUTION_DIR/$BIN_CRATE.rb"
write_sbom
cp -- "$ATTRIBUTION" "$DISTRIBUTION_DIR/" || die "could not place $ATTRIBUTION next to the archives"
place_public_key
write_registry_manifest
run "checksums of every file" bash "$REPO/scripts/tasks/complete-checksums.sh" "$DISTRIBUTION_DIR"

step "the archive for this machine"
test_host_archive "${BUILT[@]}"

say SUCCESS "built and tested $VERSION for ${#BUILT[@]} targets in $DISTRIBUTION_DIR"

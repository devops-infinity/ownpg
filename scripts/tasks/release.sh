#!/usr/bin/env bash
set -Eeuo pipefail

REPO="${DEVKIT_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)}"
source "$REPO/scripts/tasks/lib.sh"
require_bash 4.4 "$REPO/scripts/tasks/release.sh" "$@"
shopt -s inherit_errexit
source "$REPO/scripts/tasks/release-lib.sh"

PUBLIC_RELEASE_REPO="devops-infinity/ownpg-releases"
DISTRIBUTION_DIR="target/distrib"
SIGNATURE="target/release-signature/sha256.sum.minisig"
PROPAGATE_TRIES=30
PROPAGATE_WAIT=10
PROPAGATE_JITTER=5
IRREVERSIBLE=0
UPLOADED=0
PUSHED=0
FINISHED=0

usage() {
	cat <<'USAGE'
Usage: scripts/release.sh cut --dry-run -- --version X.Y.Z [--branch NAME]
       scripts/release.sh resume --dry-run -- --version X.Y.Z [--branch NAME]

Both reach public registries, so --dry-run prints a plan first, and the
command it gives with --approve runs that plan once. That approval and the
exact version are the confirmation. The other steps have their own help:
scripts/release.sh prepare, rehearsal, yank, and unyank.

  --version X.Y.Z  the exact version, which the manifests and the changelog
                   already carry
  --resume         finish a release that stopped part way: every step that
                   already happened (a crate on crates.io, the tag, a GitHub
                   release, the npm version) is checked and skipped; the resume
                   step adds it
  --branch NAME    release from this branch instead of main, for a hotfix cut
                   from a release tag (the branch must exist on the remote)
  -h, --help       show this

The order before a cut: scripts/release.sh prepare on a branch, the commit and
the merge, then scripts/verify.sh and scripts/rehearse.sh on that commit. The
rehearsal builds and tests every file in target/distrib, and the cut sends
those files and no others.

Release order: ownpg-core is published before ownpg, because the binary
depends on the library. Nothing is tagged or pushed until both crates are on
crates.io. The GitHub release is created after the tag is pushed, on this
repository and again on the public devops-infinity/ownpg-releases repository
the installer scripts, the Homebrew formula, the npm package, and
cargo-binstall actually resolve against.

The script commits nothing. It pushes the branch only when the local branch is
ahead of the remote one, and the tag.

Environment:
  OWNPG_MINISIGN_KEY        the minisign secret key (default ~/.minisign/minisign.key)
  OWNPG_CODESIGN_IDENTITY   set when the rehearsal signed the macOS binaries
  OWNPG_NOTARY_PROFILE      notarytool keychain profile that sends them to Apple
  OWNPG_HOMEBREW_TAP        the tap repository (default devops-infinity/homebrew-tap)
  OWNPG_SKIP_TAP            set to 1 to leave the formula in target/distrib instead of pushing it
  OWNPG_SKIP_NPM            set to 1 to leave the npm package in target/distrib instead of publishing it
  OWNPG_SKIP_CONTAINER      set to 1 to skip pushing the container image
  OWNPG_ALLOW_PARTIAL       set to 1 to publish a rehearsed set that lacks a target
  CARGO_REGISTRY_TOKEN      the crates.io API token, when cargo login has not stored one
USAGE
}

print_manual_finish() {
	say INFO "by hand it is:"
	if [[ $PUSHED -eq 0 ]]; then
		printf '  git tag %s v%s -m "OwnPG v%s"\n' "$(tag_flag)" "$VERSION" "$VERSION" >&2
		printf '  git push %s v%s\n' "$REMOTE" "$VERSION" >&2
	fi
	printf '  gh release create v%s <the files under %s and %s> --title "OwnPG %s" --notes-file <notes-file>\n' "$VERSION" "$DISTRIBUTION_DIR" "$SIGNATURE" "$VERSION" >&2
	printf '  gh release create v%s <the same files> --repo %s --title "OwnPG %s" --notes-file <notes-file>\n' "$VERSION" "$PUBLIC_RELEASE_REPO" "$VERSION" >&2
}

on_exit() {
	local status=$?
	if [[ $IRREVERSIBLE -eq 1 && $FINISHED -eq 0 ]]; then
		say WARNING "$VERSION is partly published, and a published crate cannot be replaced"
		print_manual_finish
		printf '[RESUME] %s\n' "$(resume_command)" >&2
	fi
	close_work_folder "$status"
}

require_prepared_release() {
	local fix="run scripts/release.sh prepare -- --version $VERSION on a branch, bring that commit to $BRANCH, then run scripts/verify.sh and scripts/rehearse.sh there"
	[[ "$VERSION" == "$CURRENT_VERSION" ]] ||
		die "the manifests on $BRANCH carry $CURRENT_VERSION, not $VERSION; $fix"
	[[ -f "$CHANGELOG" ]] || return 0
	grep -qF "## [$VERSION]" "$CHANGELOG" ||
		die "$CHANGELOG has no [$VERSION] section; $fix"
	grep -qF "[$VERSION]: " "$CHANGELOG" ||
		die "$CHANGELOG has no [$VERSION] link; $fix"
}

require_tag_on_this_commit() {
	local tagged
	tagged="$(git rev-parse -q --verify "refs/tags/v$VERSION^{commit}")" || return 0
	[[ "$tagged" == "$(git rev-parse HEAD)" ]] ||
		die "tag v$VERSION names another commit than the one checked out, so these files would ship under the wrong tag; release from the tagged commit with --branch"
}

require_rehearsed_files() {
	local file target
	local -a targets=() absent=()
	for file in sha256.sum "$REGISTRY_MANIFEST" "$BIN_CRATE.rb" "$BIN_CRATE-npm-package.tar.gz"; do
		[[ -f "$DISTRIBUTION_DIR/$file" ]] || die "$DISTRIBUTION_DIR/$file is missing; run scripts/rehearse.sh"
	done
	[[ "$(jq -r '.version' "$DISTRIBUTION_DIR/$REGISTRY_MANIFEST")" == "$VERSION" ]] ||
		die "the rehearsed files are not $VERSION; run scripts/rehearse.sh on this commit"
	mapfile -t targets < <(distribution_targets)
	[[ ${#targets[@]} -gt 0 ]] || die "dist plan returned no targets"
	for target in "${targets[@]}"; do
		[[ -f "$DISTRIBUTION_DIR/$target-dist-manifest.json" ]] || absent+=("$target")
	done
	if [[ ${#absent[@]} -gt 0 ]]; then
		say WARNING "the rehearsal built no files for: ${absent[*]}"
		[[ "${OWNPG_ALLOW_PARTIAL:-0}" == "1" ]] ||
			die "install the missing cross toolchains and rehearse again, or set OWNPG_ALLOW_PARTIAL=1 to publish this partial set on purpose"
		[[ "${OWNPG_SKIP_TAP:-0}" == "1" && "${OWNPG_SKIP_NPM:-0}" == "1" ]] ||
			die "the Homebrew formula and the npm package name every target, so they fail for users of the absent ones; set OWNPG_SKIP_TAP=1 and OWNPG_SKIP_NPM=1, and send both after release-platforms.yml has filled the release"
	fi
	say SUCCESS "$DISTRIBUTION_DIR holds $VERSION for $((${#targets[@]} - ${#absent[@]})) of ${#targets[@]} targets"
}

notarize_macos_binaries() {
	local identity="${OWNPG_CODESIGN_IDENTITY:-}" profile="${OWNPG_NOTARY_PROFILE:-}"
	[[ -n "$identity" && -n "$profile" ]] || return 0
	require_tools codesign xcrun ditto
	local archive target stage zip
	for archive in "$DISTRIBUTION_DIR/$BIN_CRATE"-*-apple-darwin.tar.gz; do
		[[ -f "$archive" ]] || continue
		target="$(basename -- "$archive" .tar.gz)"
		stage="$WORK_DIR/notarize-$target"
		mkdir -p -- "$stage"
		tar -xzf "$archive" -C "$stage" || die "could not unpack $archive"
		run "codesign --verify ($target)" codesign --verify --strict --verbose=2 "$stage/$target/$BIN_CRATE"
		zip="$WORK_DIR/$target.zip"
		run "ditto ($target)" ditto -c -k --keepParent "$stage/$target/$BIN_CRATE" "$zip"
		run "notarytool submit ($target)" xcrun notarytool submit "$zip" --keychain-profile "$profile" --wait
		say SUCCESS "notarized $target"
	done
}

tag_flag() {
	if [[ -n "$(git config --get user.signingkey || true)" ]]; then
		printf -- '-s'
	else
		printf -- '-a'
	fi
}

sign_checksums() {
	local sums="$DISTRIBUTION_DIR/sha256.sum"
	mkdir -p -- "$(dirname -- "$SIGNATURE")"
	rm -f -- "$SIGNATURE"
	STEP="minisign -S -m $sums"
	minisign -S -m "$sums" -x "$SIGNATURE" -s "$MINISIGN_KEY" -t "OwnPG $VERSION" ||
		die "minisign failed; the key must have no password, because a release has no terminal to ask for one"
	[[ -f "$SIGNATURE" ]] || die "minisign did not write $SIGNATURE"
	say SUCCESS "signed $sums"
}

publish_crate() {
	local name="$1" log="$WORK_DIR/publish-$1.log" code=0
	STEP="publish $name"
	say INFO "publishing $name $VERSION"
	cargo publish -p "$name" --locked --color=never >"$log" 2>&1 || code=$?
	if [[ $code -ne 0 ]]; then
		if grep -qiE 'already exists|already uploaded|already been uploaded' "$log"; then
			say WARNING "$name $VERSION is already on crates.io, continuing"
			return 0
		fi
		if published_already "$name"; then
			IRREVERSIBLE=1
			say WARNING "$name $VERSION did reach crates.io despite the failure"
		elif [[ $UPLOADED -eq 0 && $LIB_PUBLISHED -eq 0 ]]; then
			IRREVERSIBLE=0
			say INFO "$name $VERSION did not reach crates.io; nothing was published"
		fi
		report_failed_log "$log"
		die "publishing $name failed (exit $code)"
	fi
	UPLOADED=1
	say SUCCESS "published $name $VERSION"
}

wait_for_crate() {
	local name="$1" tries=0 started=$SECONDS
	say INFO "waiting for $name $VERSION to show up on crates.io"
	while [[ $tries -lt $PROPAGATE_TRIES ]]; do
		fetch_crate "$name"
		if [[ "$CRATE_HTTP_STATUS" == "200" ]] && crate_has_version "$VERSION"; then
			say SUCCESS "$name $VERSION is live"
			return 0
		fi
		tries=$((tries + 1))
		sleep "$((PROPAGATE_WAIT + RANDOM % PROPAGATE_JITTER))"
	done
	die "$name $VERSION did not appear after $((SECONDS - started))s; publish $BIN_CRATE by hand once it does"
}

publish_homebrew_formula() {
	local tap="${OWNPG_HOMEBREW_TAP:-devops-infinity/homebrew-tap}" formula="$DISTRIBUTION_DIR/$BIN_CRATE.rb" clone
	if [[ "${OWNPG_SKIP_TAP:-0}" == "1" ]]; then
		say INFO "OWNPG_SKIP_TAP=1; the formula stays at $formula"
		return 0
	fi
	[[ -f "$formula" ]] || die "$formula is missing; dist did not write the Homebrew formula"
	clone="$WORK_DIR/homebrew-tap"
	rm -rf -- "$clone"
	run "gh repo clone $tap" gh repo clone "$tap" "$clone" -- --quiet --depth 1
	mkdir -p -- "$clone/Formula"
	cp -- "$formula" "$clone/Formula/$BIN_CRATE.rb" || die "could not copy the formula into the tap"
	if git -C "$clone" diff --quiet -- "Formula/$BIN_CRATE.rb" && [[ -z "$(git -C "$clone" status --porcelain -- "Formula/$BIN_CRATE.rb")" ]]; then
		say INFO "the tap already carries this formula"
		return 0
	fi
	git -C "$clone" add -- "Formula/$BIN_CRATE.rb" || die "could not stage the formula"
	git -C "$clone" -c user.name="$(git config user.name)" -c user.email="$(git config user.email)" commit --quiet -m "$BIN_CRATE $VERSION" || die "could not commit the formula"
	run "git push ($tap)" git -C "$clone" push --quiet origin HEAD
	say SUCCESS "formula pushed to $tap"
}

publish_npm_package() {
	local package="$DISTRIBUTION_DIR/$BIN_CRATE-npm-package.tar.gz"
	if [[ "${OWNPG_SKIP_NPM:-0}" == "1" ]]; then
		say INFO "OWNPG_SKIP_NPM=1; the npm package stays at $package"
		return 0
	fi
	[[ -f "$package" ]] || die "$package is missing; dist did not write the npm package"
	local package_name log
	package_name="$(tar -xOzf "$package" package/package.json | jq -r '.name')" ||
		die "could not read the package name from $package"
	if [[ "$(npm view "$package_name@$VERSION" version --color=false 2>/dev/null || true)" == "$VERSION" ]]; then
		say INFO "$package_name $VERSION is already on npm"
		return 0
	fi
	STEP="npm publish"
	log="$(log_path_for "npm publish")"
	if ! npm publish "$package" --access public >"$log" 2>&1; then
		grep -q 'EOTP' "$log" &&
			die "npm wants a one-time password for $package_name; ~/.npmrc needs a publish token that bypasses 2FA, or finish by hand with: npm publish $package --access public"
		report_failed_log "$log"
		die "npm publish failed for $package_name $VERSION"
	fi
	say SUCCESS "npm package published"
}

publish_container_image() {
	local image="ghcr.io/devops-infinity/$BIN_CRATE" log
	if [[ "${OWNPG_SKIP_CONTAINER:-0}" == "1" ]]; then
		say INFO "OWNPG_SKIP_CONTAINER=1; no container image is pushed"
		return 0
	fi
	if ! command -v docker >/dev/null 2>&1; then
		say WARNING "docker is not installed, so no container image was pushed; run the build on a host that has docker, or set OWNPG_SKIP_CONTAINER=1 to silence this"
		return 0
	fi
	STEP="container image"
	log="$(log_path_for "container image")"
	if ! docker buildx build --platform linux/amd64 \
		--build-arg OWNPG_VERSION="$VERSION" \
		--build-arg OWNPG_BUILD_COMMIT="$(git rev-parse HEAD)" \
		--build-arg SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)" \
		-t "$image:$VERSION" --push . >"$log" 2>&1; then
		report_failed_log "$log"
		die "the container image push failed for $image:$VERSION; run docker login ghcr.io and retry, or set OWNPG_SKIP_CONTAINER=1"
	fi
	[[ "$(docker run --rm --pull always --platform linux/amd64 "$image:$VERSION" version --format json 2>>"$log" | jq -r '.version' 2>/dev/null || true)" == "$VERSION" ]] ||
		die "the image $image:$VERSION does not start with this version, so latest still names the earlier image; look at the image before you go on"
	if ! docker buildx imagetools create -t "$image:latest" "$image:$VERSION" >>"$log" 2>&1; then
		report_failed_log "$log"
		die "$image:$VERSION is public, and latest could not be moved to it; run: docker buildx imagetools create -t $image:latest $image:$VERSION"
	fi
	say SUCCESS "container image published to $image:$VERSION and $image:latest"
}

release_notes_from_git() {
	local previous
	previous="$(git describe --tags --abbrev=0 --match 'v[0-9]*' HEAD^ 2>/dev/null || true)"
	if [[ -n "$previous" ]]; then
		git log --no-merges --format='- %s' "$previous..HEAD"
	else
		git log --no-merges --format='- %s'
	fi
}

publish_github_release() {
	local target_repository="$1"
	local -a repository_flag=()
	[[ -z "$target_repository" ]] || repository_flag=(--repo "$target_repository")
	local where="${target_repository:-this repository}"

	local -a assets=()
	local notes="$WORK_DIR/release-notes.md"
	shopt -s nullglob
	local -a distribution_files=("$DISTRIBUTION_DIR"/* "$SIGNATURE")
	shopt -u nullglob
	for distribution_file in "${distribution_files[@]}"; do
		[[ -f "$distribution_file" && "$distribution_file" != *-dist-manifest.json ]] && assets+=("$distribution_file")
	done
	[[ ${#assets[@]} -gt 0 ]] || die "$DISTRIBUTION_DIR has no files; nothing to upload"

	local problem
	if [[ -f "$CHANGELOG" ]]; then
		if problem="$(changelog_section_problem)"; then
			die "$CHANGELOG: $problem; fix it by hand before the release notes can be trusted"
		fi
		changelog_section >"$notes"
	else
		release_notes_from_git >"$notes"
		grep -q '[^[:space:]]' "$notes" || die "no commits since the previous tag; nothing to write into the release notes"
	fi

	local view="$WORK_DIR/gh-view-${target_repository//\//-}.txt" view_err="$WORK_DIR/gh-view-${target_repository//\//-}.err"
	if gh release view "v$VERSION" "${repository_flag[@]}" --json assets --jq '.assets[].name' >"$view" 2>"$view_err"; then
		local name
		local -a have_names=() want_names=()
		while IFS= read -r name; do
			[[ -n "$name" ]] && have_names+=("$name")
		done < <(sort "$view")
		while IFS= read -r name; do
			[[ -n "$name" ]] && want_names+=("$name")
		done < <(printf '%s\n' "${assets[@]##*/}" | sort)
		local -a absent_names=()
		local -A is_there=()
		for name in "${have_names[@]}"; do
			is_there["$name"]=1
		done
		for name in "${want_names[@]}"; do
			[[ -n "${is_there["$name"]:-}" ]] || absent_names+=("$name")
		done
		if [[ ${#absent_names[@]} -eq 0 ]]; then
			say WARNING "GitHub release v$VERSION on $where already holds a file under every name built here, so its ${#have_names[@]} files stay as they are"
			return 0
		fi
		say WARNING "GitHub release v$VERSION on $where exists and lacks: ${absent_names[*]}"
		say INFO "  on the release: ${have_names[*]:-none}"
		say INFO "  built here:     ${want_names[*]}"
		if [[ $RESUME_REQUESTED -eq 1 ]]; then
			run "gh release upload v$VERSION on $where" gh release upload "v$VERSION" "${assets[@]}" "${repository_flag[@]}" --clobber
			say SUCCESS "GitHub release v$VERSION on $where now carries the full set built here, checksums and signature included"
			return 0
		fi
		die "refusing to leave a mismatched release in place on $where; settle it with 'gh release upload v$VERSION \$(find $DISTRIBUTION_DIR $SIGNATURE -maxdepth 1 -type f) ${repository_flag[*]} --clobber' or delete v$VERSION there and rerun"
	elif ! grep -qi 'release not found\|not found' "$view_err"; then
		report_failed_log "$view_err"
		die "could not ask $where whether v$VERSION already exists; not creating a release blind"
	fi

	local label="gh release create v$VERSION on $where"
	local log
	log="$(log_path_for "$label")"
	run "$label" gh release create "v$VERSION" "${assets[@]}" "${repository_flag[@]}" \
		--title "OwnPG $VERSION" --notes-file "$notes"
	local release_url
	release_url="$(grep -oE 'https://github\.com/[^[:space:]]+/releases/tag/[^[:space:]]+' "$log" | tail -n 1 || true)"
	[[ -z "$release_url" ]] || say SUCCESS "release page: $release_url"
}

WORDS=()
for word in "$@"; do
	case "$word" in
	--resume) RESUME_REQUESTED=1 ;;
	--major | --minor | --patch) die "$word names a new version, so it belongs to scripts/release.sh prepare; this step needs the exact version: --version X.Y.Z" ;;
	*) WORDS+=("$word") ;;
	esac
done
read_release_words "${WORDS[@]}"
if [[ $RESUME_REQUESTED -eq 1 ]]; then
	require_approval "resume --dry-run -- --version $VERSION"
else
	require_approval "cut --dry-run -- --version $VERSION"
fi

cd "$REPO"
trap 'on_error $?' ERR
trap on_exit EXIT
make_work_folder
say INFO "repository $REPO"

step "pre-flight"
require_release_tools git cargo curl jq awk tar cargo-semver-checks dist gh minisign
require_level_branch
require_release_accounts
check_distribution_version
load_current_version
require_prepared_release
require_tag_on_this_commit
require_rehearsed_files
check_registry_state
[[ $LIB_PUBLISHED -eq 0 ]] || IRREVERSIBLE=1

step "public API"
check_semver

step "packaging proof"
if [[ $LIB_PUBLISHED -eq 1 ]]; then
	say INFO "$LIB_CRATE $VERSION is already on crates.io, so its packaging proof is skipped"
else
	run "cargo publish --dry-run -p $LIB_CRATE" cargo publish --dry-run -p "$LIB_CRATE" --locked --color=never
fi

step "release-profile rebuild"
run "scripts/install.sh --skip-gate" "$REPO/scripts/install.sh" -- --skip-gate

step "signatures"
sign_checksums
notarize_macos_binaries

step "what goes out"
say INFO "this publishes and pushes:"
say INFO "  $LIB_CRATE $VERSION to crates.io"
say INFO "  $BIN_CRATE $VERSION to crates.io, after the library is live"
say INFO "  tag v$VERSION ($(tag_flag)) pushed to $REMOTE; no commit is made"
say INFO "  a GitHub release v$VERSION carrying the rehearsed files and the signature, here and on $PUBLIC_RELEASE_REPO"
say INFO "  the Homebrew formula pushed to ${OWNPG_HOMEBREW_TAP:-devops-infinity/homebrew-tap} and the npm package published, unless OWNPG_SKIP_TAP or OWNPG_SKIP_NPM is 1"
say INFO "  the container image, unless OWNPG_SKIP_CONTAINER is 1"

step "publish"
IRREVERSIBLE=1
if [[ $LIB_PUBLISHED -eq 1 ]]; then
	say INFO "$LIB_CRATE $VERSION is already on crates.io, skipping its upload"
else
	publish_crate "$LIB_CRATE"
	wait_for_crate "$LIB_CRATE"
fi
if [[ $BIN_PUBLISHED -eq 1 ]]; then
	say INFO "$BIN_CRATE $VERSION is already on crates.io, skipping its upload"
else
	run "packaging proof for $BIN_CRATE" cargo publish --dry-run --locked -p "$BIN_CRATE"
	publish_crate "$BIN_CRATE"
	wait_for_crate "$BIN_CRATE"
fi

step "tag and push"
if git rev-parse -q --verify "refs/tags/v$VERSION" >/dev/null; then
	say WARNING "tag v$VERSION already exists, leaving it alone"
else
	git tag "$(tag_flag)" "v$VERSION" -m "OwnPG v$VERSION" || die "tagging v$VERSION failed"
	say SUCCESS "tagged v$VERSION"
fi
if [[ "$(git rev-parse HEAD)" == "$(git rev-parse "$REMOTE/$BRANCH")" ]]; then
	say INFO "$BRANCH is level with $REMOTE/$BRANCH, so only the tag is pushed"
else
	git push "$REMOTE" "$BRANCH" ||
		die "pushing $BRANCH failed; finish with: git push $REMOTE $BRANCH && git push $REMOTE v$VERSION"
fi
git push "$REMOTE" "v$VERSION" || die "pushing the tag failed; finish with: git push $REMOTE v$VERSION"
PUSHED=1
say SUCCESS "pushed v$VERSION"

step "GitHub Release"
publish_github_release ""
publish_github_release "$PUBLIC_RELEASE_REPO"

step "Homebrew tap"
publish_homebrew_formula

step "npm package"
publish_npm_package

step "container image"
publish_container_image

FINISHED=1
clean_build_data "$REPO"
say HINT "publish to the MCP Registry by hand: cd $DISTRIBUTION_DIR, export MCP_GITHUB_TOKEN with a classic token that has only read:org, run mcp-publisher login github and mcp-publisher publish, then unset it; the browser login grants only your personal namespace"
say SUCCESS "released $VERSION"

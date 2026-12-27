#!/usr/bin/env bash

path_maps() {
	local prefix="$1" repository="$2"
	printf '%s=%s=/ownpg\n' "$prefix" "$repository"
	printf '%s=%s=/cargo\n' "$prefix" "${CARGO_HOME:-$HOME/.cargo}"
	printf '%s=%s=/rustup\n' "$prefix" "${RUSTUP_HOME:-$HOME/.rustup}"
}

export_release_build_env() {
	local repository="$1" map
	while IFS= read -r map; do
		RUSTFLAGS="${RUSTFLAGS:-} $map"
	done < <(path_maps --remap-path-prefix "$repository")
	export RUSTFLAGS
	SOURCE_DATE_EPOCH="$(git -C "$repository" log -1 --format=%ct)"
	export SOURCE_DATE_EPOCH
	export AARCH64_UNKNOWN_LINUX_MUSL_JEMALLOC_SYS_WITH_LG_PAGE=16
}

c_flags_for() {
	local maps
	maps="-ffile-prefix-map=$REPO=/ownpg -ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}=/cargo"
	case "$1" in
	aarch64-pc-windows-msvc) printf -- '-Wno-error=incompatible-pointer-types -D_mm_pause=__builtin_arm_yield -U__ARM_NEON %s' "$maps" ;;
	*-pc-windows-msvc) printf -- "-Wno-error=incompatible-pointer-types '/clang:-iquote%s'" "$REPO/scripts/tasks/windows-include" ;;
	*) printf -- '%s' "$maps" ;;
	esac
}

xwin_compiler_for() {
	case "$1" in
	aarch64-pc-windows-msvc) printf 'clang' ;;
	*) printf 'clang-cl' ;;
	esac
}

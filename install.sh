#!/usr/bin/env bash
set -euo pipefail

# Build and install static musl binaries for both amd64 and aarch64 into $INSTALL_DIR (default: ~/bin).
SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
INSTALL_DIR="${INSTALL_DIR:-$HOME/bin}"
TARGET_DIR="${CARGO_TARGET_DIR:-$SCRIPT_DIR/target}"
BIN_NAME="bubblent"

CLEANUP_STAGING=""
cleanup() {
	if [[ -n "$CLEANUP_STAGING" ]]; then
		rm -f -- "$CLEANUP_STAGING"
	fi
}
trap cleanup EXIT

host_arch() {
	case "$(uname -m)" in
		x86_64 | amd64)
			printf 'amd64\n'
			;;
		aarch64 | arm64)
			printf 'aarch64\n'
			;;
		*)
			printf 'install.sh: unsupported host architecture: %s\n' "$(uname -m)" >&2
			exit 1
			;;
	esac
}

install_executable() {
	local src=$1
	local dest=$2

	CLEANUP_STAGING=$(mktemp -- "${dest}.tmp.XXXXXX")
	install -m 0755 -- "$src" "$CLEANUP_STAGING"
	if [[ ${3:-} == --no-clobber ]]; then
		ln -T -- "$CLEANUP_STAGING" "$dest"
		cleanup
	else
		mv -fT -- "$CLEANUP_STAGING" "$dest"
	fi
	CLEANUP_STAGING=""
}

declare -A TARGETS=(
	[amd64]="x86_64-unknown-linux-musl"
	[aarch64]="aarch64-unknown-linux-musl"
)

current_arch=$(host_arch)
wrapper="$SCRIPT_DIR/wrapper.sh"

new_wrappers=()
for name in agy antigravity; do
	dest="$INSTALL_DIR/$name"
	if [[ ! -e "$dest" && ! -L "$dest" ]]; then
		new_wrappers+=("$dest")
	elif [[ ! -f "$dest" || ! -x "$dest" ]] || ! cmp -s -- "$wrapper" "$dest"; then
		printf 'install.sh: refusing to replace %s; choose a different INSTALL_DIR\n' "$dest" >&2
		exit 1
	fi
done

for arch in amd64 aarch64; do
	cargo build --release \
		--manifest-path "$SCRIPT_DIR/Cargo.toml" \
		--target-dir "$TARGET_DIR" \
		--target "${TARGETS[$arch]}"
done

mkdir -p -- "$INSTALL_DIR"

for arch in amd64 aarch64; do
	install_executable \
		"$TARGET_DIR/${TARGETS[$arch]}/release/$BIN_NAME" \
		"$INSTALL_DIR/$BIN_NAME-$arch"
done

ln -sfnT -- "$BIN_NAME-$current_arch" "$INSTALL_DIR/$BIN_NAME"
install_executable "$wrapper" "$INSTALL_DIR/pi"
for dest in "${new_wrappers[@]}"; do
	install_executable "$wrapper" "$dest" --no-clobber
done

printf 'Installed bubblent (%s), pi, agy and antigravity in %s\n' "$current_arch" "$INSTALL_DIR"

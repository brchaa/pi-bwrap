#!/usr/bin/env bash
set -euo pipefail

# Build and install static musl binaries for both amd64 and aarch64 into $INSTALL_DIR (default: ~/bin).
SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
INSTALL_DIR="${INSTALL_DIR:-$HOME/bin}"
TARGET_DIR="${CARGO_TARGET_DIR:-$SCRIPT_DIR/target}"
BIN_NAME="pi-bwrap"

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

install_binary() {
	local src=$1
	local dest=$2

	CLEANUP_STAGING=$(mktemp -- "${dest}.tmp.XXXXXX")
	install -m 0755 -- "$src" "$CLEANUP_STAGING"
	mv -fT -- "$CLEANUP_STAGING" "$dest"
	CLEANUP_STAGING=""
}

declare -A TARGETS=(
	[amd64]="x86_64-unknown-linux-musl"
	[aarch64]="aarch64-unknown-linux-musl"
)

current_arch=$(host_arch)

for arch in amd64 aarch64; do
	cargo build --release \
		--manifest-path "$SCRIPT_DIR/Cargo.toml" \
		--target-dir "$TARGET_DIR" \
		--target "${TARGETS[$arch]}"
done

mkdir -p -- "$INSTALL_DIR"

for arch in amd64 aarch64; do
	install_binary \
		"$TARGET_DIR/${TARGETS[$arch]}/release/$BIN_NAME" \
		"$INSTALL_DIR/pi-$arch"
done

ln -sfnT -- "pi-$current_arch" "$INSTALL_DIR/pi"

printf 'Installed %s/pi-amd64, %s/pi-aarch64, and %s/pi -> pi-%s\n' \
	"$INSTALL_DIR" "$INSTALL_DIR" "$INSTALL_DIR" "$current_arch"

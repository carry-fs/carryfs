#!/usr/bin/env bash
# Build the FreeBSD ARM64 release binaries against their target release.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ $# != 2 ]]; then
    echo "Usage: $0 FREEBSD_VERSION BASE_TXZ_SHA256" >&2
    exit 2
fi
version=$1
sha256=$2
target=aarch64-unknown-freebsd
cache="$HOME/.cache/carryfs-freebsd"
archive="$cache/base-$version-$sha256.txz"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$cache" "$work/sysroot" target/release

if [[ ! -f $archive ]] || ! printf '%s  %s\n' "$sha256" "$archive" | sha256sum --check --status; then
    release="https://download.freebsd.org/releases/arm64/aarch64/$version-RELEASE"
    curl -fsSL --retry 3 "$release/base.txz" -o "$work/base.txz"
    printf '%s  %s\n' "$sha256" "$work/base.txz" | sha256sum --check
    mv "$work/base.txz" "$archive"
fi
tar -xf "$archive" -C "$work/sysroot" --wildcards './lib/*' './usr/lib/*' './usr/include/*'

export CARGO_TARGET_AARCH64_UNKNOWN_FREEBSD_LINKER=clang
export CARGO_TARGET_AARCH64_UNKNOWN_FREEBSD_RUSTFLAGS="-Clink-arg=--target=$target$version -Clink-arg=--sysroot=$work/sysroot -Clink-arg=-fuse-ld=lld"
# Leave only the staged binaries in the workspace that rsync sends to the guest.
CARGO_TARGET_DIR="$work/target" cargo +stable build --release --locked --target "$target" -p carryfs-core -p carryfs-fuse
install -m 755 "$work/target/$target/release/"carryfs{,-fuse} target/release/

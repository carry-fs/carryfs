#!/bin/sh
# Build netbsd/carryfs.kmod on NetBSD. S overrides the kernel source tree
# (default /usr/src/sys); the tree must match the running kernel.
set -eu
cd "$(dirname "$0")/../netbsd"
[ "$(uname -s)" = NetBSD ] || { echo 'Run this on NetBSD.' >&2; exit 1; }
export PATH="$HOME/.cargo/bin:/usr/pkg/bin:/sbin:/usr/sbin:$PATH"
S=${S:-/usr/src/sys}
[ -f "$S/sys/param.h" ] || { echo "$S: no kernel sources; set S to the sys tree of this release" >&2; exit 1; }
rustup target list --installed | grep -qx x86_64-unknown-none ||
    { echo 'Missing Rust target: rustup target add x86_64-unknown-none' >&2; exit 1; }
make S="$S" "$@"
cc -std=c11 -O2 -Wall -Wextra -Werror -o mount_carryfs_native mount_native.c

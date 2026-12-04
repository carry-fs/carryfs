#!/bin/sh
# Exercise the packaged CLI and FUSE binaries in the target FreeBSD guest.
set -eu
cd "$(dirname "$0")/.."
binary=$PWD/target/release
"$binary/carryfs" --version
"$binary/carryfs-fuse" --version
kldstat -q -m fusefs || kldload fusefs

work=$(mktemp -d)
mkdir "$work/mount"
mkfifo "$work/status"
daemon=
disk=
mounted=
cleanup() {
    if [ -n "$mounted" ]; then umount -f "$work/mount" || true; fi
    if [ -n "$daemon" ]; then kill "$daemon" 2>/dev/null || true; wait "$daemon" || true; fi
    if [ -n "$disk" ]; then mdconfig -d -u "$disk" || true; fi
}
trap cleanup EXIT

"$binary/carryfs" mkfs "$work/disk.img" 268435456
disk=$(mdconfig -a -t vnode -f "$work/disk.img")
"$binary/carryfs-fuse" serve "/dev/$disk" "$work/mount" rw > "$work/status" 2>"$work/daemon.log" &
daemon=$!
# Reading readiness from the daemon avoids looking up the mount during nmount.
if ! timeout 45 sh -c 'IFS= read -r line < "$1"; test "$line" = ready' sh "$work/status"; then
    cat "$work/daemon.log" >&2
    exit 1
fi
mounted=yes
printf 'release smoke\n' > "$work/expected"
cp "$work/expected" "$work/mount/probe"
umount "$work/mount"
mounted=
wait "$daemon"
daemon=
mdconfig -d -u "$disk"
disk=
"$binary/carryfs" check "$work/disk.img"
"$binary/carryfs" get "$work/disk.img" /probe "$work/recovered"
cmp "$work/expected" "$work/recovered"

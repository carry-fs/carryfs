#!/usr/bin/env bash
# Check which adapter mount.carryfs picks, by running the helper the way
# mount(8) does. Run as root from the repository root after
#   cargo build --release -p carryfs-core -p carryfs-fuse
#
#   tests/installers/native_fallback.sh [linux/carryfs.ko]
#
# With the driver loaded, a default mount must be native and `fuse` or
# `sync` must use FUSE. With it unloaded and a module path given, a default
# mount must fall back to FUSE, then turn native once the module is loaded.
set -euo pipefail
cd "$(dirname "$0")/../.."
module=${1:-}
target=${CARGO_TARGET_DIR:-target}/release
work=$(mktemp -d /var/tmp/carryfs-fallback.XXXXXXXX)
loop=
cleanup() {
	umount "$work/mnt" 2>/dev/null || true
	[[ -z $loop ]] || losetup -d "$loop"
	rm -rf "$work"
}
trap cleanup EXIT

ln -s "$PWD/$target/carryfs-fuse" "$work/mount.carryfs"
"$target/carryfs" mkfs "$work/image" $((256 << 20)) >/dev/null
loop=$(losetup -f --show "$work/image")
mkdir "$work/mnt"
failed=0

# Mount with OPTIONS and require FSTYPE.
expect() {
	local options=$1 want=$2 got
	"$work/mount.carryfs" "$loop" "$work/mnt" -o "$options"
	got=$(findmnt -n -o FSTYPE "$work/mnt")
	[[ ,$options, == *,ro,* ]] || { echo test > "$work/mnt/probe" && rm "$work/mnt/probe"; }
	umount "$work/mnt"
	# The FUSE daemon exits after unmount; wait so the next mount can claim the device.
	while pgrep -f "carryfs-fuse serve $loop" >/dev/null; do sleep 0.1; done
	if [[ $got == "$want" ]]; then
		echo "VERIFIED  -o $options -> $got"
	else
		echo "FAILED    -o $options -> $got, wanted $want"
		failed=1
	fi
}

loaded() { grep -qw carryfs /proc/filesystems; }

if loaded; then
	echo "driver loaded"
else
	echo "driver not loaded"
	expect uid=0,gid=0 fuseblk.carryfs
	if [[ -n $module ]]; then
		insmod "$module"
	fi
fi
if loaded; then
	expect uid=0,gid=0 carryfs
	expect uid=0,gid=0,ro carryfs
	expect uid=0,gid=0,fuse fuseblk.carryfs
	expect uid=0,gid=0,sync fuseblk.carryfs
	expect uid=0,gid=0,strict,readdirplus=yes carryfs
else
	echo "SKIPPED   native cases: no driver loaded and no module given"
fi
exit "$failed"

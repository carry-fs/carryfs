#!/bin/bash
# Run fstests against the CarryFS kernel driver on loop images.
# Usage: run.sh FSTESTS_DIR [check arguments, default -g quick]
# Needs root, the module loaded, and release builds of carryfs and
# carryfs-fuse in target/release.
set -eu
fstests=$(realpath "$1")
shift
here=$(dirname "$(realpath "$0")")
export CARRYFS_BIN=$(realpath "$here/../../../target/release")
# Images live on disk: /tmp is often a small tmpfs, and a full backing
# file fails the loop device's writes.
work=$(mktemp -d "${CARRYFS_FSTESTS_DIR:-/var/tmp}/carryfs-fstests.XXXXXX")
# Tests that run as fsgqa have to reach the mounts in here.
chmod 755 "$work"
truncate -s 2G "$work/test.img" "$work/log.img"
# Tests that use 90% of it still get a multiple of 4 KiB.
truncate -s 2560M "$work/scratch.img"
# The smallest carryfs volume.
export MIN_FSSIZE=$((256 << 20))
# On a kernel with kmemleak, a test fails if the driver leaked memory.
export USE_KMEMLEAK=yes
export TEST_DEV=$(losetup -f --show "$work/test.img")
export SCRATCH_DEV=$(losetup -f --show "$work/scratch.img")
export SCRATCH_IMAGE=$work/scratch.img
# Records writes, so that tests can replay them up to each flush.
export LOGWRITES_DEV=$(losetup -f --show "$work/log.img")
export TEST_DIR=$work/test SCRATCH_MNT=$work/scratch
mkdir -p "$TEST_DIR" "$SCRATCH_MNT"
cleanup() {
	umount "$TEST_DIR" "$SCRATCH_MNT" 2>/dev/null || true
	losetup -d "$TEST_DEV" "$SCRATCH_DEV" "$LOGWRITES_DEV"
	rm -rf "$work"
}
trap cleanup EXIT
export PATH=$here/bin:$PATH
# fstests expects GNU coreutils; Ubuntu's default uutils differ, such as
# od's uppercase hex (generic/029, generic/030) and touch's date parsing
# (generic/634). Ubuntu ships the GNU tools with a gnu prefix.
mkdir "$work/bin"
for tool in /usr/bin/gnu*; do
	ln -s "$tool" "$work/bin/${tool#/usr/bin/gnu}"
done
export PATH=$work/bin:$PATH
"$here/bin/mkfs.carryfs" "$TEST_DEV" >/dev/null
cp "$here/local.config" "$fstests/local.config"
cd "$fstests"
# Teach fstests to make a volume of a given size; see bin/mkfs.carryfs. An
# earlier small volume must not limit the next one.
grep -q 'FSSIZE=' common/rc || sed -i -z \
	-e 's/\n_try_scratch_mkfs_sized()\n{\n/&\ttruncate -s 2560M $SCRATCH_IMAGE; losetup -c $SCRATCH_DEV\n/' \
	-e 's/\t\*)\n\t\t_notrun "Filesystem $FSTYP not supported in _scratch_mkfs_sized"/\tcarryfs)\n\t\tFSSIZE=$fssize _scratch_mkfs "$@"\n\t\t;;\n&/' \
	common/rc
# Other processes leave short-lived objects that kmemleak reports too. Count
# only reports with the driver in a stack.
sed -i 's/^\tcat "$kern_knob" > "$leak_file.tmp"$/&; grep -qF "[carryfs]" "$leak_file.tmp" || : >"$leak_file.tmp"/' \
	common/rc
# This option only makes the crash replay harsher, and carryfs lacks it.
sed -i 's/_log_writes_mount -o discard/_log_writes_mount/' tests/generic/455
[ $# -gt 0 ] || set -- -g quick
./check "$@"

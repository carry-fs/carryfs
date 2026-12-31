# Native NetBSD module

`netbsd/` builds `carryfs.kmod`, a NetBSD kernel module that mounts CarryFS
volumes read-write without PUFFS or FUSE. A C file, `glue.c`, implements the
VFS and vnode operations, the buffer and page cache plumbing, and device
I/O. The rest is Rust: a `no_std` static library that reuses the Linux
driver's metadata engine (`linux/{tree,edit,space,commit,check}.rs`) and the
`ondisk` crate unchanged.

The module targets NetBSD 10 on amd64. Releases include a prebuilt module
for NetBSD 10.2 GENERIC.

## Build

You need the kernel sources of the running release, a rustup toolchain with
the `x86_64-unknown-none` target and the `rust-src` component, and the base
compiler. On the target machine:

```sh
S=/usr/src/sys sh scripts/netbsd-kmod.sh
```

That builds `netbsd/carryfs.kmod` and the mount helper
`netbsd/mount_carryfs_native`. The Rust library is built with
`RUSTC_BOOTSTRAP=1 cargo build -Z build-std=core,alloc`, because the kernel
linker loads no GOT relocations: everything is compiled with static
relocations, the kernel code model, and PLT calls, and the Makefile fails
the build if a GOT relocation remains. CTF generation is off (`MKCTF=no`),
so DTrace's `fbt` provider has no probes in the module.

The module refuses to load on a processor without SSE4.2, whose `crc32`
instruction it uses for checksums.

## Mount

Download and extract `carryfs-VERSION-netbsd10.2-x86_64-module.tar.gz` from
the release. Check the archive against the release's `SHA256SUMS`. Run the
commands below as root from the extracted directory. For a source build,
run them from `netbsd/` in the checkout.

```sh
modload ./carryfs.kmod
mkdir -p /mnt/carryfs
./mount_carryfs_native /dev/ld2d /mnt/carryfs
umount /mnt/carryfs
```

`-r` mounts read-only and writes nothing. `-u` and `-g` set the owner and
group that every file reports, since volumes store none. Format volumes with
`carryfs mkfs`.

After an unclean unmount, a writable mount checks the whole volume before it
writes anything, so its time grows with the volume's metadata: about 30 ms for
10,000 files in the test VM. After a clean one it skips the check. A read-only mount reads only
the roots and tree roots.

## Test

Load the module and run the tests as root. `BIN_DIR` must contain `carryfs`,
`carryfs-fuse`, and `mount_carryfs_native`. Use a disposable scratch disk for
`check.py` and an unused vnode disk unit for `runtime.py`.

```sh
python3 netbsd/tests/check.py BIN_DIR /dev/rld2d /dev/ld2d /mnt/test
python3 netbsd/tests/runtime.py BIN_DIR vnd3
```

`check.py` verifies that writable mounts reject inconsistent catalog records
before writing any repairs. `runtime.py` exercises concurrent writes,
memory-mapped I/O, and positioned reads. It also mounts a copy of an fsynced
image taken while an unlinked file was still open, verifies the saved files,
and checks that the writable mount reclaimed the orphan. Run `runtime.py`
from a disk-backed filesystem with room for two 256 MiB images.

`benchmarks/run.py` with the `carryfs-kernel` system verifies a SHA-256
manifest after every remount and ends each round with `carryfs check` and
`scrub`.

## Design

### Metadata

The engine reads pages through `carryfs_bread`, which copies a page out of
the buffer cache: a NetBSD buffer is an exclusive lock, and the engine may
hold one page while reading it again, as a check walk does. Each mount keeps
its last 512 copies in a table by block number. Page writes and freed
blocks drop a page's copy.

A writable mount reads every tree page before the check, in block order and
in runs of contiguous blocks, one transfer each: NetBSD's disk queues do not
merge adjacent buffers. The check's lookups start from the leaf the previous
lookup ended in.

### Files

The vnode maps onto itself in `VOP_BMAP`, as PUFFS and NFS do, so genfs and
UBC hand whole 64 KiB checksum units to `VOP_STRATEGY` (`mnt_fs_bshift` is
16). The page cache ends at a file's last page rather than the end of its
last unit, so a small file holds only the pages it needs.

Reads are asynchronous. Strategy maps the unit under the volume lock,
starts the device transfers, and returns. The completion is verified
against the unit's checksum on a workqueue, on each processor in turn, and
then ends the buffer. CRC32C runs as three interleaved `crc32` chains. A
reader that stays sequential gets read-ahead up to 8 MiB ahead, beyond
UVM's 1 MiB window, because verification reads data the device just wrote
and the reader would otherwise catch up with the window.

Writes follow FFS: `VOP_WRITE` copies a unit at a time into the page cache,
through the direct map for whole-unit overwrites, and pushes pages out
lazily. Strategy gathers written units, up to 8 MiB, and `fsync` or the
syncer writes them in one wave with one commit.

### Names and directories

Names follow FORMAT.md section 7: case-insensitive, case-preserving. A
rename that changes only case reaches `VOP_RENAME`. A complete listing of a
directory is kept on its vnode until the directory changes, so later
listings skip the catalog. Name lookups are lock-free (`IMNT_NCLOOKUP`).

### Memory

The module's heap keeps up to eight freed blocks of each power-of-two size
from 8 KiB to 4 MiB: kmem(9) unmaps a freed allocation larger than a page,
which costs a TLB shootdown on every processor. A mount keeps about 2 MiB of
page copies, and a kept directory listing holds up to 2 MiB of names.

## Benchmarks

`benchmarks/run.py` on a NetBSD 10.2 KVM guest (4 vCPUs, 4 GiB, a virtio
disk with the host cache off), 3 rounds, medians. Of 89 metrics the module
beats the FUSE adapter on 75, ties 2, and loses 12, all unmounts: FUSE's
returns before its daemon has finished. Against FFS with WAPBL it wins 41,
ties 8, and loses 40; most losses are within 25%, and run-to-run noise in
this VM is about as large.

| Metric | Module | FFS | FUSE |
|---|---|---|---|
| Small-file creates, durable | 3,016/s | 1,023/s | 155/s |
| Sequential write | 182 MiB/s | 117 MiB/s | 26 MiB/s |
| Remove a 1,000-file tree | 90 ms | 217 ms | 1,232 ms |
| Cold sequential read (rw) | 267 MiB/s | 511 MiB/s | 40 MiB/s |
| Writable mount | 55-220 ms | 22-40 ms | 2.2-2.7 s |
| First listing of 10,000 names (ro) | 21 ms | 10 ms | 273 ms |
| `listdir` after changes | 538K/s | 1.24M/s | 127K/s |

The largest gaps to FFS: cold reads, where every 64 KiB unit is verified
before the reader may see it; writable mounts, measured when each checked the
whole volume;
and the first listing of a large or just-changed directory, which reads the
catalog.

## Limits

- A kernel bug panics the machine, where a FUSE adapter bug ends a daemon.
- One volume lock serializes metadata operations, as in the Linux driver.
- The module is built for one NetBSD release and needs that release's
  kernel sources.

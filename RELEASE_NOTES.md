# CarryFS 0.2.1

CarryFS is an open-source filesystem for sharing data drives across macOS,
Linux, Windows, FreeBSD, and NetBSD. This release fixes bugs in 0.2.0,
including several that could lose file data. Update every computer that
writes to a CarryFS volume.

CarryFS remains in public beta. Keep independent backups and do not store the
only copy of important data on a CarryFS volume. Disk format revision 2 is not
frozen. A future format change may require copying files elsewhere and
reformatting the partition.

## Fixes

### All platforms

- A file with damaged data no longer stops writes to the whole volume. Reading
  the damaged part still fails.
- Reserving space for a very large file no longer takes memory and time for
  every block.
- `carryfs get` and `fsck --recover` restore modification times.

### Linux native driver

- A write that the kernel could only partly copy no longer zeroes existing data
  in the file.
- Hard links and renames on an almost full volume leave enough space to delete
  files afterwards.
- Preallocating more space than the volume has fails at once instead of filling
  the volume first.
- Saving changes no longer needs a large contiguous block of kernel memory.
- `mount -o remount,ro` works once no file is open for writing. A remount that
  changes `uid=` or `gid=` reports an error instead of ignoring it.
- A rename can change only the case of a name.
- The driver builds on Ubuntu's 7.3 kernels.

### Windows

- Programs can overwrite a file that they opened without write access.
- Another program run by a signed-in user can no longer pose as the CarryFS
  service.
- When an unmount fails to save changes, the message no longer says that the
  disk was removed.

### Android

- After a USB write fails, the app stops writing to that volume. Eject reports
  the lost changes and releases the drive the second time.
- The app refuses to use a card that was changed in a USB reader, instead of
  writing the old card's data to it.
- You can rename and delete a file after its newest hard link was removed.
- An ejected drive stays ejected when Android recreates the app.

### CarryFS Manager

- The Erase question closes when the selected disk changes.
- On macOS, Manager checks the disk again after the password prompt, stays
  responsive during the prompt, and keeps listing disks when one of them fails
  to answer.
- Manager says which task is running when it ignores an action.

### FreeBSD and NetBSD

- On FreeBSD, repairing a device flushes the drive's cache.
- The native NetBSD driver reports a full volume to the program that writes,
  and keeps the data it could not write yet.
- With the native NetBSD driver, hard links and renames on an almost full
  volume leave enough space to delete files afterwards.

## Performance

The filesystem core that the FUSE, Windows, and Android adapters and the
command-line tools share does less work for each change and check. Times below
are medians on an Apple M1 with the volume in memory, against the code just
before this work:

| Operation | Before | After | Speedup |
| --- | --- | --- | --- |
| Create 10,000 4 KiB files and sync | 87.3 ms | 30.1 ms | 2.9× |
| Write 256 MiB and sync | 47.5 ms | 20.9 ms | 2.3× |
| Remove 10,000 files and sync | 51.6 ms | 14.5 ms | 3.6× |
| `carryfs check` | 15.0 ms | 2.7 ms | 5.5× |
| Read 256 MiB | 17.5 ms | 17.5 ms | None |

These times leave out the drive and the operating system, so expect smaller
gains on a mounted volume, especially on a slow drive. They do not apply to the
native Linux and NetBSD drivers, which have their own code.

`fsck.carryfs --repair --output` rebuilds a damaged image 1.3 to 2 times as
fast in the same setup. An undamaged image with 1,000 small files gains the
most, from 465 ms to 13.8 ms.

## Downloads

The installers fetch the packages for your system. These need manual steps:

- `carryfs-0.2.1-android-arm64.apk` is the Android app. A development key signs
  it, so uninstall the 0.2.0 app before you install this one.
- `carryfs-manager-0.2.1-PLATFORM` archives hold CarryFS Manager. macOS blocks
  the unsigned app on first launch; allow it in System Settings > Privacy &
  Security. On Linux it works with disk image files only. Keep
  `carryfs-manager` and `carryfs` in the same folder.
- `carryfs-0.2.1-linux-module-src.tar.gz` is the source of the native Linux
  driver, for kernels without a prebuilt module. A module loads only on the
  kernel it was built for. Build it with `scripts/kernel-build.sh` from the
  archive or `./install.sh --local --native` from a checkout.
- `carryfs-0.2.1-netbsd10.2-x86_64-module.tar.gz` contains the native
  NetBSD 10.2 amd64 driver and its mount helper. The driver requires
  SSE4.2. See the [native NetBSD guide](https://github.com/carry-fs/carryfs/blob/v0.2.1/netbsd/README.md#mount).

## Compatibility

- The disk format is unchanged. CarryFS 0.2.0 and 0.2.1 read and write each
  other's volumes, which use format revision 2.
- On Windows, update CarryFS Manager together with CarryFS. Unless it runs as
  administrator, Manager 0.2.0 cannot reach the 0.2.1 service to list, mount,
  or unmount volumes. **Software Update** in Manager 0.2.0 updates only
  CarryFS, so run the installer below and accept Manager when it asks.
- CarryFS 0.1.0 cannot mount revision 2 volumes. CarryFS 0.2 mounts volumes
  that 0.1.0 formatted only read-only. To write to one, run
  `carryfs-fuse upgrade DEVICE` on Linux, macOS, FreeBSD, or NetBSD,
  `carryfs-windows upgrade VOLUME` on Windows, or `carryfs upgrade IMAGE` for
  an image. The Windows service does not mount a 0.1.0 volume until it is
  upgraded.
- The installers keep a 0.1 installation on 0.1 releases. Run the installer
  with `--upgrade`, or `-Upgrade` on Windows, to move to 0.2. The
  [0.2.0 release notes](https://github.com/carry-fs/carryfs/releases/tag/v0.2.0)
  list what else changed.

## Requirements

- Linux: Ubuntu 24.04 or later, or Arch Linux, on x86-64.
  Linux desktop integration requires systemd, FUSE 3, and UDisks.
- macOS: 15.6 or later on Apple Silicon, with macFUSE 5.4 or later.
- Windows: Windows 10 or later on x86-64, with 64-bit PowerShell 5.1 or later
  and WinFsp 2.1 or later.
- FreeBSD: 15.1 or 14.5 on amd64 or arm64, with the base system's `fusefs`
  module loaded.
- NetBSD: 10.2 or 11.1 on amd64, with the base system's `perfused` and PUFFS.
- Android: 8 or later on arm64, with USB host (OTG) support.
- Native Linux driver: a 7.0 or later kernel built with Rust support and 4 KiB
  pages. Building the driver requires the exact `rustc` build that compiled
  that kernel.

Install the framework for your platform first. Follow the
[installation guide](https://github.com/carry-fs/carryfs/blob/v0.2.1/INSTALLATION.md)
for setup, exact-version installation, and uninstall instructions.

Linux, macOS, FreeBSD, and NetBSD:

```sh
curl -fsSL https://carryfs.com/install.sh | bash
```

Windows, from 64-bit PowerShell:

```powershell
irm https://carryfs.com/install.ps1 | iex
```

## Limits

Checksums detect corruption but do not repair damaged files. CarryFS has no
self-healing. Boot volumes and server workloads are outside its scope.

CarryFS stores Unix permission bits but not owners, setuid, setgid, or sticky
bits, ACLs, extended attributes, resource forks, or alternate data streams.
Anyone holding the drive can mount it as themselves. Copying a directory tree
is not a complete system backup. Encryption, compression, snapshots,
deduplication, and RAID are outside the current scope.

See the [formatting guide](https://github.com/carry-fs/carryfs/blob/v0.2.1/FORMATTING.md)
before preparing a disk. Report problems with your operating system, CarryFS
version, storage device, and the operation that failed.

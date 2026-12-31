#!/usr/bin/env python3
"""Check that a listing does not report attributes older than a change made while it runs.

The adapter reads the attributes of the next entries ahead of a listing, and the
kernel caches what the listing returns. This allocates space for files that an
open listing has not reached yet and checks the block counts it leaves behind.

Run after a release build: sudo python3 fuse/tests/listing.py [CARRYFS_FUSE]
"""
import ctypes
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

REPO = Path(__file__).resolve().parents[2]
FILES = 600


def getdents(libc, directory, buffer):
    """List one buffer of entries and return how many it held."""
    size = libc.syscall(217, directory, buffer, len(buffer))  # getdents64 on x86-64
    if size < 0:
        raise OSError(ctypes.get_errno(), "getdents64")
    at = entries = 0
    while at < size:
        at += int.from_bytes(buffer.raw[at + 16:at + 18], "little")
        entries += 1
    return entries


def check(root):
    paths = [root / f"{index:04}" for index in range(FILES)]
    for path in paths:
        path.touch()
    os.sync()
    Path("/proc/sys/vm/drop_caches").write_text("3")
    libc = ctypes.CDLL(None, use_errno=True)
    buffer = ctypes.create_string_buffer(4096)
    directory = os.open(root, os.O_RDONLY)
    allocated, stale, listed = {}, [], -2  # "." and ".."
    while entries := getdents(libc, directory, buffer):
        listed += entries
        for index in [index for index in allocated if index < listed]:
            file = allocated.pop(index)
            if os.fstat(file).st_blocks == 0:
                stale.append(index)
            os.close(file)
        paths[max(listed - 1, 0)].stat()  # keeps the kernel asking for attributes
        time.sleep(0.02)  # lets the adapter read ahead
        for index in range(listed, min(listed + 40, FILES)):
            if index not in allocated:
                allocated[index] = os.open(paths[index], os.O_RDWR)
                os.posix_fallocate(allocated[index], 0, 1 << 16)
    os.close(directory)
    assert listed == FILES, f"listed {listed} of {FILES} files"
    assert not stale, f"{len(stale)} allocated files report no blocks: {stale[:10]}"


def main():
    adapter = sys.argv[1] if len(sys.argv) > 1 else REPO / "target/release/carryfs-fuse"
    with tempfile.TemporaryDirectory() as work:
        image, point = Path(work, "disk.img"), Path(work, "mnt")
        point.mkdir()
        with image.open("wb") as file:
            file.truncate(256 << 20)
        loop = subprocess.check_output(["losetup", "-f", "--show", image], text=True).strip()
        try:
            subprocess.run([adapter, "mkfs", loop], check=True, timeout=60)
            daemon = subprocess.Popen([adapter, "serve", loop, point, "rw,uid=0,gid=0"])
            try:
                deadline = time.monotonic() + 30
                while not os.path.ismount(point):
                    assert daemon.poll() is None and time.monotonic() < deadline, "mount failed"
                    time.sleep(0.05)
                check(point)
            finally:
                if os.path.ismount(point):
                    subprocess.run(["umount", point], check=True, timeout=60)
                    daemon.wait(timeout=60)
                    # The CLI finds the size of a Linux block device itself.
                    subprocess.run([Path(adapter).with_name("carryfs"), "check", loop], check=True, timeout=60)
                else:
                    daemon.kill()
        finally:
            subprocess.run(["losetup", "-d", loop], check=True)
    print("listing attributes: ok")


if __name__ == "__main__":
    main()

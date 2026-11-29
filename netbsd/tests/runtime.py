#!/usr/bin/env python3
"""Exercise concurrent I/O and reopen an fsynced snapshot on NetBSD.

Run as root with carryfs.kmod loaded. Use an unused vnd unit, such as vnd3.
Run from a disk-backed filesystem with room for two 256 MiB images.

    runtime.py BIN_DIR VND_UNIT
"""

import mmap
import os
import random
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from threading import Barrier

from check import Device, INODE, catalog, object_key, run

UNIT = 65536
WORKERS = 4


@contextmanager
def mounted(helper, image, unit, point, *options):
    run("vndconfig", "-c", unit, image)
    try:
        run(helper, *options, f"/dev/{unit}d", point)
        try:
            yield
        finally:
            run("umount", point)
    finally:
        run("vndconfig", "-u", unit)


def concurrent_writes(point):
    start = Barrier(WORKERS, timeout=30)

    def writer(index):
        active = point / f"active-{index}"
        moved = point / f"moved-{index}"
        start.wait()
        for iteration in range(24):
            data = bytes([index, iteration]) * 4096
            with active.open("w+b") as handle:
                handle.write(data)
                handle.flush()
                handle.truncate(2 * UNIT)
                with mmap.mmap(handle.fileno(), 2 * UNIT) as mapped:
                    mapped[UNIT - 4096:UNIT + 4096] = data
                    mapped.flush()
                os.fsync(handle.fileno())
                active.rename(moved)
                if iteration < 23:
                    moved.unlink()
        return moved.name, data + bytes(UNIT - 4096 - len(data)) + data + bytes(UNIT - 4096)

    with ThreadPoolExecutor(max_workers=WORKERS) as pool:
        return dict(pool.map(writer, range(WORKERS)))


def concurrent_reads(point, payload):
    start = Barrier(WORKERS, timeout=30)

    def reader(index):
        with (point / "stream").open("rb") as handle:
            start.wait()
            for offset in range(index * UNIT, len(payload), WORKERS * UNIT):
                begin = max(0, offset - 97)
                end = offset + UNIT + 97
                assert os.pread(handle.fileno(), end - begin, begin) == payload[begin:end], offset

    with ThreadPoolExecutor(max_workers=WORKERS) as pool:
        list(pool.map(reader, range(WORKERS)))


def has_inode(image, inode):
    device = Device(image)
    try:
        records, _ = catalog(device)
        return object_key(inode, INODE) in records
    finally:
        os.close(device.fd)


def main(binaries, unit):
    cli = binaries / "carryfs"
    helper = binaries / "mount_carryfs_native"
    with tempfile.TemporaryDirectory(prefix="carryfs-runtime-", dir=Path.cwd()) as directory:
        work = Path(directory)
        image, snapshot, point = work / "live.img", work / "snapshot.img", work / "mnt"
        point.mkdir()
        run(cli, "mkfs", image, 256 << 20, stdout=subprocess.DEVNULL)

        payload = random.Random(17).randbytes((12 << 20) + 101)
        with mounted(helper, image, unit, point):
            expected = concurrent_writes(point)
            timed = point / "timestamp"
            timed.write_bytes(b"old")
            os.utime(timed, (1_000_000_000, 1_000_000_000))
            with timed.open("r+b", buffering=0) as handle:
                handle.write(payload[:UNIT])
                os.fsync(handle.fileno())
            modified = timed.stat().st_mtime_ns
            assert modified != 1_000_000_000_000_000_000
            with (point / "stream").open("wb") as handle:
                handle.write(payload)
                handle.flush()
                os.fsync(handle.fileno())
            orphan = point / "orphan"
            with orphan.open("wb") as handle:
                handle.write(payload[:UNIT])
                handle.flush()
                inode = os.fstat(handle.fileno()).st_ino
                orphan.unlink()
                os.fsync(handle.fileno())
                # Copy the backing image before close and clean unmount.
                shutil.copyfile(image, snapshot)

        with mounted(helper, image, unit, point, "-r"):
            concurrent_reads(point, payload)
            assert timed.stat().st_mtime_ns == modified, "full-unit write lost mtime"
        print("Concurrent writes and positioned reads passed")

        assert has_inode(snapshot, inode), "snapshot did not capture the open orphan"
        run(cli, "check", snapshot)
        with mounted(helper, snapshot, unit, point):
            assert set(os.listdir(point)) == {*expected, "stream", "timestamp"}
            assert (point / "stream").read_bytes() == payload
            assert timed.stat().st_mtime_ns == modified, "fsync did not persist mtime"
            assert timed.read_bytes() == payload[:UNIT]
            for name, data in expected.items():
                assert (point / name).read_bytes() == data, name
        assert not has_inode(snapshot, inode), "writable mount did not reclaim the orphan"
        run(cli, "check", snapshot)
        run(cli, "scrub", snapshot)
        print("Fsync snapshot recovery passed")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), sys.argv[2])

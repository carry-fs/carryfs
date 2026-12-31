#!/usr/bin/env python3
"""Writable-mount validation of the NetBSD module: corruption that block
ownership cannot see, between records in different leaves of the catalog,
must fail the mount before it repairs the other root, and the intact volume
must mount.

    check.py BIN_DIR RAW_DEVICE BLOCK_DEVICE MOUNT_POINT

Needs root and the module loaded. BIN_DIR holds carryfs, carryfs-fuse and
mount_carryfs_native. Destroys RAW_DEVICE's contents.
"""

import os
import struct
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "linux/tests"))
from fuzz import reseal  # noqa: E402

BLOCK = 4096
INODE, ENTRY, EXTENT, CHECKSUMS = 1, 2, 3, 4
FILE, DIRECTORY = 1, 2


def run(*args, **kwargs):
    return subprocess.run([str(arg) for arg in args], check=True, **kwargs)


class Device:
    def __init__(self, raw):
        self.fd = os.open(raw, os.O_RDWR)
        self.blocks = os.lseek(self.fd, 0, os.SEEK_END) // BLOCK

    def read(self, block):
        return bytearray(os.pread(self.fd, BLOCK, block * BLOCK))

    def write(self, block, page):
        os.pwrite(self.fd, bytes(page), block * BLOCK)


def records(page):
    """Each record of a tree page as (key, value offset, value length)."""
    offset = 80
    for _ in range(struct.unpack_from("<H", page, 32)[0]):
        key_len, value_len = struct.unpack_from("<HH", page, offset)
        value = offset + 4 + key_len
        yield bytes(page[offset + 4:value]), value, value_len
        offset = value + value_len


def catalog(device):
    """Every catalog record, keyed, with its leaf block and value place."""
    found, leaves = {}, set()

    def walk(block):
        page = device.read(block)
        for key, value, length in records(page):
            if page[14] == 0:
                found[key] = (block, value, length)
            else:
                walk(struct.unpack_from("<Q", page, value)[0])
        if page[14] == 0:
            leaves.add(block)

    walk(struct.unpack_from("<Q", device.read(256), 64)[0])
    return found, leaves


def object_key(owner, kind, suffix=b""):
    return owner.to_bytes(8, "big") + bytes([kind]) + suffix


def entry(found, device, directory, name):
    """The target of `directory`'s entry `name`."""
    block, value, _ = found[object_key(directory, ENTRY, name.lower().encode())]
    return struct.unpack_from("<Q", device.read(block), value)[0]


def kernel_log():
    return subprocess.run(["dmesg"], capture_output=True, text=True).stdout.splitlines()


def main():
    bin_dir, raw, block_device, point = (Path(sys.argv[1]), sys.argv[2], sys.argv[3], Path(sys.argv[4]))
    mount = lambda: run(bin_dir / "mount_carryfs_native", block_device, point)
    device = Device(raw)
    for block in (0, device.blocks - 512):
        os.pwrite(device.fd, bytes(512 * BLOCK), block * BLOCK)
    run(bin_dir / "carryfs-fuse", "mkfs", raw, stdout=subprocess.DEVNULL)
    point.mkdir(exist_ok=True)
    mount()
    # Enough small files for a catalog of many leaves and internal pages.
    (point / "many").mkdir()
    for index in range(3000):
        (point / "many" / f"f{index:05d}").write_bytes(b"x" * 100)
    (point / "sub" / "inner").mkdir(parents=True)
    (point / "three").write_bytes(os.urandom(3 * 65536))
    with open(point / "sparse", "wb") as sparse:
        sparse.write(os.urandom(65536))
        sparse.seek(2 * 65536)
        sparse.write(os.urandom(65536))
    (point / "gone").write_bytes(b"gone")
    run("umount", point)
    found, _ = catalog(device)
    gone = entry(found, device, 1, "gone")
    mount()
    (point / "gone").unlink()
    run("umount", point)
    found, leaves = catalog(device)
    assert len(leaves) > 20, f"fixture catalog has only {len(leaves)} leaves"
    assert object_key(gone, INODE) not in found, "removed object is still in the catalog"

    many, sub = entry(found, device, 1, "many"), entry(found, device, 1, "sub")
    inner, three = entry(found, device, sub, "inner"), entry(found, device, 1, "three")
    sparse = entry(found, device, 1, "sparse")
    block, value, _ = found[object_key(sparse, EXTENT, (0).to_bytes(8, "big"))]
    assert struct.unpack_from("<I", device.read(block), value + 8)[0] <= 16, "sparse file has no hole"
    assert object_key(sparse, EXTENT, (16).to_bytes(8, "big")) not in found, "sparse file has no hole"

    def change(key, offset, data):
        """Write `data` at `offset` in `key`'s value, on its leaf."""
        block, value, length = found[key]
        assert offset + len(data) <= length
        page = device.read(block)
        page[value + offset:value + offset + len(data)] = data
        reseal(page)
        device.write(block, page)

    def checksum_bit(owner, slot, crc):
        key = object_key(owner, CHECKSUMS, (0).to_bytes(8, "big"))
        block, value, _ = found[key]
        bitmap = device.read(block)[value + slot // 8]
        bit = 1 << (slot % 8)
        change(key, slot // 8, bytes([bitmap | bit if crc else bitmap & ~bit]))
        change(key, 32 + slot * 4, struct.pack("<I", crc))

    name = b"f01234"
    cases = {
        "entry kind": (lambda: change(object_key(many, ENTRY, name), 8, bytes([DIRECTORY])),
                       "directory target type or parent mismatch"),
        "entry names a removed object": (lambda: change(object_key(many, ENTRY, name), 0, struct.pack("<Q", gone)),
                                         "missing inode record"),
        "directory parent": (lambda: change(object_key(inner, INODE), 8, struct.pack("<Q", many)),
                             "directory target type or parent mismatch"),
        "backed unit without a checksum": (lambda: checksum_bit(three, 1, 0), "backed range has no checksum"),
        "checksum over a hole": (lambda: checksum_bit(sparse, 1, 0x12345678), "checksum refers to a hole"),
    }
    leaf_blocks = {found[key][0] for key in found}
    saved = {block: device.read(block) for block in leaf_blocks}
    roots = (256, device.blocks - 257)
    saved_roots = {block: device.read(block) for block in roots}
    # Without the clean-unmount record the mount checks everything.
    device.write(257, bytes(BLOCK))
    for case, (corrupt, reason) in cases.items():
        corrupt()
        # A stale second root: a mount that passed the check would repair it.
        page = device.read(roots[1])
        page[4092] ^= 1
        device.write(roots[1], page)
        before = {block: device.read(block) for block in roots}
        checked = subprocess.run([str(bin_dir / "carryfs"), "check", "--bytes", str(device.blocks * BLOCK), raw],
                                 capture_output=True, text=True)
        assert checked.returncode != 0, f"userspace checker accepted {case}"
        mark = len(kernel_log())
        result = subprocess.run([bin_dir / "mount_carryfs_native", block_device, point], capture_output=True)
        if result.returncode == 0:
            run("umount", point)
            raise AssertionError(f"module accepted {case}")
        log = "\n".join(kernel_log()[mark:])
        assert reason in log, f"{case}: expected {reason!r}, kernel said: {log}"
        assert {block: device.read(block) for block in roots} == before, f"{case}: failed mount wrote a root"
        for block, page in {**saved, **saved_roots}.items():
            device.write(block, page)
        print(f"  {case}: rejected without writes ({reason})")
    mount()
    run("umount", point)
    run(bin_dir / "carryfs", "check", "--bytes", device.blocks * BLOCK, raw, stdout=subprocess.DEVNULL)
    print("CHECK OK")


if __name__ == "__main__":
    main()

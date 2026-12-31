#!/usr/bin/env python3
"""End-to-end check of the CarryFS kernel driver, judged by the userspace
core: every phase ends with `carryfs check`, and data phases with `scrub`
and a byte comparison after remount.

Needs root, the module loaded (`make build && insmod carryfs.ko`), and the
`carryfs` CLI (`cargo build --release -p carryfs-core`). Images live in a
temporary directory on loop devices.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import ctypes
import errno
import hashlib
import mmap
import os
import random
import re
import resource
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def run(*args, **kwargs):
    return subprocess.run([str(arg) for arg in args], check=True, **kwargs)


def check_kernel_diagnostics():
    diagnostics = subprocess.check_output(["dmesg", "--notime"], text=True)
    markers = ("BUG:", "Oops:", "WARNING:", "panicked", "Call Trace:")
    # KVM can expose an AMD CPU that reports this warning before CarryFS is loaded.
    # dmesg --notime may still prefix the boot message with the T0 caller ID.
    srso_warning = (
        "Speculative Return Stack Overflow: WARNING: See "
        "https://kernel.org/doc/html/latest/admin-guide/hw-vuln/srso.html for mitigation options."
    )
    failures = [
        line for line in diagnostics.splitlines()
        if any(marker in line for marker in markers)
        and re.sub(r"^\[ *T0\] ", "", line) != srso_warning
    ]
    if failures:
        raise RuntimeError("Kernel diagnostics found:\n" + "\n".join(failures))


def detach(loop):
    """Detach a loop device and wait until it releases its image, which
    `losetup -d` leaves to finish asynchronously."""
    run("losetup", "-d", loop)
    backing = Path("/sys/block") / Path(loop).name / "loop/backing_file"
    deadline = time.monotonic() + 30
    while backing.exists():
        if time.monotonic() > deadline:
            raise RuntimeError(f"{loop} did not detach")
        time.sleep(0.02)


class Volume:
    """A fresh image, mounted through the kernel driver while in use."""

    # Volumes still mounted, which a failed check leaves for `main`.
    mounted = set()

    def __init__(self, cli, work, name, mib):
        self.cli, self.image, self.point = cli, work / f"{name}.img", work / f"mnt-{name}"
        self.point.mkdir(exist_ok=True)
        run(cli, "mkfs", self.image, mib << 20, stdout=subprocess.DEVNULL)
        self.loop = None

    def mount(self, mode="rw"):
        self.loop = subprocess.check_output(["losetup", "-f", "--show", self.image], text=True).strip()
        # -i: an installed mount.carryfs helper would mount through FUSE.
        run("mount", "-i", "-t", "carryfs", "-o", mode, self.loop, self.point)
        Volume.mounted.add(self)
        return self.point

    def unmount(self):
        run("umount", self.point)
        Volume.mounted.discard(self)
        detach(self.loop)
        self.loop = None

    def check(self, scrub=False):
        for action in ("check", "scrub") if scrub else ("check",):
            result = subprocess.run([self.cli, action, self.image], capture_output=True, text=True)
            if result.returncode:
                sys.exit(f"{self.image.name}: carryfs {action} failed:\n{result.stdout}{result.stderr}")
        return result.stdout.splitlines()[0]


def namespace(volume, count):
    """Creates, renames across directories, and removals that split,
    merge, and collapse catalog pages."""
    random.seed(7)
    expected = set()
    for phase in range(4):
        root = volume.mount()
        for directory in ("a", "b"):
            listed = sorted(os.listdir(root / directory)) if (root / directory).exists() else []
            assert listed == sorted(n.split("/")[1] for n in expected if n.startswith(directory + "/")), phase
        (root / "a").mkdir(exist_ok=True)
        (root / "b").mkdir(exist_ok=True)
        if phase == 0:
            for i in range(count):
                name = f"a/entry-{i:06d}-{'x' * (i % 40)}"
                (root / name).touch()
                expected.add(name)
            os.symlink("entry-000000-", root / "a/link")
            expected.add("a/link")
        elif phase == 1:
            names = sorted(n for n in expected if n.startswith("a/"))
            random.shuffle(names)
            for name in names[: len(names) // 2]:
                moved = "b/" + name[2:].upper()
                os.rename(root / name, root / moved)
                expected.discard(name)
                expected.add(moved)
        elif phase == 2:
            names = sorted(expected)
            random.shuffle(names)
            for name in names[: len(names) * 9 // 10]:
                os.unlink(root / name)
                expected.discard(name)
        else:
            for name in sorted(expected):
                os.unlink(root / name)
            expected.clear()
            os.rmdir(root / "a")
            os.rmdir(root / "b")
        volume.unmount()
        print(f"  namespace phase {phase}: {volume.check()}")


def case_names(volume):
    """Names match ignoring case by their comparison keys, through the dcache
    and through the catalog: `d_hash` must give a name and its key the same
    hash, or a lookup by another spelling misses the cached dentry."""
    pairs = [("A" * n, "a" * n) for n in (1, 7, 8, 9, 15, 16, 17)]
    pairs += [("Straße-0123456789", "STRASSE-0123456789"), ("\u212aelvin", "kELVIN"),
              ("Ärger", "äRGER")]
    root = volume.mount()
    for stored, other in pairs:
        (root / stored).write_text(stored)
    stored_names = sorted(os.listdir(root))
    for cold in (False, True):
        if cold:
            volume.unmount()
            root = volume.mount()
        for stored, other in pairs:
            fd = os.open(root / other, os.O_RDONLY)
            try:
                found = os.readlink(f"/proc/self/fd/{fd}").rsplit("/", 1)[1]
                assert os.read(fd, 100).decode() == stored, (other, cold)
            finally:
                os.close(fd)
            # A warm lookup finds the cached dentry, which carries the
            # spelling it was created or listed under, not the one looked up.
            assert cold or found in (stored, *stored_names), (other, found)
        # Dotless i has no ASCII case partner.
        assert not (root / "\u0131d").exists() and not (root / "ID").exists()
    assert sorted(os.listdir(root)) == stored_names
    volume.unmount()
    print(f"  case names: {volume.check()}")


def case_renames(volume):
    """A rename that only changes the case changes the stored name, and one
    onto another file spelled differently still replaces it."""
    root = volume.mount()

    def names(directory=root):
        return sorted(os.listdir(directory))

    (root / "a").write_text("a")
    os.rename(root / "a", root / "A")
    assert names() == ["A"] and (root / "a").read_text() == "a"
    # Through a dentry cached under the wanted spelling, and with an open file.
    volume.unmount()
    root = volume.mount()
    with open(root / "a") as held:
        run("mv", root / "A", root / "a")
        assert names() == ["a"] and held.read() == "a"
    for held_open in (False, True):
        (root / "b").write_text("b")
        held = open(root / "a") if held_open else None
        os.rename(root / "b", root / "A")
        assert len(names()) == 1 and (root / "a").read_text() == "b"
        if held:
            assert os.fstat(held.fileno()).st_nlink == 0
            held.close()
        os.rename(root / "A", root / "a")
    (root / "b").write_text("b")
    renameat2 = ctypes.CDLL(None, use_errno=True).renameat2
    assert renameat2(-100, bytes(root / "b"), -100, bytes(root / "A"), 1) == -1
    assert ctypes.get_errno() == errno.EEXIST and names() == ["a", "b"]
    os.link(root / "a", root / "c")
    os.rename(root / "c", root / "A")
    assert names() == ["a", "b", "c"], "one file's two names are left alone"
    (root / "dir" / "sub").mkdir(parents=True)
    run("mount", "-t", "tmpfs", "none", root / "dir" / "sub")
    os.chdir(root / "dir")
    os.rename(root / "dir", root / "DIR")
    assert os.getcwd() == str(root / "DIR") and os.path.ismount(root / "dir" / "sub")
    run("umount", root / "DIR" / "sub")
    (root / "empty").mkdir()
    os.rename(root / "empty", root / "DIR" / "SUB")
    assert len(names(root / "DIR")) == 1 and not (root / "empty").exists()
    os.chdir("/")
    # A refused rename leaves the name reachable.
    child = os.fork()
    if child == 0:
        os.setuid(65534)
        try:
            os.rename(root / "a", root / "A")
        except PermissionError:
            os._exit(0)
        os._exit(1)
    assert os.waitpid(child, 0)[1] == 0
    assert (root / "a").read_text() == "b" and names() == ["DIR", "a", "b", "c"]
    volume.unmount()
    root = volume.mount()
    assert names() == ["DIR", "a", "b", "c"]
    volume.unmount()
    print(f"  case renames: {volume.check()}")


def listings(volume):
    """Listings kept on directory inodes follow every change while mounted,
    including a change between the calls of one listing."""
    root = volume.mount()
    for name in ("a", "b"):
        (root / name).mkdir()
    expected = {"a": set(), "b": set()}

    def same():
        for name, entries in expected.items():
            listed = sorted(os.listdir(root / name))
            assert listed == sorted(entries), (name, len(listed), len(entries))

    for i in range(300):
        (root / "a" / f"f{i}").touch()
        expected["a"].add(f"f{i}")
    same()
    same()
    (root / "a" / "new").touch()
    expected["a"].add("new")
    same()
    os.unlink(root / "a" / "f7")
    expected["a"].discard("f7")
    same()
    os.rename(root / "a" / "f8", root / "b" / "moved")
    expected["a"].discard("f8")
    expected["b"].add("moved")
    same()
    # Change the directory part-way through one listing.
    with os.scandir(root / "a") as entries:
        next(entries)
        (root / "a" / "during").touch()
        expected["a"].add("during")
        list(entries)
    same()
    same()
    # A directory spread over committed and draft pages, listed through
    # small getdents buffers: a pass may reach its end mid-batch.
    names = [f"{a}{b}{c}{d}{e}{f}" for a in "abcd" for b in "abcd" for c in "abcd"
             for d in "abcd" for e in "abcd" for f in "abcd"]
    (root / "c").mkdir()
    for index, name in enumerate(names):
        (root / "c" / name).touch()
        if index == 500:
            os.sync()
    for _ in range(3):
        assert sorted(os.listdir(root / "c")) == names
    volume.unmount()
    print(f"  listings: {volume.check()}")


def namespace_times(volume):
    """Open descriptors observe namespace ctime changes without inode eviction."""
    root = volume.mount()
    path = root / "before"
    path.write_bytes(b"content")
    with path.open("rb") as held:
        before = os.fstat(held.fileno()).st_ctime_ns
        time.sleep(0.02)
        path.rename(root / "after")
        renamed = os.fstat(held.fileno()).st_ctime_ns
        assert renamed > before, "rename left cached ctime unchanged"
        assert (root / "after").stat().st_ctime_ns == renamed
        time.sleep(0.02)
        (root / "after").unlink()
        assert os.fstat(held.fileno()).st_ctime_ns > renamed, "unlink left cached ctime unchanged"
    volume.unmount()
    print(f"  namespace times: {volume.check()}")


def writeback_times(volume, iterations=100):
    """Metadata timestamps survive completion of an already-started data write."""
    root = volume.mount()
    expected = {}
    with ThreadPoolExecutor(max_workers=2) as pool:
        for iteration in range(iterations):
            for action in ("rename", "unlink", "replace", "mtime"):
                path = root / "source"
                fd = os.open(path, os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644)
                victim = None
                try:
                    assert os.write(fd, b"x" * 65536) == 65536
                    before = os.fstat(fd).st_ctime_ns
                    syncing = pool.submit(os.fsync, fd)
                    if action == "rename":
                        destination = root / f"renamed-{iteration}"
                        path.rename(destination)
                    elif action == "unlink":
                        path.unlink()
                        destination = None
                    elif action == "replace":
                        destination = root / "destination"
                        destination.write_bytes(b"old")
                        victim = os.open(destination, os.O_RDONLY)
                        victim_before = os.fstat(victim).st_ctime_ns
                        victim_syncing = pool.submit(os.fsync, victim)
                        path.replace(destination)
                    else:
                        destination = root / f"mtime-{iteration}"
                        # A backdated mtime must not be replaced by the write's time.
                        mtime = 946684800_000000000 + iteration
                        os.utime(path, ns=(mtime, mtime))
                    syncing.result(timeout=30)
                    os.fsync(fd)
                    if victim is not None:
                        victim_syncing.result(timeout=30)
                        os.fsync(victim)
                        assert os.fstat(victim).st_ctime_ns > victim_before, "writeback lost victim ctime"
                    after = os.fstat(fd)
                    assert after.st_ctime_ns > before, f"{action}: writeback lost ctime"
                    if action == "mtime":
                        assert after.st_mtime_ns == mtime, "writeback lost explicit mtime"
                        path.rename(destination)
                        after = os.fstat(fd)
                    if destination is not None:
                        expected[destination.name] = (after.st_mtime_ns, after.st_ctime_ns)
                finally:
                    if victim is not None:
                        os.close(victim)
                    os.close(fd)
    volume.unmount()
    root = volume.mount("ro")
    for name, times in expected.items():
        observed = (root / name).stat()
        assert (observed.st_mtime_ns, observed.st_ctime_ns) == times, name
    volume.unmount()
    print(f"  writeback times: {iterations} iterations of rename, unlink, replacement, and mtime; {volume.check(scrub=True)}")


def concurrent_operations(volume):
    """Concurrent namespace, mmap, size, and writeback operations survive remount."""
    root = volume.mount()

    def lane(index):
        path = root / f"lane-{index}"
        for iteration in range(24):
            data = bytes([index, iteration]) * 4096
            with path.open("w+b") as handle:
                handle.write(data)
                handle.flush()
                handle.truncate(65536)
                with mmap.mmap(handle.fileno(), 65536) as mapped:
                    mapped[32768:32768 + len(data)] = data
                os.fsync(handle.fileno())
                moved = root / f"moved-{index}"
                path.rename(moved)
                moved.unlink()
                handle.write(data)
            with path.open("ab") as handle:
                handle.write(data)
        return path.name, data

    # Hold a directory descriptor so unmount attempts must fail even if the
    # worker threads finish before the mount utility reaches the syscall.
    held = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    try:
        with ThreadPoolExecutor(max_workers=4) as pool:
            futures = [pool.submit(lane, index) for index in range(4)]
            for _ in range(4):
                result = subprocess.run(["umount", root], capture_output=True)
                assert result.returncode != 0 and os.path.ismount(root), "unmounted a busy volume"
                os.fsync(held)
            expected = dict(future.result(timeout=120) for future in futures)
    finally:
        os.close(held)
    volume.unmount()
    root = volume.mount("ro")
    for name, data in expected.items():
        assert (root / name).read_bytes() == data, f"concurrent lane {name} differs after remount"
    volume.unmount()
    print(f"  concurrent operations: {volume.check(scrub=True)}")


def fragmented_orphan(volume):
    """Deletion spans batches of nonadjacent backed checksum units."""
    root = volume.mount()
    path = root / "fragmented"
    fd = os.open(path, os.O_CREAT | os.O_RDWR, 0o644)
    try:
        for index in range(600):
            assert os.pwrite(fd, bytes([index % 256]) * 4096, index * 2 * 65536) == 4096
        os.fsync(fd)
    finally:
        os.close(fd)
    path.unlink()
    os.sync()
    volume.unmount()
    print(f"  fragmented orphan: {volume.check(scrub=True)}")


def unsupported_mount_options(volume):
    """Reject unsupported durability flags on initial mounts and remounts."""
    loop = subprocess.check_output(["losetup", "-f", "--show", volume.image], text=True).strip()
    try:
        for option in ("sync", "dirsync"):
            result = subprocess.run(["mount", "-i", "-t", "carryfs", "-o", option, loop, volume.point],
                                    capture_output=True)
            if result.returncode == 0:
                run("umount", volume.point)
                raise AssertionError(f"unsupported {option} mount succeeded")
    finally:
        detach(loop)
    volume.mount()
    for option in ("sync", "dirsync", "uid=1234", "gid=1234"):
        assert remount(volume, option) != 0, f"unsupported {option} remount succeeded"
    volume.unmount()
    print(f"  unsupported mount options: {volume.check()}")


def remount(volume, options):
    return subprocess.run(["mount", "-i", "-o", f"remount,{options}", volume.point], capture_output=True).returncode


def read_only_remount(volume):
    """`remount,ro` commits everything and then writes nothing."""
    root = volume.mount()
    (root / "before").write_bytes(b"x" * 100_000)
    with open(root / "open", "wb"):
        assert remount(volume, "ro") != 0, "remounted read-only under a writer"
    assert remount(volume, "ro") == 0
    try:
        (root / "refused").touch()
        raise AssertionError("created a file on a read-only mount")
    except OSError as error:
        assert error.errno == errno.EROFS, error
    copy = Volume.__new__(Volume)
    copy.cli, copy.image = volume.cli, volume.image.with_suffix(".copy")
    run("cp", "--sparse=always", volume.image, copy.image)
    print(f"  read-only remount: {copy.check(scrub=True)}")
    image = hashlib.sha256(volume.image.read_bytes()).digest()
    time.sleep(6)
    assert hashlib.sha256(volume.image.read_bytes()).digest() == image, "written while read-only"
    assert remount(volume, "rw") == 0
    (root / "after").write_bytes(b"y")
    volume.unmount()
    root = volume.mount("ro")
    assert (root / "after").read_bytes() == b"y"
    assert remount(volume, "rw") != 0, "a read-only mount became writable"
    volume.unmount()
    print(f"  writable again: {volume.check()}")


def clean_record(image):
    """The generation at which `image` was unmounted cleanly, or None.
    FORMAT.md section 3 describes the record."""
    with open(image, "rb") as source:
        root = os.pread(source.fileno(), 4096, 256 * 4096)
        page = os.pread(source.fileno(), 4096, 257 * 4096)
    if page == bytes(4096):
        return None
    assert page[:24] == b"CFSXCLEN" + root[24:40] and page[32:] == bytes(4064), page[:40]
    generation = struct.unpack_from("<Q", page, 24)[0]
    assert generation == struct.unpack_from("<Q", root, 48)[0], "stale record after an unmount"
    return generation


def kernel_log(text):
    """How often the driver logged `text`."""
    return subprocess.check_output(["dmesg"], text=True).count(text)


def await_kernel_log(text, before):
    """Wait until the driver has logged `text` more than `before` times."""
    deadline = time.monotonic() + 60
    while kernel_log(text) == before:
        assert time.monotonic() < deadline, f"the driver never logged: {text}"
        time.sleep(0.1)


CHECK_PASSED = "background check passed"
CHECK_FAILED = "background check found damage"


def clean_unmount(volume):
    """A clean unmount lets the next writable mount skip the full check, once.
    That mount checks beside its use, and leaves the next record only if the
    check passed or nothing changed."""
    from fuzz import reseal

    volume.mount()
    assert clean_record(volume.image) is None, "mounting kept mkfs's record"
    volume.unmount()
    assert clean_record(volume.image), "an unchanged volume lost its record"
    passed = kernel_log(CHECK_PASSED)
    root = volume.mount()
    (root / "file").write_bytes(b"x" * 100_000)
    assert remount(volume, "ro") == 0
    assert clean_record(volume.image) is None, "recorded changes that no check covered"
    assert remount(volume, "rw") == 0
    await_kernel_log(CHECK_PASSED, passed)
    assert remount(volume, "ro") == 0
    assert clean_record(volume.image), "read-only remount left no record"
    assert remount(volume, "rw") == 0
    assert clean_record(volume.image) is None
    volume.unmount()
    assert clean_record(volume.image)
    # A root that counts one free block too few, which only the check notices.
    with volume.image.open("r+b") as image:
        for block in (256, volume.image.stat().st_size // 4096 - 257):
            page = bytearray(os.pread(image.fileno(), 4096, block * 4096))
            struct.pack_into("<Q", page, 120, struct.unpack_from("<Q", page, 120)[0] - 1)
            reseal(page)
            os.pwrite(image.fileno(), page, block * 4096)
    failed = kernel_log(CHECK_FAILED)
    root = volume.mount()
    killed = volume.image.with_suffix(".killed")
    run("cp", "--sparse=always", volume.image, killed)
    await_kernel_log(CHECK_FAILED, failed)
    assert (root / "file").read_bytes() == b"x" * 100_000
    try:
        (root / "refused").touch()
        os.sync()
        raise AssertionError("wrote to a volume its background check refused")
    except OSError as error:
        assert error.errno in (errno.EIO, errno.EROFS), error
    volume.unmount()
    assert clean_record(volume.image) is None, "recorded a damaged volume as clean"
    loop = subprocess.check_output(["losetup", "-f", "--show", killed], text=True).strip()
    try:
        status = subprocess.run(["mount", "-i", "-t", "carryfs", loop, volume.point], capture_output=True).returncode
        if status == 0:
            run("umount", volume.point)
        assert status != 0, "a volume that was not unmounted skipped the check"
    finally:
        detach(loop)
    print("  clean unmount: the next mount checks in the background, and only the next")


def refill_after_remove(volume):
    """Space of a file removed while its data is still being written must serve
    the next file (fstests generic/102), and the mount limits such data."""
    root = volume.mount()
    limits = list(Path("/sys/class/bdi").glob("carryfs-*"))
    assert limits, "the mount has no dirty limit of its own"
    assert all((limit / "strict_limit").read_text().strip() == "1" for limit in limits)
    chunk = bytes(1 << 20)
    for _ in range(10):
        with (root / "refill").open("wb", buffering=0) as file:
            for _ in range(300):
                assert file.write(chunk) == len(chunk)
        (root / "refill").unlink()
    volume.unmount()
    print(f"  refill after remove: {volume.check()}")


def busy_background_check(volume):
    """The background check starts over around commits, reports no damage while
    pages are reused under it, and neither delays an unmount nor passes for a
    volume it did not finish."""
    root = volume.mount()
    for directory in range(40):
        (root / f"d{directory}").mkdir()
        for index in range(500):
            (root / f"d{directory}" / f"f{index}").touch()
    volume.unmount()
    # Changed after mkfs's record without a check: this mount checks first, and
    # the one after it skips that.
    volume.mount()
    volume.unmount()
    assert clean_record(volume.image)
    passed, failed = kernel_log(CHECK_PASSED), kernel_log(CHECK_FAILED)
    # Cold, so that the check has to read.
    Path("/proc/sys/vm/drop_caches").write_text("3")
    root = volume.mount()
    slowest, commits, deadline = 0, 0, time.monotonic() + 12
    while time.monotonic() < deadline:
        for index in range(20):
            (root / f"d{commits % 40}" / f"f{index}").rename(root / f"d{commits % 40}" / f"g{index}")
        started = time.monotonic()
        descriptor = os.open(root, os.O_RDONLY)
        os.fsync(descriptor)
        os.close(descriptor)
        slowest = max(slowest, time.monotonic() - started)
        for index in range(20):
            (root / f"d{commits % 40}" / f"g{index}").rename(root / f"d{commits % 40}" / f"f{index}")
        commits += 1
    await_kernel_log(CHECK_PASSED, passed)
    volume.unmount()
    assert kernel_log(CHECK_FAILED) == failed, "a commit made the check see damage"
    assert clean_record(volume.image)
    print(f"  busy background check: passed beside {commits} commits, slowest {slowest * 1000:.0f} ms; {volume.check()}")


def corrupt_records(volume):
    """Refuse cross-record corruption before repairing an invalid root mirror."""
    from fuzz import reseal

    root = volume.mount()
    for name in ("first", "second"):
        (root / name).write_bytes(b"x" * 65536)
    volume.unmount()

    def records(page):
        offset = 80
        for _ in range(struct.unpack_from("<H", page, 32)[0]):
            key_len, value_len = struct.unpack_from("<HH", page, offset)
            value = offset + 4 + key_len
            yield page[offset + 4:value], value, value_len
            offset = value + value_len

    baseline = volume.image.with_suffix(".baseline")
    run("cp", "--sparse=always", volume.image, baseline)
    for case in ("allocation count", "data cross-link", "directory cross-link", "allocation bitmap", "detached tree"):
        run("cp", "--sparse=always", baseline, volume.image)
        with volume.image.open("r+b") as image:
            def read(block):
                image.seek(block * 4096)
                return bytearray(image.read(4096))

            def write(block, page):
                reseal(page)
                image.seek(block * 4096)
                image.write(page)

            root = read(256)
            catalog = struct.unpack_from("<Q", root, 64)[0]
            page = read(catalog)
            assert page[14] == 0, "fixture catalog must fit in one leaf"
            inodes = [value for key, value, _ in records(page) if key[8] == 1 and page[value] == 1]
            entries = [value for key, value, _ in records(page) if key[8] == 2]
            extents = [value for key, value, _ in records(page) if key[8] == 3]
            assert len(inodes) == len(entries) == len(extents) == 2
            first = struct.unpack_from("<Q", page, extents[0])[0]
            if case == "allocation count":
                struct.pack_into("<Q", page, inodes[0] + 24, 0)
                write(catalog, page)
            elif case in ("data cross-link", "directory cross-link"):
                values = extents if case == "data cross-link" else entries
                page[values[1]:values[1] + 8] = page[values[0]:values[0] + 8]
                write(catalog, page)
            elif case == "allocation bitmap":
                block = struct.unpack_from("<Q", root, 80)[0]
                while True:
                    page = read(block)
                    candidates = [(key, value) for key, value, _ in records(page)
                                  if int.from_bytes(key, "big") <= first // 16384]
                    key, value = candidates[-1]
                    if page[14] == 0:
                        assert int.from_bytes(key, "big") == first // 16384
                        page[value + first % 16384 // 8] ^= 1 << (first % 8)
                        write(block, page)
                        break
                    block = struct.unpack_from("<Q", page, value)[0]
            else:
                block = struct.unpack_from("<Q", root, 96)[0]
                page = read(block)
                assert page[14] == 0, "fixture cleanup must fit in one leaf"
                jobs = [(bytes(key), bytes(page[value:value + length])) for key, value, length in records(page)]
                job = struct.unpack_from("<Q", root, 152)[0]
                jobs.append((b"\x02" + job.to_bytes(8, "big"),
                             struct.pack("<QBB6x", 2, 1, 4) + root[64:80]))
                payload = b"".join(struct.pack("<HH", len(key), len(value)) + key + value
                                   for key, value in sorted(jobs))
                page[80:] = payload + bytes(4096 - 80 - len(payload))
                struct.pack_into("<HH", page, 32, len(jobs), len(payload))
                generation = struct.unpack_from("<Q", root, 48)[0]
                struct.pack_into("<Q", page, 24, generation)
                struct.pack_into("<Q", root, 104, generation)
                write(block, page)
                struct.pack_into("<Q", root, 152, job + 1)
            write(256, root)
            # Without the clean-unmount record the mount checks everything.
            image.seek(257 * 4096)
            image.write(bytes(4096))
            blocks = volume.image.stat().st_size // 4096
            image.seek((blocks - 257) * 4096 + 4092)
            crc = bytearray(image.read(4))
            crc[0] ^= 1
            image.seek((blocks - 257) * 4096 + 4092)
            image.write(crc)
        checked = subprocess.run([volume.cli, "check", volume.image], capture_output=True, text=True)
        assert checked.returncode != 0, f"userspace checker accepted {case}"
        with volume.image.open("rb") as image:
            before = hashlib.file_digest(image, "sha256").digest()
        loop = subprocess.check_output(["losetup", "-f", "--show", volume.image], text=True).strip()
        try:
            result = subprocess.run(["mount", "-i", "-t", "carryfs", loop, volume.point], capture_output=True)
            if result.returncode == 0:
                run("umount", volume.point)
                raise AssertionError(f"native driver accepted {case}")
        finally:
            detach(loop)
        with volume.image.open("rb") as image:
            assert hashlib.file_digest(image, "sha256").digest() == before, f"{case}: failed mount changed the image"
        print(f"  {case}: rejected without writes or root repair; {checked.stderr.strip()}")


def direct_append(volume):
    """An O_DIRECT append writes back the EOF range before returning."""
    root = volume.mount()
    path = root / "append"
    payload = os.urandom(2 << 20)
    path.write_bytes(payload)
    with path.open("rb") as held:
        os.fsync(held.fileno())
    before = path.stat().st_blocks
    tail = os.urandom(65536)
    fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_DIRECT)
    try:
        assert os.lseek(fd, 0, os.SEEK_CUR) == 0
        assert os.write(fd, tail) == len(tail)
        assert os.fstat(fd).st_blocks >= before + len(tail) // 512, "direct append was not written back"
    finally:
        os.close(fd)
    limit = path.stat().st_size + 8192
    previous_limit = resource.getrlimit(resource.RLIMIT_FSIZE)
    try:
        resource.setrlimit(resource.RLIMIT_FSIZE, (limit, previous_limit[1]))
        fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_DIRECT)
        try:
            assert os.write(fd, tail) == 8192, "expected a partial direct append at the file-size limit"
            assert os.fstat(fd).st_blocks >= before + (len(tail) + 8192) // 512
        finally:
            os.close(fd)
    finally:
        resource.setrlimit(resource.RLIMIT_FSIZE, previous_limit)
    volume.unmount()
    root = volume.mount("ro")
    assert (root / "append").read_bytes() == payload + tail + tail[:8192]
    volume.unmount()
    print(f"  direct append: {volume.check(scrub=True)}")


TRACING = Path("/sys/kernel/tracing")


def folio_orders(path):
    """Read `path` cold and return the orders of the page-cache folios the
    read added, from the filemap tracepoint."""
    ino = os.stat(path).st_ino
    fd = os.open(path, os.O_RDONLY)
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    event = TRACING / "events/filemap/mm_filemap_add_to_page_cache"
    was_on = (TRACING / "tracing_on").read_text().strip()
    (TRACING / "trace").write_text("")
    (event / "filter").write_text(f"i_ino == {ino}")
    (event / "enable").write_text("1")
    (TRACING / "tracing_on").write_text("1")
    try:
        while os.read(fd, 1 << 20):
            pass
    finally:
        (TRACING / "tracing_on").write_text(was_on)
        (event / "enable").write_text("0")
        (event / "filter").write_text("0")
        os.close(fd)
    return [int(field.split("=")[1]) for line in (TRACING / "trace").read_text().splitlines()
            for field in line.split() if field.startswith("order=")]


def large_folios(volume):
    """A file read cold sits in folios of up to one 64 KiB checksum unit,
    and writes, mmap writes, and truncation inside such folios keep every
    byte, across a remount. Readahead grows folio orders as it goes, so the
    changes are made 12 MiB into a 16 MiB file, past the first windows."""
    size, base = 16 << 20, 12 << 20
    model = bytearray(os.urandom(size))
    root = volume.mount()
    path = root / "large"
    path.write_bytes(model)
    os.sync()
    volume.unmount()
    root = volume.mount()
    path = root / "large"
    orders = folio_orders(path)
    assert max(orders, default=0) >= 2, f"no large folios: orders {sorted(set(orders))}"
    assert max(orders) <= 4, f"a folio larger than a unit: orders {sorted(set(orders))}"
    with open(path, "r+b") as f:
        for offset, length in ((8192, 4096), (70_000, 100), (65536 - 10, 20)):
            data = os.urandom(length)
            f.seek(base + offset)
            f.write(data)
            model[base + offset:base + offset + length] = data
        f.flush()
        with mmap.mmap(f.fileno(), size) as mapped:
            mapped[base + 130_000:base + 130_500] = b"m" * 500
        model[base + 130_000:base + 130_500] = b"m" * 500
        os.fsync(f.fileno())
    end = base + 200_123
    os.truncate(path, end)
    del model[end:]
    with open(path, "r+b") as f:
        f.seek(base + 300_000)
        f.write(b"grown")
    model.extend(bytes(base + 300_000 - len(model)))
    model.extend(b"grown")
    assert path.read_bytes() == model, "content differs before remount"
    volume.unmount()
    root = volume.mount()
    assert (root / "large").read_bytes() == model, "content differs after remount"
    volume.unmount()
    print(f"  large folios (orders {sorted(set(orders))}): {volume.check(scrub=True)}")


def fsx(volume, operations, seed):
    """Random writes, truncates, mmap writes, reads, fsyncs, cache drops and
    remounts on one file, compared with an in-memory copy, as xfstests' fsx
    does. Whole-file reads after cache drops let readahead build large
    folios for the changes after them. Prints the seed, which reproduces a
    failure."""
    rng = random.Random(seed)
    limit = 8 << 20
    model = bytearray()
    root = volume.mount()
    path = root / "fsx"
    path.write_bytes(b"")
    for step in range(operations):
        choice = rng.random()
        if choice < 0.35:
            offset, length = rng.randrange(limit), rng.randrange(1, 70_000)
            data = rng.randbytes(length)
            with open(path, "r+b") as f:
                f.seek(offset)
                f.write(data)
            if offset > len(model):
                model.extend(bytes(offset - len(model)))
            model[offset:offset + length] = data
        elif choice < 0.45:
            size = rng.randrange(limit)
            os.truncate(path, size)
            del model[size:]
            model.extend(bytes(size - len(model)))
        elif choice < 0.6 and model:
            offset = rng.randrange(len(model))
            length = rng.randrange(1, min(20_000, len(model) - offset) + 1)
            data = rng.randbytes(length)
            with open(path, "r+b") as f, mmap.mmap(f.fileno(), len(model)) as mapped:
                mapped[offset:offset + length] = data
            model[offset:offset + length] = data
        elif choice < 0.65:
            assert path.read_bytes() == model, f"seed {seed} step {step}: content differs"
        elif choice < 0.8 and model:
            offset = rng.randrange(len(model))
            length = rng.randrange(1, 200_000)
            with open(path, "rb") as f:
                f.seek(offset)
                got = f.read(length)
            assert got == bytes(model[offset:offset + length]), f"seed {seed} step {step}: read differs"
        elif choice < 0.9:
            with open(path, "r+b") as f:
                os.fsync(f.fileno())
        elif choice < 0.98:
            fd = os.open(path, os.O_RDONLY)
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            os.close(fd)
        else:
            volume.unmount()
            root = volume.mount()
            path = root / "fsx"
        assert os.path.getsize(path) == len(model), f"seed {seed} step {step}: size differs"
    assert path.read_bytes() == model, f"seed {seed}: content differs"
    volume.unmount()
    root = volume.mount()
    assert (root / "fsx").read_bytes() == model, f"seed {seed}: content differs after remount"
    volume.unmount()
    print(f"  fsx seed {seed}, {operations} operations: {volume.check(scrub=True)}")


def data(volume, work):
    """Writes, overwrites, appends, sparse growth, and truncation, compared
    with the same changes made to a local copy."""
    source = work / "source"
    shutil.rmtree(source, ignore_errors=True)
    source.mkdir()
    for size in (0, 1, 4095, 4096, 65535, 65536, 65537, 131072, 1048699, 3_000_000):
        (source / f"size-{size}").write_bytes(os.urandom(size))
    with open(source / "sparse", "wb") as sparse:
        sparse.truncate(40 << 20)
        sparse.seek(30_000_000)
        sparse.write(b"middle")
    root = volume.mount()
    run("cp", "-a", f"{source}/.", root)

    def both(name, change):
        for base in (root, source):
            change(base / name)

    def overwrite(path):
        with open(path, "r+b") as f:
            f.seek(70_000)
            f.write(b"Z" * 5000)

    def far(path):
        with open(path, "r+b") as f:
            f.seek(5 * 65536 + 17)
            f.write(b"far")

    both("size-3000000", overwrite)
    both("size-4095", lambda p: p.open("ab").write(b"A" * 70_000))
    both("tail", lambda p: p.write_bytes(b"t" * 100))
    both("tail", far)
    both("size-1048699", lambda p: os.truncate(p, 200_000))
    both("size-131072", lambda p: os.truncate(p, 70_001))
    both("size-65537", lambda p: os.truncate(p, 300_000))
    # A writeback batch of 64 units that ends right before the stored
    # partial tail unit, which the rewrite grows. This used to hang
    # writeback (fstests generic/551).
    unit = 65536
    first, second = os.urandom(64 * unit + unit // 2), os.urandom(66 * unit)

    def batch_tail(path):
        path.write_bytes(first)
        os.sync()
        with open(path, "r+b") as f:
            f.write(second)
            os.fsync(f.fileno())

    both("batch-tail", batch_tail)
    volume.unmount()
    print(f"  data: {volume.check(scrub=True)}")
    root = volume.mount("ro")
    run("diff", "-r", "--no-dereference", source, root)
    volume.unmount()
    print("  data: content matches after remount")


def faulting_write(volume):
    """A write whose buffer faults part-way keeps the bytes it did not reach."""
    root = volume.mount()
    path = root / "kept"
    path.write_bytes(b"A" * 65536)
    os.sync()
    Path("/proc/sys/vm/drop_caches").write_text("3")
    libc = ctypes.CDLL(None, use_errno=True)
    libc.mmap.restype = ctypes.c_void_p
    libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, *[ctypes.c_int] * 3, ctypes.c_long]
    libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
    libc.write.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_size_t]
    page = mmap.PAGESIZE
    buffer = libc.mmap(None, 2 * page, mmap.PROT_READ | mmap.PROT_WRITE,
                       mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS, -1, 0)
    ctypes.memset(buffer, ord("B"), page)
    assert libc.munmap(buffer + page, page) == 0
    fd = os.open(path, os.O_WRONLY)
    written = max(libc.write(fd, buffer + page - 100, page), 0)
    os.close(fd)
    libc.munmap(buffer, page)
    assert path.read_bytes() == b"B" * written + b"A" * (65536 - written)
    volume.unmount()
    print(f"  faulting write: {written} bytes written; {volume.check(scrub=True)}")


def reclaim(volume):
    """Rewrites retire their old blocks; later commits reclaim them."""
    root = volume.mount()
    before = os.statvfs(root).f_bfree
    for _ in range(12):
        (root / "rewrite").write_bytes(os.urandom(8_000_000))
        os.sync()
    time.sleep(6)
    used = before - os.statvfs(root).f_bfree
    assert used < 2 * 8_000_000 // 4096, f"{used} blocks still used"
    # A deleted file retires one range larger than a reclaim batch (65,536
    # blocks); it must drain too, not stall all reclaim behind it.
    with open(root / "big", "wb") as f:
        for _ in range(300):
            f.write(os.urandom(1 << 20))
    os.sync()
    os.unlink(root / "big")
    os.sync()
    deadline = time.monotonic() + 60
    while before - os.statvfs(root).f_bfree > 2 * 8_000_000 // 4096:
        assert time.monotonic() < deadline, f"{before - os.statvfs(root).f_bfree} blocks still used"
        time.sleep(1)
    volume.unmount()
    print(f"  reclaim: {used} blocks in use after 12 rewrites of 1954, 300 MiB delete drained; {volume.check()}")


def fill(path, chunk):
    """Append synced chunks to `path` until one fails with ENOSPC.
    Unbuffered, so a failed chunk is not retried at close."""
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
    try:
        while True:
            try:
                if os.write(fd, os.urandom(chunk)) < chunk:
                    return
                os.fsync(fd)
            except OSError as error:
                assert error.errno == errno.ENOSPC, error
                return
    finally:
        os.close(fd)


def full_metadata(volume):
    """A volume filled to ENOSPC refuses links, but still removes files, and
    a preallocation that cannot fit takes no space."""
    root = volume.mount()
    before = os.statvfs(root).f_bfree
    with open(root / "huge", "wb") as f:
        try:
            os.posix_fallocate(f.fileno(), 0, 1 << 40)
            raise AssertionError("1 TiB fit")
        except OSError as error:
            assert error.errno == errno.ENOSPC, error
        assert os.fstat(f.fileno()).st_blocks == 0
    os.sync()
    assert before - os.statvfs(root).f_bfree < 64
    names = [root / f"file-{index}" for index in range(4)]
    for path in names:
        path.write_bytes(bytes(65536))
    for chunk in (1 << 20, 4096):
        fill(root / f"fill-{chunk}", chunk)
    links = 0
    try:
        while links < 200_000:
            os.link(names[links % 4], root / f"{links:07d}-{'x' * 199}")
            links += 1
        raise AssertionError("links never ran out of space")
    except OSError as error:
        assert error.errno == errno.ENOSPC, error
    os.unlink(names[0])
    os.truncate(root / f"fill-{1 << 20}", 0)
    os.sync()
    (root / "after").write_bytes(b"writable")
    volume.unmount()
    print(f"  full metadata: {links} links, then removals; {volume.check()}")


def shared_space(volume):
    """Files written, preallocated, and removed in parallel never fail while
    their total size fits, even if removed files' space is not free yet."""
    root = volume.mount()
    size = os.statvfs(root).f_bavail * 4096 // 6 & ~0xFFFF

    def cycle(name, allocate):
        for _ in range(100):
            with open(root / name, "wb") as f:
                if allocate:
                    os.posix_fallocate(f.fileno(), 0, size)
                else:
                    f.write(bytes(size))
            os.unlink(root / name)

    with ThreadPoolExecutor() as pool:
        for cycles in [pool.submit(cycle, f"file-{index}", index > 0) for index in range(5)]:
            cycles.result()
    volume.unmount()
    print(f"  shared space: 5 files of {size >> 20} MiB, 100 times each; {volume.check()}")


def full_write(volume):
    """Writes to a full volume fail with ENOSPC instead of being accepted
    and lost at writeback; dirtied units' space reservations all return."""
    root = volume.mount()
    (root / "mapped").write_bytes(bytes(65536))
    with open(root / "hole", "wb") as f:
        f.truncate(65536)
    os.sync()
    start = os.statvfs(root).f_bavail
    digest, written = hashlib.sha256(), 0
    fd = os.open(root / "fill", os.O_WRONLY | os.O_CREAT, 0o644)
    try:
        while True:
            chunk = os.urandom(1 << 20)
            count = os.write(fd, chunk)
            digest.update(chunk[:count])
            written += count
            assert written <= start * 4096, "writes accepted past the free space"
    except OSError as error:
        assert error.errno == errno.ENOSPC, error
    # Every accepted byte had space reserved, so writeback finds it.
    os.fsync(fd)
    os.close(fd)
    assert written > start * 4096 // 2, f"only {written} bytes fit"
    # A shared mapping dirtying a clean unit with no blocks needs space too:
    # SIGBUS. Rewriting a backed unit borrows the reserve its retired blocks
    # repay, so it is accepted.
    def map_write(name):
        return subprocess.run([sys.executable, "-c", (
            "import mmap, sys\n"
            "with open(sys.argv[1], 'r+b') as f:\n"
            "    m = mmap.mmap(f.fileno(), 0)\n"
            "    m[0] = 1\n"
        ), root / name]).returncode
    assert map_write("hole") == -signal.SIGBUS
    assert map_write("mapped") == 0
    volume.unmount()
    root = volume.mount("ro")
    data = (root / "fill").read_bytes()
    assert len(data) == written and hashlib.sha256(data).digest() == digest.digest()
    assert (root / "mapped").read_bytes()[:2] == b"\x01\x00"
    volume.unmount()
    root = volume.mount()
    os.unlink(root / "fill")
    os.sync()
    deadline = time.monotonic() + 60
    while os.statvfs(root).f_bavail < start - 64:
        assert time.monotonic() < deadline, f"{start - os.statvfs(root).f_bavail} blocks not returned"
        os.sync()
        time.sleep(1)
    volume.unmount()
    print(f"  full write: {written >> 20} MiB accepted and kept; {volume.check()}")


PUNCH_RACE_WRITER = """
import mmap, sys, time
deadline = time.monotonic() + float(sys.argv[2])
lost = rounds = 0
with open(sys.argv[1], 'r+b') as f:
    m = mmap.mmap(f.fileno(), 0)
    while time.monotonic() < deadline:
        rounds += 1
        value = rounds % 255 + 1
        m[5] = value
        for _ in range(200):
            pass
        lost += m[5] != value
print(rounds, lost)
"""


def punch_race(volume, seconds=10):
    """A shared-mapping write outside a hole is not dropped when the punch
    discards the cache of the units it touches."""
    libc = ctypes.CDLL(None, use_errno=True)
    libc.fallocate.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_longlong, ctypes.c_longlong]
    root = volume.mount()
    path = root / "race"
    path.write_bytes(b"x" * (4 * 65536))
    os.sync()
    writer = subprocess.Popen([sys.executable, "-c", PUNCH_RACE_WRITER, path, str(seconds)],
                              stdout=subprocess.PIPE, text=True)
    fd = os.open(path, os.O_RDWR)
    punches = 0
    try:
        while writer.poll() is None:
            # FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, leaving byte 5 outside.
            assert libc.fallocate(fd, 3, 17, 3 * 65536 - 10) == 0, os.strerror(ctypes.get_errno())
            punches += 1
    finally:
        os.close(fd)
    rounds, lost = map(int, writer.communicate()[0].split())
    assert lost == 0, f"{lost} of {rounds} mapped writes lost across {punches} punches"
    volume.unmount()
    print(f"  punch race: {rounds} mapped writes kept across {punches} punches; {volume.check()}")


def orphan(volume, work):
    """An unlinked file still open is durable as an orphan; mounting a copy
    of that state removes it."""
    root = volume.mount()
    (root / "keep").write_bytes(b"k")
    (root / "orphan").write_bytes(os.urandom(3_000_000))
    os.sync()
    held = open(root / "orphan", "rb")
    os.unlink(root / "orphan")
    os.sync()
    crashed = work / "crashed.img"
    run("cp", "--sparse=always", volume.image, crashed)
    held.close()
    volume.unmount()
    copy = Volume.__new__(Volume)
    copy.cli, copy.image, copy.point, copy.loop = volume.cli, crashed, volume.point, None
    assert os.listdir(copy.mount()) == ["keep"]
    copy.unmount()
    print(f"  orphan: removed at mount; {copy.check()}")


def fsync_crash(volume, work):
    """A snapshot after fsync contains the synced file.
    This does not simulate interrupted device writes or flushes.
    """
    root = volume.mount()
    (root / "before").write_bytes(b"b")
    os.sync()
    payload = os.urandom(200_000)
    with open(root / "synced", "wb") as f:
        f.write(payload)
        os.fsync(f.fileno())
    crashed = work / "fsync-crashed.img"
    run("cp", "--sparse=always", volume.image, crashed)
    with crashed.open("rb") as image:
        blocks = crashed.stat().st_size // 4096
        image.seek(256 * 4096)
        a = bytearray(image.read(4096))
        image.seek((blocks - 257) * 4096)
        b = bytearray(image.read(4096))
        for page in (a, b):
            page[40:48] = bytes(8)
            page[4092:4096] = bytes(4)
        assert a == b, "fsync returned before root B mirrored root A"
    volume.unmount()
    copy = Volume.__new__(Volume)
    copy.cli, copy.image, copy.point, copy.loop = volume.cli, crashed, volume.point, None
    result = copy.check()
    root = copy.mount("ro")
    assert (root / "synced").read_bytes() == payload
    copy.unmount()
    print(f"  fsync crash: synced file kept; {result}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, default=Path(__file__).resolve().parents[2] / "target/release/carryfs")
    parser.add_argument("--entries", type=int, default=3000)
    parser.add_argument("--fsx-operations", type=int, default=2000)
    parser.add_argument("--seed", type=int, default=random.randrange(1 << 32))
    args = parser.parse_args()
    if not module_loaded():
        sys.exit("load the module first: make build && insmod carryfs.ko")
    with tempfile.TemporaryDirectory(prefix="carryfs-kernel-") as directory:
        try:
            checks(args, Path(directory))
        finally:
            # A failed check leaves its volume mounted.
            for volume in list(Volume.mounted):
                volume.unmount()
    print("all checks passed")


def tmpfile_flood(volume, count=160000):
    """Hold many unnamed files open at once, then close them. Creating them
    only adds catalog and cleanup pages, draining the metadata workspace, and
    removing them supersedes those pages faster than release takes them;
    either overran the workspace bounds before transactions shrank with them
    (fstests generic/531)."""
    root = volume.mount()
    _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    limit = max(hard, count + 64)
    resource.setrlimit(resource.RLIMIT_NOFILE, (limit, limit))
    fds = []
    try:
        for _ in range(count):
            fds.append(os.open(root, os.O_TMPFILE | os.O_RDWR, 0o600))
    finally:
        for fd in fds:
            os.close(fd)
    assert len(fds) == count, len(fds)
    # Writable: the flood neither faulted the volume nor left it read-only.
    (root / "after").write_bytes(b"still writable")
    volume.unmount()
    print(f"  unnamed file flood: {count} open at once; {volume.check()}")


def checks(args, work):
    print("unnamed files and hole punching")
    volume = Volume(args.cli, work, "tmpfile-punch", 256)
    root = volume.mount()
    run(sys.executable, Path(__file__).with_name("tmpfile_and_punch.py"), root)
    volume.unmount()
    volume.check(scrub=True)
    print("hard links")
    volume = Volume(args.cli, work, "hardlinks", 256)
    script = Path(__file__).with_name("hardlinks.py")
    run(sys.executable, script, volume.mount(), "--keep")
    volume.unmount()
    volume.check(scrub=True)
    run(sys.executable, script, volume.mount(), "--verify-kept")
    volume.unmount()
    print("unnamed file flood")
    tmpfile_flood(Volume(args.cli, work, "tmpfile-flood", 2048))
    print("namespace")
    namespace(Volume(args.cli, work, "namespace", 1024), args.entries)
    print("case names")
    case_names(Volume(args.cli, work, "case-names", 512))
    print("case renames")
    case_renames(Volume(args.cli, work, "case-renames", 256))
    print("namespace times")
    namespace_times(Volume(args.cli, work, "namespace-times", 512))
    print("writeback times")
    writeback_times(Volume(args.cli, work, "writeback-times", 512))
    print("concurrent operations")
    concurrent_operations(Volume(args.cli, work, "concurrent", 512))
    print("fragmented orphan")
    fragmented_orphan(Volume(args.cli, work, "fragmented-orphan", 512))
    print("refill after remove")
    refill_after_remove(Volume(args.cli, work, "refill", 512))
    print("clean unmount")
    clean_unmount(Volume(args.cli, work, "clean-unmount", 256))
    busy_background_check(Volume(args.cli, work, "busy-check", 256))
    print("corrupt records")
    corrupt_records(Volume(args.cli, work, "corrupt-records", 256))
    print("unsupported mount options")
    unsupported_mount_options(Volume(args.cli, work, "unsupported-options", 256))
    print("read-only remount")
    read_only_remount(Volume(args.cli, work, "read-only-remount", 256))
    print("direct append")
    direct_append(Volume(args.cli, work, "direct-append", 512))
    print("large folios")
    large_folios(Volume(args.cli, work, "large-folios", 512))
    print("fsx")
    fsx(Volume(args.cli, work, "fsx", 512), args.fsx_operations, args.seed)
    print("listings")
    listings(Volume(args.cli, work, "listings", 512))
    print("data")
    data(Volume(args.cli, work, "data", 512), work)
    print("faulting write")
    faulting_write(Volume(args.cli, work, "faulting-write", 256))
    print("reclaim")
    reclaim(Volume(args.cli, work, "reclaim", 512))
    print("full write")
    full_write(Volume(args.cli, work, "full-write", 512))
    shared_space(Volume(args.cli, work, "shared-space", 330))
    print("full metadata")
    full_metadata(Volume(args.cli, work, "full-metadata", 256))
    print("punch race")
    punch_race(Volume(args.cli, work, "punch-race", 256))
    print("orphan")
    orphan(Volume(args.cli, work, "orphan", 512), work)
    print("fsync crash")
    fsync_crash(Volume(args.cli, work, "fsync-crash", 512), work)


def module_loaded():
    return any(line.split()[-1] == "carryfs" for line in Path("/proc/filesystems").read_text().splitlines())


if __name__ == "__main__":
    main()

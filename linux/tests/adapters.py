#!/usr/bin/env python3
"""Verify that mount.carryfs picks FUSE for `-o fuse` and the loaded native
driver by default, on one image, including hard links each engine makes and
the other reads. The image ends in a partial block, as partitions may, and
each engine records its clean unmount for the other."""

import os
from pathlib import Path
import subprocess
import tempfile
import time

from check import CHECK_PASSED, Volume, await_kernel_log, clean_record, detach, kernel_log, run


def fstype(point):
    return subprocess.check_output(["findmnt", "-n", "-o", "FSTYPE", "--target", point], text=True).strip()


def main():
    repo = Path(__file__).resolve().parents[2]
    run("modprobe", "fuse")
    with tempfile.TemporaryDirectory(prefix="carryfs-adapters-") as directory:
        work = Path(directory)
        volume = Volume(repo / "target/release/carryfs", work, "adapters", 256)
        os.truncate(volume.image, (256 << 20) + 3584)
        helper = work / "mount.carryfs"
        helper.symlink_to(repo / "target/release/carryfs-fuse")
        # The VM has no systemd manager. Run the requested daemon in the
        # foreground so its status and diagnostics stay with this test.
        launcher = work / "systemd-run"
        launcher.write_text('#!/bin/sh\nwhile [ "${1#--}" != "$1" ]; do shift; done\nexec "$@"\n')
        launcher.chmod(0o755)
        loop = subprocess.check_output(["losetup", "-f", "--show", volume.image], text=True).strip()
        daemon = None
        try:
            daemon = subprocess.Popen([helper, loop, volume.point, "-o", "fuse"], env={**os.environ, "PATH": f"{work}:{os.environ['PATH']}"})
            deadline = time.monotonic() + 30
            while not os.path.ismount(volume.point):
                assert daemon.poll() is None, "FUSE mount helper exited before mounting"
                assert time.monotonic() < deadline, "FUSE mount helper timed out"
                time.sleep(0.02)
            assert fstype(volume.point) == "fuseblk.carryfs"
            (volume.point / "from-fuse").write_bytes(b"fuse")
            os.link(volume.point / "from-fuse", volume.point / "fuse-link")
            # Idle long enough for the check that mkfs's record deferred.
            time.sleep(4)
            run("umount", volume.point)
            assert daemon.wait(timeout=30) == 0
            assert clean_record(volume.image), "FUSE left no clean-unmount record"
            # With the driver loaded, the default mount is native and the
            # helper returns once mount(2) succeeds.
            passed = kernel_log(CHECK_PASSED)
            run(helper, loop, volume.point)
            assert fstype(volume.point) == "carryfs"
            assert clean_record(volume.image) is None
            assert (volume.point / "from-fuse").read_bytes() == b"fuse"
            linked = os.stat(volume.point / "fuse-link")
            assert linked.st_ino == os.stat(volume.point / "from-fuse").st_ino
            assert linked.st_nlink == 2, linked.st_nlink
            (volume.point / "from-native").write_bytes(b"native")
            os.link(volume.point / "from-native", volume.point / "native-link")
            await_kernel_log(CHECK_PASSED, passed)
            run("umount", volume.point)
            assert clean_record(volume.image), "the driver left no clean-unmount record"
        finally:
            if os.path.ismount(volume.point):
                run("umount", volume.point)
            if daemon is not None and daemon.poll() is None:
                daemon.terminate()
                daemon.wait(timeout=30)
            detach(loop)
        print(f"helper used FUSE for -o fuse and native by default; native mount preserved data and links; {volume.check(scrub=True)}", flush=True)


if __name__ == "__main__":
    main()

import hashlib
import io
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


@unittest.skipUnless(sys.platform in ("linux", "darwin"), "Unix desktop installer")
class ManagerInstallTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name)
        self.platform = "macos-arm64" if sys.platform == "darwin" else "linux-x86_64"
        self.manager_asset = f"carryfs-manager-0.2.0-{self.platform}.tar.gz"
        self.payload = self.work / "installed"
        self.source = (ROOT / "install.sh").read_text().rsplit('\nmain "$@"', 1)[0]
        self.source = self.source.replace(
            "manager_target=/usr/local/libexec/carryfs-manager", 'manager_target="$FIXTURE/installed"'
        ).replace(
            r"manager_target=/Applications/CarryFS\ Manager.app", 'manager_target="$FIXTURE/installed"'
        )
        self.core = self.work / "VERSION"
        self.core.write_text("0.2.0\n")
        self.events = self.work / "events"
        self.bundle_bins = "CarryFS Manager.app/Contents/MacOS/" if self.platform == "macos-arm64" else ""
        self.archive()

    def archive(self, *, companion=True, tampered=False):
        files = {self.bundle_bins + "carryfs-manager": b"manager"}
        if companion:
            files[self.bundle_bins + "carryfs"] = b"companion"
        if self.bundle_bins:
            files["CarryFS Manager.app/Contents/Info.plist"] = b"plist"
        path = self.work / self.manager_asset
        with tarfile.open(path, "w:gz") as archive:
            # Release archives also include folders with spaces on macOS.
            for name, contents in files.items():
                member = tarfile.TarInfo(f"./{name}")
                member.size = len(contents)
                archive.addfile(member, io.BytesIO(contents))
        checksum = "0" * 64 if tampered else hashlib.sha256(path.read_bytes()).hexdigest()
        (self.work / "SHA256SUMS").write_text(f"{checksum}  {path.name}\n")

    def adapter_archive(self):
        path = self.work / f"carryfs-0.2.0-{self.platform}.tar.gz"
        files = {
            "VERSION": b"0.2.0\n",
            "carryfs": b"adapter",
            "install-system.sh": b'printf "adapter installed\\n" >> "$FIXTURE/events"\n',
        }
        if self.platform == "linux-x86_64":
            files.update(dict.fromkeys(("carryfs-fuse", "61-carryfs.rules", "mount_options.conf"), b"fixture"))
        else:
            files["carryfs.fs/Contents/Info.plist"] = b"plist"
            for name in ("mount_carryfs", "carryfs.util", "newfs_carryfs", "fsck_carryfs"):
                files[f"carryfs.fs/Contents/Resources/{name}"] = b"fixture"
        with tarfile.open(path, "w:gz") as archive:
            for name, contents in files.items():
                member = tarfile.TarInfo(f"./{name}")
                member.size = len(contents)
                archive.addfile(member, io.BytesIO(contents))
        with (self.work / "SHA256SUMS").open("a") as checksums:
            checksums.write(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n")

    def invoke(self, *args, answer="no", adapter_answer="no"):
        script = self.source + '''
prerequisites() {
    platform=$TEST_PLATFORM
    marker=$FIXTURE/VERSION
    adapter=$FIXTURE/adapter
}
download() {
    printf '%s\\n' "${1##*/}" >> "$FIXTURE/events"
    cp "$FIXTURE/${1##*/}" "$2" || die 'Unexpected download.'
}
confirm_install() {
    printf '%s\\n' "$1" >> "$FIXTURE/events"
    if [ "$1" = 'Reinstall CarryFS 0.2.0?' ]; then
        [ "$ADAPTER_ANSWER" = yes ]
        return
    fi
    [ "$ANSWER" = yes ]
}
sudo() { "$@"; }
main --version 0.2.0 --fuse "$@"
'''
        # --fuse only affects Linux. The archived source differs between platforms.
        return subprocess.run(
            ["sh", "-s", "--", *args], input=script, text=True, capture_output=True,
            env=dict(os.environ, FIXTURE=str(self.work), TEST_PLATFORM=self.platform, ANSWER=answer,
                     ADAPTER_ANSWER=adapter_answer),
        )

    def test_current_adapter_offers_and_installs_manager(self):
        result = self.invoke(answer="yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("already current", result.stdout)
        self.assertIn("Reinstall CarryFS 0.2.0?", self.events.read_text())
        self.assertIn("Also install CarryFS Manager", self.events.read_text())
        bins = self.payload / ("Contents/MacOS" if self.bundle_bins else "")
        self.assertEqual((bins / "carryfs").read_bytes(), b"companion")
        self.assertTrue(os.access(bins / "carryfs-manager", os.X_OK))
        self.assertEqual((self.payload / ".carryfs-installed").read_text().strip(), "0.2.0")

    def test_reinstalling_the_adapter_does_not_require_reinstalling_manager(self):
        self.assertEqual(self.invoke("--manager", "--yes").returncode, 0)
        self.events.unlink()
        self.adapter_archive()
        result = self.invoke("--manager", adapter_answer="yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        events = self.events.read_text()
        self.assertIn("Reinstall CarryFS Manager 0.2.0?", events)
        self.assertIn("adapter installed", events)
        self.assertNotIn(self.manager_asset, events)

    def test_unattended_and_declined_installs_leave_manager_out(self):
        result = self.invoke("--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.events.exists())
        result = self.invoke(answer="no")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn(self.manager_asset, self.events.read_text())
        self.assertFalse(self.payload.exists())

    def test_explicit_opt_in_requires_verified_archive_and_companion(self):
        self.archive(tampered=True)
        result = self.invoke("--manager", "--yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Checksum mismatch", result.stderr)
        self.archive(companion=False)
        result = self.invoke("--manager", "--yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing carryfs", result.stderr)
        self.assertFalse(self.payload.exists())

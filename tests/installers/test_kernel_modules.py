import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux module publisher")
class KernelModulesTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name)
        self.env = dict(os.environ, PATH=f"{self.work}{os.pathsep}{os.environ['PATH']}")

    def tool(self, name, script):
        path = self.work / name
        path.write_text(script)
        path.chmod(0o755)
        return path

    def test_publish_recovers_from_partial_uploads(self):
        self.tool("gh", f"#!{sys.executable}\n" + r"""
import hashlib, json, os, sys
from pathlib import Path

args = sys.argv[1:]
state = Path(os.environ["ASSETS"])
assets = json.loads(state.read_text())
if args[:2] == ["api", "--method"]:
    del assets[args[3].rsplit("/", 1)[-1]]
elif args[:2] == ["api", "--paginate"]:
    for name, content in assets.items():
        digest = hashlib.sha256(bytes.fromhex(content)).hexdigest()
        print(f"{name}\t{name}\tuploaded\tsha256:{digest}")
    sys.exit(0)
elif args[0] == "api":
    print(42)
    sys.exit(0)
else:
    assert args[:3] == ["release", "upload", "v0.3.0"], args
    name = args[3]
    assert name not in assets, f"duplicate upload for {name}"
    if name.endswith(".sha256"):
        assert name.removesuffix(".sha256") in assets, "checksum uploaded first"
    else:
        assert name + ".sha256" not in assets, "orphaned checksum still published"
    assets[name] = Path(name).read_bytes().hex()
state.write_text(json.dumps(assets))
""")
        name = "carryfs-0.3.0-linux-module-arch-7.3.0-arch1-1.ko"
        checksum = name + ".sha256"
        for existing, staged, binary in (
                ({}, True, b"rebuilt"),
                ({checksum: b"orphaned checksum".hex()}, True, b"rebuilt"),
                ({name: b"published".hex()}, True, b"published"),
                ({name: b"published".hex()}, False, b"published")):
            with self.subTest(existing=existing, staged=staged):
                assets = self.work / "assets.json"
                assets.write_text(json.dumps(existing))
                out = self.work / "modules"
                out.mkdir(exist_ok=True)
                if staged:
                    (out / name).write_bytes(b"rebuilt")
                    digest = hashlib.sha256(b"rebuilt").hexdigest()
                    (out / checksum).write_text(f"{digest}  {name}\n")
                else:
                    (out / name).unlink(missing_ok=True)
                    (out / checksum).unlink(missing_ok=True)
                command = ["bash", str(ROOT / "scripts/publish-kernel-modules.sh"),
                           "carry-fs/carryfs", "v0.3.0", str(out)]
                for _ in range(2):
                    result = subprocess.run(command, env=dict(self.env, ASSETS=str(assets)),
                                            capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    digest = hashlib.sha256(binary).hexdigest()
                    self.assertEqual(json.loads(assets.read_text()), {
                        name: binary.hex(),
                        checksum: f"{digest}  {name}\n".encode().hex(),
                    })

    def test_failed_kernel_dependencies_do_not_skip_later_kernels(self):
        kernels = ["7.0.0-10-generic", "7.0.0-11-generic"]
        (self.work / "etc").mkdir()
        (self.work / "etc/os-release").write_text("ID=ubuntu\nVERSION_ID=26.04\nVERSION_CODENAME=test\n")
        apt_sources = self.work / "etc/apt/sources.list.d"
        apt_sources.mkdir(parents=True)
        (apt_sources / "ubuntu.sources").write_text("Suites: test-updates\n")
        for kernel, rust in zip(kernels, ("1.99", "1.100")):
            headers = self.work / f"usr/src/linux-headers-{kernel}/include/config"
            headers.mkdir(parents=True)
            (headers / "auto.conf").write_text(f'CONFIG_RUSTC_VERSION_TEXT="rustc {rust}.0"\n')
        self.tool("apt-cache", "#!/bin/sh\n"
                  f"if [ \"$1\" = search ]; then printf 'linux-headers-%s\\n' {' '.join(kernels)}; fi\n")
        self.tool("apt-get", '#!/bin/sh\ncase "$*" in *rustc-1.99) exit 1 ;; esac\n')
        self.tool("modinfo", f"#!/bin/sh\nprintf '%s SMP\\n' {kernels[1]}\n")
        source = self.work / "source"
        (source / "scripts").mkdir(parents=True)
        (source / "linux").mkdir()
        (source / "Cargo.toml").write_text('version = "0.3.0"\n')
        self.tool("source/scripts/kernel-build.sh",
                  '#!/bin/sh\ncd "$(dirname "$0")/.." && printf "module" > linux/carryfs.ko\n')
        build = (ROOT / "scripts/kernel-modules.sh").read_text()
        for prefix in ("/etc", "/usr/src"):
            build = build.replace(prefix, str(self.work) + prefix)
        script = self.tool("build.sh", build)
        out = self.work / "modules"
        result = subprocess.run(["bash", script, source, out], env=self.env, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"failed to build for: {kernels[0]}", result.stderr)
        name = f"carryfs-0.3.0-linux-module-ubuntu-26.04-{kernels[1]}.ko"
        self.assertEqual(sorted(path.name for path in out.iterdir()), [name, name + ".sha256"])

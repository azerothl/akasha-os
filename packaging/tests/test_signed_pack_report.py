"""Exercise the Preview report CLI with signed, local-only release assets."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

PACKAGING = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PACKAGING))
from module_pack_release import MODULES, create_archive, replace_module_metadata


class SignedPackReportTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.script = self.root / "packaging/release_cost_report.py"
        self.script.parent.mkdir()
        for filename in ("release_cost_report.py", "module_pack_release.py",
                         "module_pack_reuse.py", "module_pack_inputs.py"):
            shutil.copyfile(PACKAGING / filename, self.script.parent / filename)
        self.key = Ed25519PrivateKey.generate()
        self.public = self.key.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw).hex().encode()
        pinned = self.root / "share/modules/catalogue.pub"
        pinned.parent.mkdir(parents=True)
        pinned.write_bytes(self.public)
        self.optional = {"canvas", "create", "illustration-studio"}

    def stage(self, platform="windows-x64"):
        dist = self.root / platform
        self.package = dist / f"AgentOS-Preview-1-{platform}"
        shared = self.package / "share/modules"
        shared.mkdir(parents=True)
        self.packs = dist / "module-packs"
        self.index = self.packs / f"aos-module-catalogue-{platform}.yaml"
        self.expected = {}
        index = "version: 1\nentries:\n"
        for module in sorted(MODULES):
            package = (self.root if module in self.optional else shared) / f"{module}.aospkg"
            package.mkdir(exist_ok=True)
            wasm = b"\x00asm\x01\x00\x00\x00"
            digest = hashlib.sha256(wasm).hexdigest()
            (package / "module.wasm").write_bytes(wasm)
            (package / "manifest.yaml").write_text(
                f"name: {module}\nversion: 1.0.0\nhash: {digest}\nmin_os_api: 1\n"
            )
            input_hash = hashlib.sha256(module.encode()).hexdigest()
            name = f"aos-module-{module}-{platform}-{input_hash}.zip"
            sha, size = create_archive(package, self.packs / name)
            url = f"https://github.com/example/project/releases/download/v1/{name}"
            index += f'  - name: {module}\n    version: "1.0.0"\n    hash: sha256:{digest}\n'
            index = replace_module_metadata(index, module, "1.0.0", digest, 1, platform,
                                            url, sha, size, input_hash)
            self.expected[module] = (name, sha, size, module in self.optional)
        data = index.encode()
        signature = self.key.sign(data).hex().encode()
        self.index.write_bytes(data)
        self.index.with_suffix(".yaml.sig").write_bytes(signature)
        (shared / "catalogue.yaml").write_bytes(data)
        (shared / "catalogue.yaml.sig").write_bytes(signature)
        (shared / "catalogue.pub").write_bytes(self.public)
        self.archive = dist / "preview.zip"
        if platform == "linux-x64":
            self.archive = dist / "preview.tar.gz"
            with tarfile.open(self.archive, "w:gz") as archive:
                archive.add(self.package, arcname=self.package.name)
        else:
            with zipfile.ZipFile(self.archive, "w") as archive:
                base = dist if platform == "macos-arm64" else self.package
                for file in shared.rglob("*"):
                    if file.is_file():
                        archive.write(file, file.relative_to(base).as_posix())
        self.report = dist / "report.json"
        self.env = os.environ | {
            "AOS_MODULE_PACK_RELEASE_TAG": "v1", "GITHUB_REPOSITORY": "example/project",
            "AOS_OPTIONAL_MODULES": ",".join(sorted(self.optional)),
            "AOS_RELEASE_COST_COMPONENT_ZIPS": "false",
        }

    def run_report(self):
        return subprocess.run(
            [sys.executable, "-B", str(self.script), "--platform", self.archive.parent.name,
             "--package-dir", str(self.package), "--archive", str(self.archive),
             "--report", str(self.report)],
            env=self.env, capture_output=True, text=True,
        )

    def test_exact_pack_measurements_survive_log_recovery_on_all_layouts(self):
        for platform in ("windows-x64", "linux-x64", "macos-arm64"):
            with self.subTest(platform=platform):
                self.stage(platform)
                result = self.run_report()
                self.assertEqual(result.returncode, 0, result.stderr)
                payload = result.stdout.split("AOS_RELEASE_COST_JSON_BEGIN\n", 1)[1]
                report = json.loads(payload.split("\nAOS_RELEASE_COST_JSON_END", 1)[0])
                self.assertEqual(report, json.loads(self.report.read_text()))
                self.assertEqual(report["archive"]["bytes"], self.archive.stat().st_size)
                self.assertGreaterEqual(report["module_pack_verification_ms"], 0)
                self.assertIn("| `notes` | yes |", result.stdout)
                self.assertIn("| `create` | no |", result.stdout)
                self.assertEqual(
                    {p["module"]: (p["asset"], p["sha256"], p["bytes"], p["optional"])
                     for p in report["module_packs"]}, self.expected,
                )

    def test_invalid_assets_fail_before_emitting_measurements(self):
        self.stage()
        pack = self.packs / self.expected["create"][0]
        original = pack.read_bytes()
        for data, message in [(None, "missing"), (original[:-1], "size"), (b"x" + original[1:], "SHA-256")]:
            with self.subTest(message=message):
                if data is None:
                    pack.unlink()
                else:
                    pack.write_bytes(data)
                result = self.run_report()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
                self.assertNotIn("AOS_RELEASE_COST_JSON_BEGIN", result.stdout)
                self.assertFalse(self.report.exists())

    def test_archive_cannot_silently_rebundle_an_optional_module(self):
        self.stage("macos-arm64")
        with zipfile.ZipFile(self.archive, "a") as archive:
            archive.writestr(f"{self.package.name}/share/modules/canvas.aospkg/module.wasm", b"copy")
        result = self.run_report()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("canvas", result.stderr)
        self.assertFalse(self.report.exists())

    def test_stale_signed_index_is_not_a_new_release(self):
        self.stage()
        self.env["AOS_MODULE_PACK_RELEASE_TAG"] = "v2"
        result = self.run_report()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("URL", result.stderr)
        self.assertFalse(self.report.exists())

    def test_staged_catalogue_must_match_the_verified_export(self):
        self.stage("linux-x64")
        staged = self.package / "share/modules/catalogue.yaml"
        staged.write_bytes(staged.read_bytes() + b"# different copy\n")
        result = self.run_report()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("differs", result.stderr)
        self.assertFalse(self.report.exists())

    def test_export_signature_is_required_even_if_both_copies_agree(self):
        self.stage()
        for signature in (self.index.with_suffix(".yaml.sig"), self.package / "share/modules/catalogue.yaml.sig"):
            signature.write_bytes(self.key.sign(b"unrelated catalogue").hex().encode())
        result = self.run_report()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("invalid signed module index", result.stderr)
        self.assertFalse(self.report.exists())

    def test_non_publishing_run_ignores_old_pack_assets(self):
        self.stage()
        self.index.unlink()
        self.env["AOS_MODULE_PACK_RELEASE_TAG"] = ""
        result = self.run_report()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(json.loads(self.report.read_text()).get("module_packs"))

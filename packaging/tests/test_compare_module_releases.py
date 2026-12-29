"""Offline release comparison and invalid-evidence cases."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

PACKAGING = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PACKAGING))
from compare_module_releases import MODULES, OPTIONAL, PHASES, PLATFORMS, SETUP, compare


def report(platform, run):
    reuse = run == 2
    mode = "require" if reuse else "off"
    packs, decisions = [], []
    for module in sorted(MODULES):
        digest = hashlib.sha256(module.encode()).hexdigest()
        packs.append(dict(module=module, version="1", bytes=11, sha256=digest, input_sha256=digest,
                          asset=f"aos-module-{module}-{platform}-{digest}.zip", optional=module in OPTIONAL))
        row = dict(module=module, platform=platform, input_sha256=digest, mode=mode, outcome="build")
        if reuse:
            row.update(outcome="restored", archive_sha256="sha256:" + digest, source_release="v1")
        decisions.append(row)
    archive = "preview.tar.gz" if platform == "linux-x64" else "preview.zip"
    return dict(schema_version=1, platform=platform, run_id=str(run), run_attempt="1",
                repository="example/project", commit=str(run) * 40, module_pack_release_tag=f"v{run}",
                cache_profile_requested="cold", module_reuse_mode=mode, module_reuse=decisions,
                module_packs=packs, archive=dict(path=archive, bytes=100 + run, sha256="d" * 64),
                module_pack_verification_ms=10,
                timings=[dict(phase=name, duration_ms=100 // run) for name in PHASES])


class CompareTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dirs = [Path(temp.name) / mode for mode in ("build", "reuse")]
        for run, folder in enumerate(self.dirs, 1):
            folder.mkdir()
            jobs = []
            for platform in sorted(PLATFORMS):
                (folder / f"release-cost-{platform}.json").write_text(json.dumps(report(platform, run)))
                name = platform.split("-")[0]
                jobs.append(dict(name=name, conclusion="success", run_id=run, run_attempt=1,
                                 head_sha=str(run) * 40, steps=[
                                     dict(name=step, conclusion="success", started_at="2026-01-01T10:00:00Z",
                                          completed_at="2026-01-01T10:00:03Z") for step in SETUP[name]
                                 ]))
            (folder / "jobs.json").write_text(json.dumps(dict(jobs=jobs)))

    def test_strict_cli_shows_observed_deltas_and_preserves_unknown_baselines(self):
        result = subprocess.run([sys.executable, "-B", str(PACKAGING / "compare_module_releases.py"),
                                 *map(str, self.dirs), "--require-timings"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        platforms = json.loads(result.stdout)["platforms"]
        self.assertEqual(platforms.keys(), PLATFORMS)
        for row in platforms.values():
            self.assertEqual(row["restored_packs"].keys(), MODULES)
            self.assertEqual(row["optional_download_bytes"], 33)
            self.assertEqual(row["base_archive_bytes"]["reuse_minus_build"], 1)
            self.assertEqual(row["timings_ms"]["wasm-build"]["reuse_minus_build"], -50)
            self.assertEqual(row["timings_ms"]["Install Rust"]["build"], 3000)
            self.assertIsNone(row["timings_ms"]["wasm-build"]["baseline_444"])
        linux = platforms["linux-x64"]
        self.assertEqual(linux["base_archive_bytes"]["baseline_444"], 942589774)
        self.assertEqual(linux["timings_ms"]["wasm-modules"]["baseline_444"], 170000)
        self.assertIsNone(linux["timings_ms"]["package-build"]["baseline_444"])

    def test_missing_toolchain_timings_are_never_inferred(self):
        (self.dirs[1] / "jobs.json").unlink()
        linux = compare(*self.dirs)["platforms"]["linux-x64"]
        self.assertIn("Install Rust", linux["missing_timings"])
        self.assertIsNone(linux["timings_ms"]["Install Rust"]["reuse_minus_build"])
        with self.assertRaisesRegex(ValueError, "incomplete timings"):
            compare(*self.dirs, require_timings=True)

    def test_rejects_mixed_jobs_or_platforms(self):
        path = self.dirs[1] / "jobs.json"
        jobs = json.loads(path.read_text())
        jobs["jobs"][0]["run_attempt"] = 2
        path.write_text(json.dumps(jobs))
        with self.assertRaisesRegex(ValueError, "attempt"):
            compare(*self.dirs)
        path.unlink()
        item = self.dirs[1] / "release-cost-macos-arm64.json"
        copy = self.dirs[1] / "release-cost-copy.json"
        copy.write_bytes(item.read_bytes())
        with self.assertRaisesRegex(ValueError, "duplicate platform"):
            compare(*self.dirs)
        copy.unlink()
        item.unlink()
        with self.assertRaisesRegex(ValueError, "one report per platform"):
            compare(*self.dirs)

    def test_rejects_inconsistent_restore_evidence(self):
        for change in (
            lambda r: r.update(run_id="1"),
            lambda r: r.update(cache_profile_requested="reuse"),
            lambda r: r["module_packs"].pop(),
            lambda r: r["module_packs"][0].update(sha256="0" * 64),
            lambda r: r["module_packs"][0].update(bytes=12),
            lambda r: r["module_packs"][0].update(version="2"),
            lambda r: r["module_reuse"].append(r["module_reuse"][0]),
            lambda r: r["module_reuse"][0].update(outcome="build"),
            lambda r: r["module_reuse"][0].update(source_release="v0"),
            lambda r: r["module_reuse"][0].update(input_sha256="a" * 64),
            lambda r: r["timings"][0].update(duration_ms=-1),
        ):
            with self.subTest(change=change):
                data = report("linux-x64", 2)
                change(data)
                (self.dirs[1] / "release-cost-linux-x64.json").write_text(json.dumps(data))
                with self.assertRaises(ValueError):
                    compare(*self.dirs)

    @unittest.skipIf(sys.platform == "win32", "Bash packaging runs on Linux and macOS")
    def test_shell_packagers_parse(self):
        for script in ("build-preview.sh", "build-preview-macos.sh"):
            subprocess.run(["bash", "-n", str(PACKAGING / script)], check=True)

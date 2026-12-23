"""Read-only fail-closed source/candidate provenance tests, no services/Cargo."""
import copy
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[3]
EVIDENCE = ROOT / "target/apollo-adaptive-multicore/predeploy-evidence"
SPEC = importlib.util.spec_from_file_location(
    "native_predeploy_evidence", ROOT / "scripts/analysis/native_predeploy_evidence.py"
)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class PredeploySourceSealingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.source_file = EVIDENCE / "source.json"
        cls.baseline_file = EVIDENCE / "baseline.json"
        cls.source = json.loads(cls.source_file.read_text())

    def test_untouched_source_archive_verifies(self):
        verified = MODULE.verify_source(self.source_file)
        self.assertEqual(verified["archive_sha256"], self.source["archive_sha256"])
        self.assertGreater(len(verified["files"]), 100)
        self.assertEqual(
            len(MODULE.verified_archive_members(verified)), len(verified["files"])
        )

    def test_read_only_baseline_must_have_real_cycle_progress(self):
        baseline = MODULE.validate_baseline_file(self.baseline_file)
        self.assertGreater(baseline["cycles_delta"], 0)
        altered = copy.deepcopy(baseline)
        altered["cycles_delta"] = 0
        with tempfile.TemporaryDirectory() as temp:
            file = Path(temp) / "baseline.json"
            file.write_text(json.dumps(altered))
            with self.assertRaisesRegex(ValueError, "schema/progress"):
                MODULE.validate_baseline_file(file)

    def test_staged_git_commit_contains_verbatim_source_and_rejects_tampering(self):
        with tempfile.TemporaryDirectory(dir=EVIDENCE) as temp:
            stage = MODULE.stage_source(self.source_file, Path(temp))
            sha = MODULE.verify_staged_source(self.source, stage)
            self.assertEqual(len(sha), 40)
            file = stage / "Cargo.lock"
            file.chmod(0o644)
            file.write_bytes(file.read_bytes() + b"\n# tampered\n")
            with self.assertRaisesRegex(ValueError, "staged source mismatch"):
                MODULE.verify_staged_source(self.source, stage)

    def test_snapshot_rejects_rewritten_file_digest(self):
        altered = copy.deepcopy(self.source)
        modified = next(x for x in altered["files"] if x["type"] == "file")
        modified["sha256"] = "0" * 64
        with tempfile.TemporaryDirectory() as temp:
            file = Path(temp) / "source.json"
            file.write_text(json.dumps(altered))
            with self.assertRaisesRegex(ValueError, "source snapshot differs"):
                MODULE.verify_source(file)

    def test_snapshot_rejects_rewritten_archive_digest(self):
        altered = copy.deepcopy(self.source)
        altered["archive_sha256"] = "0" * 64
        with tempfile.TemporaryDirectory() as temp:
            file = Path(temp) / "source.json"
            file.write_text(json.dumps(altered))
            with self.assertRaisesRegex(ValueError, "source archive changed"):
                MODULE.verify_source(file)

    def test_seal_rejects_manifest_without_source_build_binding(self):
        original = MODULE.manifest_values
        MODULE.manifest_values = lambda: {
            "schema": "4", "profile": "adaptive-multicore",
            "rust_target_cpu": "apple-a14",
            "source_snapshot_sha256": "0" * 64,
        }
        try:
            with tempfile.TemporaryDirectory() as temp:
                with self.assertRaisesRegex(ValueError, "not attested to this exact source"):
                    MODULE.seal(Path(temp) / "candidate.json",
                                self.source_file, self.baseline_file)
        finally:
            MODULE.manifest_values = original

    def test_duplicate_manifest_key_is_rejected_before_any_artifact_claim(self):
        original = MODULE.BUILD_MANIFEST
        try:
            with tempfile.TemporaryDirectory() as temp:
                MODULE.BUILD_MANIFEST = Path(temp) / "manifest"
                MODULE.BUILD_MANIFEST.write_text("schema=4\nschema=4\n")
                with self.assertRaisesRegex(ValueError, "duplicate"):
                    MODULE.manifest_values()
        finally:
            MODULE.BUILD_MANIFEST = original

    def test_cargo_artifact_paths_must_be_current_release_not_old_or_cross_target(self):
        names = (
            "apollo-optimizerd", "apollo-optimizerctl",
            "apollo-context-agent", "apollo-web-bridge",
        )
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            release = root / "release"
            events = [
                {
                    "reason": "compiler-artifact",
                    "target": {"name": name, "kind": ["bin"]},
                    "executable": str(release / name),
                    "fresh": False,
                }
                for name in names
            ]
            log = root / "cargo-events.jsonl"
            def save():
                log.write_text("".join(json.dumps(event) + "\n" for event in events))
            save()
            MODULE.verify_cargo_artifacts(log, release)
            events[0]["executable"] = str(root / "other-triple/release/apollo-optimizerd")
            save()
            with self.assertRaisesRegex(ValueError, "outside expected"):
                MODULE.verify_cargo_artifacts(log, release)
            events[0]["executable"] = str(release / names[0])
            events[1]["fresh"] = True
            save()
            with self.assertRaisesRegex(ValueError, "reused a prior"):
                MODULE.verify_cargo_artifacts(log, release)


if __name__ == "__main__":
    unittest.main()

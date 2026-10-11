#!/usr/bin/env python3
"""Cargo emits ordinary binaries alongside integration-test harnesses."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


def artifact(path, is_test, kind="test"):
    return {"reason": "compiler-artifact", "executable": path,
            "profile": {"test": is_test}, "target": {"kind": [kind]}}


class TestArtifactSelection(unittest.TestCase):
    def select(self, events):
        with tempfile.NamedTemporaryFile(mode="w", suffix=".jsonl") as stream:
            for event in events:
                stream.write(json.dumps(event) + "\n")
            stream.flush()
            return subprocess.run(
                ["python3", str(ROOT / "scripts/list-test-executables.py"), stream.name],
                capture_output=True, text=True,
            )

    def test_ordinary_daemon_is_never_selected(self):
        result = self.select([artifact("/target/daemon", False, "bin"),
                              artifact("/target/integration-test", True)])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines(), ["/target/integration-test"])

    def test_bin_kind_test_harness_is_selected(self):
        result = self.select([artifact("/target/daemon-harness", True, "bin")])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines(), ["/target/daemon-harness"])

    def test_paths_with_spaces_and_duplicates(self):
        event = artifact("/project with spaces/target/test", True)
        result = self.select([event, event])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines(), [event["executable"]])

    def test_absent_or_non_boolean_test_flag_is_rejected(self):
        for value in [None, False, "true", 1]:
            with self.subTest(value=value):
                result = self.select([artifact("/target/daemon", value)])
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

    def test_no_executable_harness_is_a_failure(self):
        result = self.select([{"reason": "build-finished", "success": True},
                              artifact(None, True)])
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main(verbosity=2)

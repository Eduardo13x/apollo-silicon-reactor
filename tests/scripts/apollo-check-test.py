#!/usr/bin/env python3
"""Exercise the real wrapper with isolated cases and a fake Cargo boundary."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class WrapperContract(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="apollo-wrapper-")
        self.addCleanup(self.directory.cleanup)
        self.tmp = Path(self.directory.name)
        self.cases = self.tmp / "cases.json"
        self.summary = self.tmp / "summary.json"
        self.runner = self.tmp / "fake cargo"
        self.log = self.tmp / "argv.txt"
        self.runner.write_text(
            '#!/bin/bash\n'
            'printf "%s\\n" "$PWD" "$@" > "$APOLLO_WRAPPER_ARGV"\n'
            'printf "test result: ok. 1 passed; 0 failed; 0 ignored\\n"\n'
            'exit "${APOLLO_WRAPPER_EXIT:-0}"\n'
        )
        self.runner.chmod(0o755)
        self.env = dict(os.environ)
        self.env.update({
            "PATH": "/usr/bin:/bin",
            "APOLLO_CHECK_CASES": str(self.cases),
            "APOLLO_CHECK_SUMMARY": str(self.summary),
            "APOLLO_CHECK_CARGO": str(self.tmp / "missing-cargo"),
            "APOLLO_WRAPPER_ARGV": str(self.log),
            "APOLLO_HW_CORES_OVERRIDE": "10",
            "APOLLO_P_CORES_OVERRIDE": "4",
            "APOLLO_E_CORES_OVERRIDE": "6",
        })

    def invoke(self, selectors, selector="case", **env):
        self.cases.write_text(json.dumps({"version": 1, "selectors": selectors}))
        return subprocess.run(
            [str(ROOT / "tools/apollo-check"), selector],
            cwd=self.tmp, env=dict(self.env, **env), capture_output=True, text=True,
        )

    def test_required_skip_reports_skip_without_cargo(self):
        result = self.invoke({"case": {"required": True, "cargo_args": ["__skip__"]}})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("skipped", result.stderr)
        self.assertEqual(json.loads(self.summary.read_text())["failed"], ["case:skipped-required"])
        self.assertFalse(self.log.exists())

    def test_empty_and_unknown_selectors_precede_runner_discovery(self):
        for cases, expected in [({}, "empty selector"), ({"valid": {"cargo_args": ["test"]}}, "unknown selector")]:
            with self.subTest(expected=expected):
                result = self.invoke(cases)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(expected, result.stderr)

    def test_missing_runner_for_valid_case_fails(self):
        result = self.invoke({"case": {"cargo_args": ["test"]}})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing runner", result.stderr)
        self.assertFalse(self.log.exists())

    def test_optional_skip_needs_no_cargo(self):
        result = self.invoke({"case": {"required": False, "cargo_args": ["__skip__"]}})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(self.summary.read_text())["skipped"], ["case"])

    def test_explicit_runner_preserves_arguments_and_repo_cwd(self):
        args = ["test", "-p", "apollo-engine", "--", "name with spaces"]
        result = self.invoke({"case": {"cargo_args": args}}, APOLLO_CHECK_CARGO=str(self.runner))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), [str(ROOT)] + args)
        self.assertEqual(json.loads(self.summary.read_text())["ran"], ["case"])

    def test_path_runner_is_discovered_without_explicit_override(self):
        path_runner = self.tmp / "cargo"
        path_runner.symlink_to(self.runner)
        result = self.invoke(
            {"case": {"cargo_args": ["test"]}},
            APOLLO_CHECK_CARGO="", PATH=f"{self.tmp}:/usr/bin:/bin",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), [str(ROOT), "test"])

    def test_all_collects_failures_and_optional_skips(self):
        result = self.invoke({
            "omitted": {"required": True, "cargo_args": ["__skip__"]},
            "optional": {"required": False, "cargo_args": ["__skip__"]},
            "runnable": {"cargo_args": ["test"]},
        }, selector="all", APOLLO_CHECK_CARGO=str(self.runner))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(json.loads(self.summary.read_text()), {
            "selector": "all", "ran": ["runnable"],
            "failed": ["omitted:skipped-required"], "skipped": ["optional"],
        })

    def test_runner_failure_is_not_reported_as_success(self):
        result = self.invoke({"case": {"cargo_args": ["test"]}}, APOLLO_CHECK_CARGO=str(self.runner), APOLLO_WRAPPER_EXIT="42")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(json.loads(self.summary.read_text())["failed"], ["case:exit-42"])

    def test_malformed_args_rejected_before_execution(self):
        for args in ["test", ["test", 4], ["test", "bad\nargument"], []]:
            with self.subTest(args=args):
                result = self.invoke({"case": {"cargo_args": args}}, APOLLO_CHECK_CARGO=str(self.runner))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("cargo_args", result.stderr)
                self.assertFalse(self.log.exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)

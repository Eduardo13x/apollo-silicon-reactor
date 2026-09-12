"""The seven ways a read fails, and the one thing they must all do.

Every case here used to return `[]` or `{}` from a bare `except`, which is
indistinguishable from a real empty answer. Each one must now produce a `Read`
that is false in a boolean test and carries a reason.

    python3 -m unittest discover -s scripts/apollo_audit/tests -v

`unittest` rather than pytest on purpose: this lane has no dependencies, so
its tests must not need one either.
"""

from __future__ import annotations

import os
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from apollo_audit import read as R  # noqa: E402
from apollo_audit.read import Read, Source  # noqa: E402


def _fake_sudo(directory: Path, body: str) -> None:
    """A `sudo` on PATH that behaves like one without a valid ticket."""
    tool = directory / "sudo"
    tool.write_text("#!/bin/sh\n{}\n".format(body))
    tool.chmod(0o755)


class AbsenceIsNotAValue(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def assert_unreadable(self, result: Read, because: str) -> None:
        self.assertFalse(result, "a failed read must be falsy")
        self.assertIsNone(result.value, "a failed read must not carry a value")
        self.assertIsNotNone(result.error, "a failed read must say why")
        self.assertIn("unreadable", result.describe())
        self.assertIn(because, result.error.lower())

    # 1
    def test_a_missing_file_is_not_an_empty_one(self) -> None:
        self.assert_unreadable(R.read_json(self.dir / "nope.json"), "does not exist")

    # 2 and 7 together: the file is unreadable and sudo will not help
    @unittest.skipIf(os.geteuid() == 0, "root can read anything; nothing to refuse")
    def test_permission_denied_with_no_sudo_ticket_is_unreadable(self) -> None:
        secret = self.dir / "secret.json"
        secret.write_text('{"a": 1}')
        secret.chmod(0o000)
        bin_dir = self.dir / "bin"
        bin_dir.mkdir()
        _fake_sudo(bin_dir, 'echo "sudo: a password is required" >&2; exit 1')
        original = os.environ["PATH"]
        os.environ["PATH"] = "{}:{}".format(bin_dir, original)
        try:
            self.assert_unreadable(R.read_json(secret), "needs root")
        finally:
            os.environ["PATH"] = original
            secret.chmod(0o600)

    # 3
    def test_corrupt_json_is_reported_not_swallowed(self) -> None:
        broken = self.dir / "broken.json"
        broken.write_text("{not json at all")
        self.assert_unreadable(R.read_json(broken), "not valid json")

    # 4
    def test_a_truncated_jsonl_keeps_what_parsed_and_counts_what_did_not(self) -> None:
        partial = self.dir / "journal.jsonl"
        partial.write_text('{"a": 1}\n{"a": 2}\n{"a": 3', encoding="utf-8")
        result = R.read_jsonl(partial)
        self.assertTrue(result, "one bad line must not discard the file")
        self.assertEqual(len(result.value["records"]), 2)
        self.assertEqual(
            result.value["malformed"],
            1,
            "the caller has to know a record was lost, not just get fewer of them",
        )

    # 5
    def test_age_travels_with_the_value(self) -> None:
        aged = self.dir / "old.json"
        aged.write_text('{"a": 1}')
        old = time.time() - 1800
        os.utime(aged, (old, old))
        result = R.read_json(aged)
        self.assertTrue(result)
        self.assertIsNotNone(result.age_secs)
        self.assertGreater(
            result.age_secs,
            1000,
            "stale and missing are different problems and must look different",
        )
        self.assertIn("s old", result.describe())

    # 6
    def test_a_daemon_that_does_not_answer_is_not_an_empty_status(self) -> None:
        original = R.CTL
        R.CTL = str(self.dir / "not-a-real-binary")
        try:
            self.assert_unreadable(R.ctl_status(), "daemon did not answer")
        finally:
            R.CTL = original

    def test_a_failing_command_is_not_empty_output(self) -> None:
        failing = self.dir / "boom"
        failing.write_text('#!/bin/sh\necho "went wrong" >&2\nexit 2\n')
        failing.chmod(0o755)
        result = R.run_command([str(failing)])
        self.assertFalse(result, "check=True is what makes this falsy")
        self.assertIn("went wrong", result.error)

    def test_a_successful_read_carries_its_provenance(self) -> None:
        good = self.dir / "good.json"
        good.write_text('{"cycles": 42}')
        result = R.read_json(good)
        self.assertTrue(result)
        self.assertEqual(result.value["cycles"], 42)
        self.assertEqual(result.source, Source.DIRECT)
        self.assertIn("ok via direct", result.describe())

    def test_unwrap_or_is_the_only_way_to_get_a_default(self) -> None:
        missing = R.read_json(self.dir / "absent.json")
        self.assertEqual(missing.unwrap_or({}), {})
        self.assertIsNone(missing.value, "the default must not become the value")


if __name__ == "__main__":
    unittest.main()

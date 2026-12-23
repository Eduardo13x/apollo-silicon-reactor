import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from understanding_baseline import build_baseline


class UnderstandingBaselineTests(unittest.TestCase):
    def test_missing_source_is_unknown_not_zero(self):
        result = build_baseline({}, {"sources": []})
        self.assertIsNone(result["self_cost"]["daemon_cycle_p95_ms"])
        self.assertEqual(result["domains"]["process"]["declared"], 0)
        self.assertEqual(result["domains"]["process"]["verified"], 0)

    def test_compiled_sensor_without_heartbeat_is_not_verified(self):
        inventory = {"sources": [{
            "name": "process-table", "domain": "process", "compiled": True,
            "producer_connected": True, "consumer_connected": True,
            "quality": "direct", "fresh_heartbeat": False,
            "unit_verified": True, "identity_verified": True
        }]}
        result = build_baseline({}, inventory)
        self.assertEqual(result["domains"]["process"]["unknown"], 1)
        self.assertEqual(result["domains"]["process"]["direct"], 0)

    def test_baseline_rejects_mixed_epochs(self):
        with self.assertRaisesRegex(ValueError, "mixed daemon epochs"):
            build_baseline({"daemon_epoch": 9}, {"daemon_epoch": 7, "sources": []})

    def test_permission_does_not_become_unknown_health(self):
        result = build_baseline({}, {"sources": [
            {"domain": "device", "name": "usb", "permission": "denied"}
        ]})
        self.assertEqual(result["domains"]["device"]["permission_denied"], 1)
        self.assertEqual(result["domains"]["device"]["verified"], 0)


if __name__ == "__main__":
    unittest.main()

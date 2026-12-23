import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from native_load_matrix import guard, timer_result


class LoadMatrixTests(unittest.TestCase):
    def test_guard_rejects_pressure_swap_and_epoch_regressions(self):
        baseline = dict(daemon_epoch=1, memory_pressure=0.3, swap_used_bytes=200,
                        thermal_state="nominal", failures=0)
        guard(baseline, baseline)
        for override, reason in [({"memory_pressure": None}, "memory-pressure"),
                                 ({"memory_pressure": 0.53}, "memory-pressure"),
                                 ({"swap_used_bytes": 200 + 65 * 1024**2}, "swap-growth"),
                                 ({"thermal_state": "serious"}, "daemon-health"),
                                 ({"daemon_epoch": 2}, "daemon-health"),
                                 ({"failures": 1}, "daemon-health")]:
            with self.subTest(override=override), self.assertRaisesRegex(RuntimeError, reason):
                guard(baseline, dict(baseline, **override))

    def test_zero_and_small_effects_are_inconclusive(self):
        for effect in (0.0, 0.1, -0.1):
            result = timer_result([{"control": [2.0] * 10,
                                    "treatment": [2.0 - effect] * 10}] * 12)
            self.assertEqual(result["status"], "inconclusive")
            self.assertEqual(result["verified_native_arm_closures"], 24)
            self.assertFalse(result["production_credit"])

    def test_large_consistent_effects_are_only_candidates(self):
        for effect, status in ((1.0, "benefit-candidate"), (-1.0, "harm-candidate")):
            result = timer_result([{"control": [2.0] * 10,
                                    "treatment": [2.0 - effect] * 10}] * 12)
            self.assertEqual(result["status"], status)
            self.assertLessEqual(result["randomization_p"], 0.0125)
            self.assertFalse(result["production_credit"])

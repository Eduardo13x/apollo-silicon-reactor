import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location(
    "presentation_trial", Path(__file__).resolve().parents[1] / "presentation_trial.py"
)
trial = importlib.util.module_from_spec(spec)
spec.loader.exec_module(trial)


def recording(delta=0.0):
    plan = trial.make_plan(42)
    rows = []
    for pair, order in enumerate(plan):
        for arm in order:
            for frame in range(trial.FRAMES):
                latency = 30.0 - (delta if arm == "treatment" else 0)
                requested = float(len(rows) + 1)
                rows.append({
                    "id": len(rows) + 1, "pair": pair, "arm": arm,
                    "frame": frame, "actual_qos": trial.QOS[arm], "checksum": frame + 100,
                    "latency_ms": latency, "requested_at": requested,
                    "presented_at": requested + latency / 1000,
                    "failure": None,
                })
    return {"seed": 42, "plan": plan, "rows": rows, "complete": True}


class TrialTests(unittest.TestCase):
    def test_timer_error_counts_early_and_late_and_refuses_bad_ticks(self):
        rows = recording()["rows"]
        for row in rows:
            armed = int(row["requested_at"] * 1e9)
            deadline = armed + trial.TIMER_DELAY_NS
            error = 900_000 if row["arm"] == "control" else -100_000
            row["native_timing"] = {"timer_wakeup": {
                "armed_ns": armed, "deadline_ns": deadline, "fired_ns": deadline + error,
            }}
        windows, stats = trial.timer_windows(rows)
        self.assertEqual(windows[0], {"control": 0.9, "treatment": 0.1})
        self.assertEqual(stats["treatment"]["early_count"], 72)
        self.assertEqual(stats["control"]["late_count"], 72)
        timer = rows[0]["native_timing"]["timer_wakeup"]
        timer["fired_ns"] = timer["armed_ns"] - 1
        self.assertIsNone(trial.timer_windows(rows))
        timer["fired_ns"] = timer["deadline_ns"]
        timer["deadline_ns"] += 1
        self.assertIsNone(trial.timer_windows(rows))
        rows[0]["native_timing"] = {}
        self.assertIsNone(trial.timer_windows(rows))

    def test_native_timing_reconciles_clock_order_and_optional_gpu(self):
        rows = recording()["rows"]
        for row in rows:
            start = row["requested_at"]
            row["native_timing"] = {
                "worker_started_at": start + 0.001,
                "work_started_at": start + 0.002,
                "work_finished_at": start + 0.006,
                "encode_started_at": start + 0.007,
                "submit_started_at": start + 0.009,
                "thread_cpu_ms": 3.0, "thread_priority": 31, "gpu_ms": 0.3,
            }
        result = trial.trace_summary(rows)
        self.assertEqual(result["gpu_frames"], 144)
        self.assertAlmostEqual(result["stages"]["enqueue_to_worker_ms"]["control_median"], 1.0)
        self.assertAlmostEqual(result["stages"]["submit_to_present_ms"]["control_median"], 21.0)
        rows[0]["native_timing"].pop("gpu_ms")
        result = trial.trace_summary(rows)
        self.assertEqual(result["gpu_frames"], 143)
        self.assertNotIn("metal_gpu_ms", result["stages"])
        rows[0]["native_timing"]["submit_started_at"] = 0
        self.assertIsNone(trial.trace_summary(rows))

    def test_native_producer_exports_intervals_without_inventing_kernel_or_gpu_timelines(self):
        rows = recording()["rows"]
        for row in rows:
            start = row["requested_at"]
            row["native_timing"] = {
                "worker_started_at": start + 0.001,
                "work_started_at": start + 0.002,
                "work_finished_at": start + 0.006,
                "encode_started_at": start + 0.007,
                "submit_started_at": start + 0.009,
                "thread_cpu_ms": 3.0, "thread_priority": 31, "gpu_ms": 0.3,
            }
        self.assertIsNotNone(trial.trace_summary(rows))
        chains = trial.measured_experience_chains(rows)
        self.assertEqual(len(chains), 144)
        self.assertFalse(chains[0]["aligned_to_daemon"])
        self.assertFalse(chains[0]["production_credit"])
        self.assertEqual(
            [stage["kind"] for stage in chains[0]["stages"]],
            ["dispatch-queue", "worker-elapsed", "worker-elapsed",
             "dispatch-queue", "main-thread", "presentation"],
        )
        self.assertEqual(chains[0]["stages"][1]["parent"], 1)
        self.assertEqual(chains[0]["gpu_duration_ms_unplaced"], 0.3)
        self.assertNotIn("gpu", [stage["kind"] for stage in chains[0]["stages"]])

    def test_requires_native_apply_restore_and_frame_lineage(self):
        data = recording()
        data["actuator"] = "apollo-mach-task-qos"
        receipts = []
        for pair, order in enumerate(data["plan"]):
            for arm in order:
                decision = len(receipts) + 1
                receipts.append({"decision_id": decision, "pair": pair, "arm": arm,
                                 "before": 0, "enter": 0, "restore": 0})
                for row in data["rows"][(decision - 1) * trial.FRAMES:decision * trial.FRAMES]:
                    row["actual_qos"] = "default"
                    row["decision_id"] = decision
        self.assertEqual(trial.analyze(data)["reason"], "missing-native-arm-closures")
        data["arm_receipts"] = receipts
        result = trial.analyze(data)
        self.assertEqual(result["verified_native_arm_closures"], 24)
        self.assertEqual(result["evidence_scope"], "isolated-local-presentation")
        self.assertFalse(result["production_credit"])
        receipts[0]["restore"] = 7
        self.assertEqual(trial.analyze(data)["reason"], "native-arm-unverified:1")
        receipts[0]["restore"] = 0
        data["rows"][0]["decision_id"] = 2
        self.assertEqual(trial.analyze(data)["reason"], "decision-link-mismatch:1")

    def test_null_is_measured_but_inconclusive(self):
        result = trial.analyze(recording())
        self.assertEqual(result["status"], "inconclusive")
        self.assertEqual(result["randomization_p"], 1.0)
        self.assertEqual(result["complete_pairs"], trial.PAIRS)

    def test_per_arm_p95_does_not_replace_the_paired_effect(self):
        result = trial.analyze(recording(10.0))
        self.assertEqual(result["presentation_p95_ms"], {"control": 30.0, "treatment": 20.0})
        self.assertEqual(result["control_minus_treatment_ms"], 10.0)
        self.assertFalse(result["production_credit"])

    def test_detects_both_directions_without_production_credit(self):
        for delta, verdict in [(10.0, "benefit-candidate"), (-10.0, "harm-candidate")]:
            result = trial.analyze(recording(delta))
            self.assertEqual(result["status"], verdict)
            self.assertEqual(result["control_minus_treatment_ms"], delta)
            self.assertFalse(result["production_credit"])

    def test_does_not_silently_drop_failed_or_mismatched_frames(self):
        for field, value in [
            ("latency_ms", float("nan")), ("failure", "not-presented"),
            ("actual_qos", "wrong"), ("checksum", 0), ("id", 0),
            ("pair", 8), ("arm", "unknown"),
            ("presented_at", 4.0), ("requested_at", 2.0),
        ]:
            with self.subTest(field=field):
                data = recording(12)
                data["rows"][0][field] = value
                self.assertEqual(trial.analyze(data)["status"], "unmeasurable")

    def test_rejects_incomplete_or_reassigned_run(self):
        data = recording(12)
        data["rows"].pop()
        self.assertEqual(trial.analyze(data)["status"], "unmeasurable")
        data = recording(12)
        data["plan"][0].reverse()
        self.assertEqual(trial.analyze(data)["status"], "unmeasurable")
        self.assertEqual(trial.analyze([])["status"], "unmeasurable")


if __name__ == "__main__":
    unittest.main()

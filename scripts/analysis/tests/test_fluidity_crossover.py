import json
import sys
import time
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import fluidity_crossover as experiment


class CrossoverTests(unittest.TestCase):
    def test_separates_control_and_wake_evidence_in_all_trials(self):
        self.assertTrue({"wake", "idle", "web", "call", "memory-pressure", "build-browser"}
                        .issubset(experiment.SCENARIOS))
        before = {"fluidity_wakes_total": 2}
        after = dict(fluidity_wakes_total=3, wake_callback_to_tick_ms=4,
                     wake_callback_to_completed_tick_ms=53)
        self.assertEqual(experiment.wake_receipt(before, after, "wake"), {
            "daemon_wake_callback_to_tick_ms": 4,
            "daemon_wake_callback_to_completed_tick_ms": 53,
        })
        after["wake_callback_to_completed_tick_ms"] = 2
        self.assertIsNone(experiment.wake_receipt(before, after, "wake")[
            "daemon_wake_callback_to_completed_tick_ms"])
        for invalid in (None, True, -1, "3"):
            with self.assertRaises(ValueError):
                experiment.wake_receipt(before, dict(after, fluidity_wakes_total=invalid), "wake")
        self.assertIsNone(experiment.wake_receipt(before, before, "call")[
            "daemon_wake_callback_to_completed_tick_ms"])

    def test_arm_requires_fresh_daemon_not_operator_label(self):
        m = dict(fluidity_trial_arm="normal", fluidity_trial_observed_ms=100,
                 daemon_epoch=9, fluidity_trial_arm_since_cycle=7)
        self.assertEqual(experiment.ack(m, "normal", 120), (9, 7))
        for arm, now in [("normal", 99), ("normal", 12101), ("sentinel-only", 110)]:
            with self.assertRaises(ValueError):
                experiment.ack(m, arm, now)

    def test_missing_or_crossed_trials_cannot_be_credited(self):
        t = int(time.time() * 1000)
        a = dict(fluidity_trial_arm="normal", fluidity_trial_observed_ms=t-200,
                 daemon_epoch=4, fluidity_trial_arm_since_cycle=8, fluidity_wakes_total=1)
        b = dict(a, fluidity_trial_observed_ms=t-1, fluidity_wakes_total=2)
        probe = dict(draws=101, p99_draw_gap_ms=20, max_draw_gap_ms=30, wake_notice_to_draw_ms=32)
        for override, sample, valid in [({}, probe, True), ({"daemon_epoch": 5}, probe, False),
                    ({"fluidity_trial_arm_since_cycle": 10}, probe, False),
                    ({"fluidity_wakes_total": 1}, probe, False), ({}, dict(probe,wake_notice_to_draw_ms=None), False),
                    ({}, dict(probe, draws=100), False), ({}, dict(probe, max_draw_gap_ms=19), False)]:
            with patch.object(experiment,"snapshot",return_value=dict(b,**override)), patch.object(
                    experiment.subprocess,"check_output",return_value=json.dumps(sample)):
                if valid:
                    self.assertIsNone(experiment.measure(Path("."),10,"wake","normal",a)["daemon_wake_callback_to_tick_ms"])
                else:
                    with self.assertRaises(ValueError):
                        experiment.measure(Path("."),10,"wake","normal",a)

    def test_allocation_is_preissued_replayable_and_counterbalanced(self):
        for n in range(2, 11):
            starts = set()
            for seed in range(12):
                order = experiment.allocate(n, seed)
                self.assertEqual(order, experiment.allocate(n, seed))
                self.assertEqual(len(order), n)
                self.assertTrue(all(sorted(pair) == ["normal", "sentinel-only"] for pair in order))
                normal_first = sum(pair[0] == "normal" for pair in order)
                self.assertLessEqual(abs(2 * normal_first - n), 1)
                starts.add(order[0][0])
            self.assertEqual(len(starts), 2)

    def test_reactor_window_differentiates_unknown_from_zero(self):
        a = {"cycles": 20, "reactor_events_spawn": 10}
        b = {"cycles": 28, "reactor_events_spawn": 201, "reactor_spawn_wake_requests": 2}
        result = experiment.reactor_window(a, b, (1, 5.0), (1, 5.5))
        self.assertEqual(result["cycles"], 8)
        self.assertEqual(result["spawn_notifications"], 191)
        self.assertIsNone(result["spawn_wake_requests"])
        self.assertEqual(result["daemon_cpu_seconds"], 0.5)
        a["reactor_spawn_wake_requests"] = 2
        result = experiment.reactor_window(a, b, (1, 5.0), (2, 7.0))
        self.assertIsNone(result["daemon_cpu_seconds"])
        self.assertEqual(result["spawn_wake_requests"], 0)
        self.assertIsNone(experiment.reactor_window(b, a, None, None)["cycles"])

    def test_counterbalance_and_abstention(self):
        self.assertEqual(experiment.arms(0), tuple(reversed(experiment.arms(1))))
        a = dict(p99_draw_gap_ms=10, max_draw_gap_ms=20, wake_notice_to_draw_ms=3)
        b = dict(p99_draw_gap_ms=14, max_draw_gap_ms=20, wake_notice_to_draw_ms=4)
        row = {"normal": b, "sentinel-only": a}
        self.assertEqual(experiment.verdict([row]*2,"wake"),"insufficient-pairs")
        self.assertEqual(experiment.verdict([row]*4,"wake"),"repeat-to-confirm:sentinel-only")
        a["wake_notice_to_draw_ms"] = 5
        self.assertEqual(experiment.verdict([row]*4,"wake"),"inconclusive")

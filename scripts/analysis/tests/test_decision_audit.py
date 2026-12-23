import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from decision_audit import audit, ledger_report, runtime_report
from apollo_audit import Read, failed


def episode(id, lifecycle="applied", utility=0.2, target="WindowServer"):
    return {
        "id": id, "settled_cycle": 12, "authority_eligible": True,
        "envelope": {
            "id": id, "lifecycle": lifecycle, "target": target,
            "action_key": "boost:" + target, "proposed_cycle": 10,
            "predictions": [
                {"source": "world-model", "horizon_cycles": 2, "expected_utility": 0.1},
                {"source": "world-model", "horizon_cycles": 3, "expected_utility": 0.3},
            ],
            "empirical_closure": "measured" if utility is not None else "censored",
            "observed_outcome": None if utility is None else {
                "decision-id": id, "action-id": id + 100, "timestamp-unix": 104,
                "pre-state": {"cycle": 10, "timestamp_unix": 100, "foreground_app": "secret"},
                "post-state": {"cycle": 12, "timestamp_unix": 104},
                "measurement-window": {"opened_cycle": 10, "closed_cycle": 12, "horizon_cycles": 2},
                "observed-metrics": {"utility_delta": utility, "quality": 0.7},
                "tier": "silver", "provenance": "observed-local",
            },
        },
    }


def training_episode(id, *, family="boost", workload="build", utility=0.2, cycle=None,
                     pressure=0.2, media=False):
    cycle = id * 10 if cycle is None else cycle
    row = episode(id, utility=utility, target="/private/secret")
    row.update(lifecycle="settled", settled_cycle=cycle)
    envelope = row["envelope"]
    envelope.update(action_key=family + ":/private/secret", proposed_cycle=cycle,
                    receipt=dict(receipt_id=id + 500, disposition="applied", observed_cycle=cycle,
                                 attribution={"local": {"source": "actuation-broker"}}))
    window = envelope["observed_outcome"]
    window["provenance"] = "observed_local"
    context = dict(workload=workload, source_daemon_epoch=3, p_core_count=4, e_core_count=6,
                   total_ram_bytes=16 * 2**30, memory_pressure=pressure, user_audio_active=media,
                   user_call_in_progress=False, collector_pressure_alive=True)
    window["pre-state"] = dict(context, cycle=cycle, timestamp_unix=1000 + cycle)
    window["post-state"] = dict(context, cycle=cycle + 2, timestamp_unix=1002 + cycle)
    window["timestamp-unix"] = 1002 + cycle
    window["measurement-window"].update(opened_cycle=cycle, closed_cycle=cycle+2)
    return row


class DecisionAuditTests(unittest.TestCase):
    def test_training_calibrates_on_past_only_across_workloads_and_families(self):
        rows = [training_episode(i, utility=0.4 if i <= 16 else -0.2) for i in range(1, 25)]
        rows += [training_episode(i, family="io_shaping", workload="browsing", media=True,
                                  pressure=0.4, utility=0.0) for i in range(25, 49)]
        result = ledger_report({"recent": rows}, 30)["policy_training"]
        self.assertFalse(result["promotion_authority"])
        boost, io = result["groups"]
        self.assertEqual((boost["training_rows"], boost["holdout_rows"]), (16, 8))
        self.assertAlmostEqual(boost["comparison"]["correction"], 0.20)
        self.assertAlmostEqual(boost["comparison"]["recorded_mae"], 0.30)
        self.assertAlmostEqual(boost["comparison"]["challenger_mae"], 0.50)
        self.assertAlmostEqual(boost["comparison"]["zero_change_mae"], 0.20)
        self.assertEqual((io["family"], io["workload"], io["media"], io["pressure_band"]),
                         ("io_shaping", "browsing", "active", "elevated"))
        self.assertNotIn("secret", str(result))

    def test_training_rejects_ambiguous_or_unverifiable_observations(self):
        good = training_episode(1)
        overlap = training_episode(2, cycle=11)
        epoch = training_episode(3)
        epoch["envelope"]["observed_outcome"]["post-state"]["source_daemon_epoch"] = 4
        synthetic = training_episode(4)
        synthetic["envelope"]["observed_outcome"]["provenance"] = "gpu_imagined"
        censored = training_episode(5)
        censored["envelope"]["empirical_closure"] = "censored"
        mixed = training_episode(6)
        mixed["envelope"]["observed_outcome"]["post-state"]["workload"] = "idle"
        duplicate = training_episode(7)
        duplicate["envelope"]["predictions"].append(
            dict(duplicate["envelope"]["predictions"][0], expected_utility=0.8))
        blocked = training_episode(8)
        blocked["envelope"]["receipt"]["disposition"] = "blocked"
        data = {"recent": [good, overlap, epoch, synthetic, censored, mixed, duplicate, blocked],
                "episodic": [good]}
        report = ledger_report(data, 30)["policy_training"]
        self.assertEqual(report["coverage"]["excluded"], {
            "censored": 1, "inconsistent-receipt": 1, "nonlocal-measurement": 1,
            "unstable-context": 2, "ambiguous-forecast": 1, "overlap": 1,
        })
        group, = report["groups"]
        self.assertIsNone(group["comparison"])
        self.assertEqual(group["status"], "insufficient-historical-coverage")

    def test_training_budget_and_shared_window_endpoints(self):
        rows = [training_episode(1), training_episode(2, cycle=12)]
        data = ledger_report({"recent": rows}, 30)["policy_training"]
        self.assertEqual(data["coverage"]["excluded"], {"overlap": 1})
        rows = [training_episode(i) for i in range(1, 1026)]
        data = ledger_report({"recent": rows}, 30)["policy_training"]
        self.assertEqual(data["coverage"]["status"], "input-over-limit")
        self.assertEqual(data["groups"], [])

    def test_training_bias_correction_can_win_without_claiming_benefit(self):
        rows = [training_episode(i, utility=0.3) for i in range(1, 25)]
        data = ledger_report({"recent": rows}, 30)["policy_training"]
        result, = data["groups"]
        self.assertAlmostEqual(result["comparison"]["challenger_mae"], 0.0)
        self.assertFalse(data["causal_effect_verified"])

    def test_duplicate_and_strata_are_not_counts_of_just_the_displayed_rows(self):
        positive = episode(1)
        rows = [positive, episode(2, utility=-0.5), episode(3, "rejected", None)]
        result = ledger_report({"recent": rows, "episodic": [positive]}, 30)
        self.assertEqual(result["coverage"]["unique_decisions"], 3)
        self.assertEqual(result["coverage"]["duplicate_copies"], 1)
        self.assertEqual(set(row["sample_stratum"] for row in result["sample"]),
                         {"positive", "negative", "rejected-or-blocked"})
        boost = result["outcomes_by_family"]["boost"]
        self.assertEqual((boost["positive"], boost["negative"], boost["not_measured"]), (1, 1, 1))

    def test_forecast_matches_only_the_declared_horizon_and_does_not_invent_checkpoints(self):
        good = episode(1)
        stale = episode(2)
        stale["envelope"]["observed_outcome"]["decision-id"] = 99
        good["envelope"]["attributed_outcome"] = {
            "action-id": 101, "attribution-confidence": {"known": 0.7},
            "confounders": [], "competing-actions": [],
        }
        result = ledger_report({"recent": [good, stale]}, 30)
        self.assertEqual(result["windowserver"]["same_horizon_forecast_pairs"], 1)
        trace = result["sample"][0]
        if trace["decision_id"] != 1:
            trace = result["sample"][1]
        self.assertEqual(trace["measurement"]["elapsed_seconds"], 4)
        self.assertEqual(trace["stored_attribution"]["confidence"], 0.7)
        self.assertEqual(result["coverage"]["measured_closure_unreadable"], 1)
        self.assertEqual(trace["checkpoints_seconds"], {"5": None, "30": None, "60": None})
        self.assertNotIn("secret", str(result))

    def test_learning_ack_is_terminal_not_proof_of_a_policy_update(self):
        row = episode(1)
        outcome = row["envelope"]["observed_outcome"]
        ledger = {"recent": [row], "learning_acks": [
            {"decision_id": 1, "observed_outcome": outcome, "empirical_closure": "measured"},
        ]}
        trace = ledger_report(ledger, 30)["sample"][0]
        self.assertEqual(trace["learning"], {"handoff_terminal_ack": True, "policy_update": None})
        ledger["learning_acks"][0]["empirical_closure"] = "censored"
        self.assertIsNone(ledger_report(ledger, 30)["sample"][0]["learning"]["handoff_terminal_ack"])

    def test_late_endpoint_is_observed_but_not_an_exact_forecast_pair(self):
        row = episode(1)
        outcome = row["envelope"]["observed_outcome"]
        outcome["measurement-window"]["closed_cycle"] = 13
        outcome["post-state"]["cycle"] = 13
        result = ledger_report({"recent": [row]}, 40)
        self.assertEqual(result["outcomes_by_family"]["boost"]["positive"], 1)
        self.assertEqual(result["windowserver"]["same_horizon_forecast_pairs"], 0)
        self.assertEqual(result["windowserver"]["off_schedule_observations"], 1)

    def test_sample_limit_keeps_unfavorable_strata_and_counts_every_retained_decision(self):
        rows = [episode(id, target="/private/example") for id in range(1, 61)]
        rows += [episode(61, utility=-0.1), episode(62, "blocked", None)]
        result = ledger_report({"recent": rows}, 40)
        self.assertEqual(len(result["sample"]), 40)
        self.assertEqual(result["coverage"]["unique_decisions"], 62)
        self.assertEqual(result["outcomes_by_family"]["boost"]["positive"], 60)
        self.assertTrue({61, 62}.issubset({row["decision_id"] for row in result["sample"]}))
        self.assertNotIn("/private/example", str(result))

    def test_counter_windows_require_same_epoch_and_no_reset(self):
        start = {"daemon_epoch": 7, "cycles": 10, "actuation": {
            "schema_version": 5, "applied": 10, "failed_retryability": {"non_retryable": 4},
            "reverted_by_reason": {"ttl_expired": 8},
        }}
        end = {"daemon_epoch": 7, "cycles": 20, "actuation": {
            "schema_version": 5, "applied": 12, "failed_retryability": {"non_retryable": 5},
            "reverted_by_reason": {"ttl_expired": 9},
        }}
        delta = runtime_report(end, start)["window"]["counters"]["actuation"]
        self.assertEqual(delta["applied"], 2)
        self.assertEqual(delta["reverted_by_reason"]["ttl_expired"], 1)
        end["daemon_epoch"] = 8
        self.assertEqual(runtime_report(end, start)["window"]["status"], "incompatible")
        end["daemon_epoch"] = 7
        end["actuation"]["applied"] = 0
        self.assertEqual(runtime_report(end, start)["window"]["status"], "incompatible")

    def test_old_schema_does_not_claim_ttl_breakdown(self):
        result = runtime_report({"actuation": {"schema_version": 4, "reverted": 2,
                                               "reverted_by_reason": {"ttl_expired": 2}}})
        self.assertEqual(result["counter_snapshot"]["actuation"]["reverted"], 2)
        self.assertIsNone(result["counter_snapshot"]["actuation"]["reverted_by_reason"])

    def test_unreadable_is_not_zero_and_live_snapshot_is_not_an_ab(self):
        result = audit(Read(value={"cycles": 20}), failed("permission denied"), 40)
        self.assertIsNone(result["ledger"])
        self.assertEqual(result["sources"]["learned_state"]["error"], "permission denied")
        self.assertEqual(result["studies"]["apollo_on_off"], "not-evaluated")
        self.assertIsNone(result["runtime"]["observability"]["user_interaction_p95_ms"])


if __name__ == "__main__":
    unittest.main()

"""Old vs C8 ranking, and the ways absence must not become zero.

    .venv/bin/python -m unittest scripts/analysis/tests/test_decision_ledger_replay.py -v

These tests never read production. A fixture that looks like a successful empty
read is a different case from a failed one, and both are covered.
"""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from apollo_audit.read import Read, Source, failed  # noqa: E402
import decision_ledger_replay as replay  # noqa: E402


def ok(value, source=Source.DIRECT, age_secs=0.0) -> Read:
    return Read(value=value, source=source, age_secs=age_secs)


def metrics(**fields) -> Read:
    body = {"cycles": 100, "p95_cycle_ms": 40.0, "canary_intent": "unset"}
    body.update(fields)
    return ok(body, source=Source.CTL, age_secs=0.0)


def journal(records, malformed=0) -> Read:
    return ok({"records": records, "malformed": malformed}, age_secs=12.0)


def envelope(
    action_key,
    alternatives,
    lifecycle="applied",
    influence=None,
    realized=None,
    chosen_utility=None,
):
    predictions = []
    if chosen_utility is not None:
        predictions = [{"source": "test", "expected_utility": chosen_utility}]
    observed = None
    if realized is not None:
        observed = {"observed_metrics": {"utility_delta": realized}}
    return {
        "action_key": action_key,
        "lifecycle": lifecycle,
        "alternatives": [
            {"action_key": key, "expected_utility": utility}
            for key, utility in alternatives
        ],
        "predictions": predictions,
        "causal_influence": influence,
        "observed_outcome": observed,
    }


class AbsenceIsNotAValue(unittest.TestCase):
    def test_failed_read_is_not_an_empty_success(self):
        report = replay.replay(
            failed("runtime_metrics.json does not exist"),
            failed("journal.jsonl needs root"),
            failed("learned_state.json needs root"),
        )
        self.assertEqual(report["eligibility"]["status"], "unreadable")
        self.assertIsNone(report["eligibility"]["n_envelopes"])
        self.assertIsNone(report["comparison"]["additional_actions"]["value"])
        self.assertIn("unreadable", report["comparison"]["additional_actions"]["reason"])
        self.assertFalse(report["sources"]["journal"]["ok"])
        self.assertIsNone(report["sources"]["journal"]["source"])
        self.assertIn("needs root", report["sources"]["journal"]["error"])

    def test_unreadable_learned_state_is_not_zero_episodes(self):
        report = replay.replay(
            metrics(),
            journal([{"timestamp": "t", "action": {"BoostProcess": {}}, "success": True}]),
            failed("learned_state.json needs root and sudo did not grant it"),
        )
        self.assertEqual(report["eligibility"]["status"], "unreadable")
        self.assertIsNone(report["eligibility"]["n_envelopes"])
        self.assertIsNone(report["denominators"]["n_envelopes"])
        self.assertIsNone(report["comparison"]["vetoes"]["value"])
        self.assertEqual(report["denominators"]["journal_records"], 1)

    def test_readable_empty_ledger_is_undefined_comparison_with_n_zero(self):
        report = replay.replay(
            metrics(),
            journal([]),
            ok({"version": 2}),
        )
        self.assertEqual(report["eligibility"]["status"], "none")
        self.assertEqual(report["eligibility"]["n_envelopes"], 0)
        self.assertEqual(report["eligibility"]["n_ranking_eligible"], 0)
        self.assertIsNotNone(report["eligibility"]["n_envelopes"])
        self.assertIn("absent", report["eligibility"]["reason"])
        self.assertIn("no DecisionEnvelope", report["eligibility"]["reason"])
        self.assertIsNone(report["comparison"]["additional_actions"]["value"])
        self.assertIn("n_ranking_eligible=0", report["comparison"]["additional_actions"]["reason"])

    def test_readable_learned_state_without_ledger_is_zero_not_unknown(self):
        report = replay.replay(
            metrics(),
            failed("journal.jsonl needs root"),
            ok({"version": 2, "causal_dynamics": {"edges": []}}),
        )
        self.assertEqual(report["eligibility"]["status"], "none")
        self.assertEqual(report["eligibility"]["n_envelopes"], 0)
        self.assertEqual(report["denominators"]["n_envelopes"], 0)
        self.assertFalse(report["denominators"]["learned_state_has_decision_ledger"])
        self.assertIn("decision_ledger absent", report["eligibility"]["reason"])
        self.assertIsNone(report["comparison"]["additional_actions"]["value"])

    def test_journal_root_action_is_not_an_envelope(self):
        records = [
            {
                "timestamp": "2026-09-13T00:00:00Z",
                "action": {"BoostProcess": {"pid": 1, "name": "Editor"}},
                "success": True,
                "reason": "pressure",
            }
        ]
        envelopes = replay.extract_envelopes({"version": 2}, records)
        self.assertEqual(envelopes, [])


class Ranking(unittest.TestCase):
    def test_c8_trusted_throttle_outranks(self):
        env = envelope(
            "throttle:low",
            [("throttle:low", 0.10), ("throttle:high", 0.12)],
            chosen_utility=0.10,
        )
        comparison = replay.compare_envelopes([env], {"throttle:low"})
        self.assertEqual(comparison["n_ranking_eligible"], 1)
        self.assertEqual(comparison["additional_actions"]["value"], 1)
        self.assertEqual(
            comparison["additional_actions"]["denominator"],
            "n_ranking_eligible=1",
        )
        self.assertEqual(comparison["estimated_utility"]["old"], 0.12)
        self.assertAlmostEqual(comparison["estimated_utility"]["new"], 0.25)

    def test_trusted_boost_sorts_first(self):
        env = envelope(
            "boost:quiet",
            [("boost:quiet", 0.40), ("boost:loud", 0.90)],
            chosen_utility=0.40,
        )
        old = replay.rank_old(replay.candidates_of(env))
        new = replay.rank_new(replay.candidates_of(env), {"boost:quiet"})
        self.assertEqual(old[0]["action_key"], "boost:loud")
        self.assertEqual(new[0]["action_key"], "boost:quiet")

    def test_missing_utility_is_not_zero_and_not_eligible(self):
        env = {
            "action_key": "throttle:a",
            "lifecycle": "applied",
            "alternatives": [
                {"action_key": "throttle:a"},
                {"action_key": "throttle:b", "expected_utility": 0.2},
            ],
        }
        comparison = replay.compare_envelopes([env], set())
        self.assertEqual(comparison["n_envelopes"], 1)
        self.assertEqual(comparison["n_ranking_eligible"], 0)
        self.assertIsNone(comparison["additional_actions"]["value"])
        self.assertEqual(comparison["vetoes"]["historical"], 0)
        self.assertEqual(comparison["vetoes"]["denominator"], "n_envelopes=1")

    def test_guardrail_veto_with_influence_is_counted(self):
        env = envelope(
            "freeze:WindowServer",
            [("freeze:WindowServer", 0.5), ("throttle:helper", 0.1)],
            lifecycle="vetoed",
            influence={"evidence_id": 77, "model_revision": 3},
            chosen_utility=0.5,
        )
        comparison = replay.compare_envelopes([env], {"freeze:WindowServer"})
        self.assertEqual(comparison["vetoes"]["historical"], 1)
        self.assertEqual(comparison["vetoes"]["influenced_then_vetoed"], 1)
        self.assertEqual(comparison["vetoes"]["denominator"], "n_envelopes=1")

    def test_false_positive_needs_observed_outcome(self):
        env = envelope(
            "throttle:a",
            [("throttle:a", 0.10), ("throttle:b", 0.12)],
            chosen_utility=0.10,
        )
        comparison = replay.compare_envelopes([env], {"throttle:a"})
        self.assertEqual(comparison["additional_actions"]["value"], 1)
        self.assertIsNone(comparison["false_positives"]["value"])
        self.assertIn("n_realized=0", comparison["false_positives"]["reason"])
        self.assertIsNone(comparison["regressions"]["value"])

    def test_realized_negative_delta_is_a_regression(self):
        env = envelope(
            "throttle:a",
            [("throttle:a", 0.10), ("throttle:b", 0.12)],
            chosen_utility=0.10,
            realized=-0.04,
        )
        comparison = replay.compare_envelopes([env], {"throttle:a"})
        self.assertEqual(comparison["regressions"]["value"], 1)
        self.assertEqual(comparison["false_positives"]["value"], 1)
        self.assertIn("n_realized=1", comparison["regressions"]["denominator"])

    def test_cpu_and_p95_stay_undefined_on_the_comparison(self):
        env = envelope(
            "throttle:a",
            [("throttle:a", 0.2), ("throttle:b", 0.1)],
            chosen_utility=0.2,
        )
        comparison = replay.compare_envelopes([env], set())
        self.assertIsNone(comparison["cpu_cost"]["value"])
        self.assertIsNone(comparison["decision_p95"]["value"])

    def test_extracts_recent_and_pending_from_learned_state(self):
        learned = {
            "decision_ledger": {
                "recent": [
                    {
                        "envelope": envelope(
                            "throttle:a",
                            [("throttle:a", 0.1), ("throttle:b", 0.2)],
                            chosen_utility=0.1,
                        )
                    }
                ],
                "pending": {
                    "9": envelope(
                        "boost:x",
                        [("boost:x", 0.3), ("boost:y", 0.4)],
                        chosen_utility=0.3,
                    )
                },
            }
        }
        found = replay.extract_envelopes(learned, [])
        self.assertEqual(len(found), 2)

    def test_old_causal_graph_edges_are_not_trusted(self):
        keys = replay.trusted_keys_from_learned_state(
            {
                "causal_graph_edges": [
                    [["throttle:a", "pressure"], {"confidence": 0.99}]
                ]
            }
        )
        self.assertIsNone(keys)

    def test_c7_trusted_edge_is_collected(self):
        keys = replay.trusted_keys_from_learned_state(
            {
                "causal_dynamics": {
                    "edges": [
                        {"cause": "throttle:helper", "trusted": True},
                        {"cause": "throttle:noise", "trusted": False},
                    ]
                }
            }
        )
        self.assertEqual(keys, {"throttle:helper"})

    def test_live_closed_loop_absent_is_undefined(self):
        snap = replay.live_snapshot(metrics())
        self.assertIsNone(snap["fields"]["closed_loop"]["value"])
        self.assertIn("absent", snap["fields"]["closed_loop"]["reason"])
        self.assertEqual(snap["fields"]["canary_intent"]["value"], "unset")
        self.assertEqual(snap["fields"]["p95_cycle_ms"]["value"], 40.0)

    def test_invalid_influence_is_not_trusted(self):
        self.assertFalse(replay._influence_valid({"evidence_id": 0, "model_revision": 1}))
        self.assertFalse(replay._influence_valid({"evidence_id": 4, "model_revision": 0}))
        self.assertTrue(replay._influence_valid({"evidence_id": 4, "model_revision": 1}))


class FixtureReplay(unittest.TestCase):
    """The labelled fixture has a stated N. Production stays its own block."""

    def test_fixture_n_is_counted(self):
        report = replay.replay_fixture(replay.DEFAULT_FIXTURE)
        self.assertTrue(report["not_production"])
        self.assertEqual(report["provenance"], "simulation-fixture")
        self.assertEqual(report["n_envelopes"], 6)
        self.assertEqual(report["n_ranking_eligible"], 5)
        self.assertEqual(report["denominators"]["n_envelopes"], 6)
        self.assertEqual(report["denominators"]["n_ranking_eligible"], 5)
        self.assertEqual(report["denominators"]["source"], "simulation-fixture")
        comparison = report["comparison"]
        self.assertEqual(comparison["n_envelopes"], 6)
        self.assertEqual(comparison["n_ranking_eligible"], 5)
        self.assertEqual(comparison["additional_actions"]["value"], 2)
        self.assertEqual(
            comparison["additional_actions"]["denominator"],
            "n_ranking_eligible=5",
        )
        self.assertEqual(comparison["vetoes"]["historical"], 1)
        self.assertEqual(comparison["vetoes"]["influenced_then_vetoed"], 1)
        self.assertEqual(comparison["vetoes"]["denominator"], "n_envelopes=6")
        self.assertEqual(comparison["deferrals"]["historical_expired"], 1)
        self.assertEqual(comparison["regressions"]["value"], 1)
        self.assertIn("n_realized=2", comparison["regressions"]["denominator"])
        self.assertEqual(comparison["false_positives"]["value"], 1)
        self.assertAlmostEqual(comparison["estimated_utility"]["old"], 1.62)
        self.assertAlmostEqual(comparison["estimated_utility"]["new"], 1.40)
        self.assertAlmostEqual(comparison["estimated_utility"]["delta"], -0.22)
        self.assertEqual(
            comparison["estimated_utility"]["denominator"],
            "n_ranking_eligible=5",
        )
        self.assertIn("boost:editor", report["trusted_keys"])
        self.assertIn("throttle:helper", report["trusted_keys"])

    def test_fixture_cpu_and_p95_stay_undefined(self):
        report = replay.replay_fixture(replay.DEFAULT_FIXTURE)
        comparison = report["comparison"]
        self.assertIsNone(comparison["cpu_cost"]["value"])
        self.assertIsNone(comparison["decision_p95"]["value"])
        self.assertIn("not stored", comparison["cpu_cost"]["reason"])
        self.assertIn("not stored", comparison["decision_p95"]["reason"])

    def test_fixture_regression_significance_is_undefined(self):
        report = replay.replay_fixture(replay.DEFAULT_FIXTURE)
        significance = report["regression_significance"]
        self.assertIsNone(significance["significant"])
        self.assertIsNone(significance["value"])
        self.assertEqual(significance["fixture_regression_count"], 1)
        self.assertIn("SIMULATION", significance["note"])
        self.assertIn("undefined", significance["reason"])

    def test_fixture_does_not_fill_in_unreadable_production(self):
        production = replay.replay(
            failed("runtime_metrics.json does not exist"),
            failed("journal.jsonl needs root"),
            failed("learned_state.json needs root"),
        )
        fixture = replay.replay_fixture(replay.DEFAULT_FIXTURE)
        combined = replay.combine_report(production, fixture)
        self.assertIsNone(combined["production"]["eligibility"]["n_envelopes"])
        self.assertIsNone(combined["production"]["denominators"]["n_envelopes"])
        self.assertEqual(combined["fixture"]["n_envelopes"], 6)
        self.assertTrue(combined["fixture"]["not_production"])
        rendered = replay.render(combined)
        self.assertIn("n_envelopes=None", rendered)
        self.assertIn(replay.SIMULATION_TAG, rendered)
        self.assertIn("SIMULATION", rendered)
        self.assertIn("not production", rendered.lower())

    def test_unlabelled_fixture_is_refused(self):
        self.assertFalse(replay.fixture_is_labelled({"envelopes": []}))
        self.assertFalse(replay.fixture_is_labelled({"learned_state": {}}))
        self.assertTrue(
            replay.fixture_is_labelled(
                {"not_production": True, "label": "simulation-fixture"}
            )
        )
        with tempfile.TemporaryDirectory() as tmp:
            unlabelled = Path(tmp) / "unlabelled.json"
            unlabelled.write_text('{"envelopes": []}\n', encoding="utf-8")
            with self.assertRaises(ValueError):
                replay.load_fixture(unlabelled)


if __name__ == "__main__":
    unittest.main()

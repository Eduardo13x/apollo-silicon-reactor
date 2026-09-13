#!/usr/bin/env python3
"""Historical Decision Ledger replay: old ranking vs C8 trusted-edge ranking.

The causal closed loop cannot be shown by waiting on this machine — quiet-window
measured a speculation fraction of 0.0, Continuity stays in media-protected —
so the comparison has to run over history. This reads that history through
`apollo_audit` and nothing else. A failed read stays `value=None` plus why.

WHAT THIS COMPARES
------------------
Old policy: rank candidates by recorded expected_utility / impact, ignoring
trusted C7 edges (pre-C8 `order_actions_by_causal_impact`).
New policy: the C8 rule in `decide_actions.rs` — trusted boosts sort first;
trusted throttles get +0.15 impact.

WHAT THIS IS NOT
----------------
It does not activate anything. It does not change `canary_intent`. It does not
treat a missing ledger, a missing field, or an unreadable file as zero. Live
metrics from the deployed daemon are labelled as a snapshot of that daemon,
not as an old-vs-new delta.

A labelled fixture under `scripts/analysis/fixtures/` supplies ranking-eligible
envelopes so the comparison has a stated N when production is unreadable or
has no ledger. Every fixture line is marked SIMULATION. It is not production.

    .venv/bin/python scripts/analysis/decision_ledger_replay.py
    .venv/bin/python scripts/analysis/decision_ledger_replay.py --json
    .venv/bin/python scripts/analysis/decision_ledger_replay.py --skip-fixture
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any, Optional

import pandas as pd

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import apollo_audit  # noqa: E402
from apollo_audit.read import Read  # noqa: E402

# C8 bump in decide_actions.rs::order_actions_by_causal_impact for a trusted
# throttle. Boosts use a boolean prefer-trusted sort, not this number.
TRUSTED_IMPACT_BUMP = 0.15

VETO_LIFECYCLES = frozenset({"vetoed", "blocked", "rejected"})
APPLIED_LIFECYCLES = frozenset({"applied", "settled", "executing", "no-op", "noop"})
DEFERRED_LIFECYCLES = frozenset({"expired"})

OUT_DIR = Path.home() / ".apollo-audit" / "replays"
DEFAULT_FIXTURE = (
    Path(__file__).resolve().parent
    / "fixtures"
    / "ranking_eligible_decision_envelopes.json"
)
SIMULATION_TAG = "[simulation-fixture]"

LIVE_METRIC_KEYS = (
    "cycles",
    "p95_cycle_ms",
    "daemon_cycle_p95_ms",
    "ais_score",
    "boosts_applied",
    "throttles_applied",
    "freezes_applied",
    "canary_intent",
    "canary_operator_intent",
    "canary_enabled",
    "canary_eligible_seen",
    "canary_sampled",
    "canary_refused_disabled",
    "continuity_speculation_allowed",
    "continuity_state",
    "continuity_reason",
    "user_media_playback_active",
    "microexperiment_opportunities_observed",
    "microexperiment_opportunities_allowed",
    "microexperiment_opportunities_deferred",
    "microexperiment_opportunities_vetoed",
    "journal_rationales_attached_total",
    "decision_ledger_unattributed_applied_total",
    "decision_event_drops_total",
    "observed_outcomes_unmatched_total",
    "observed_outcomes_dropped_total",
    "energy_cpu_watts",
    "fabric_cpu_percent",
    "cpu_mean_busy",
    "closed_loop",
    "learned_edges_used_in_decision",
    "last_cycle_at",
    "parallel_compiled_profile",
    "parallel_expected_profile",
)


def undefined(reason: str) -> dict:
    return {"value": None, "reason": reason}


def describe_source(read: Read) -> dict:
    payload = {
        "ok": bool(read),
        "describe": read.describe(),
        "source": read.source.value if read.source else None,
        "age_secs": read.age_secs,
        "error": read.error,
    }
    return payload


def _finite(value: Any) -> Optional[float]:
    try:
        number = float(value)
    except (TypeError, ValueError):
        return None
    if number != number or number in (float("inf"), float("-inf")):
        return None
    return number


def _influence_valid(influence: Any) -> bool:
    if not isinstance(influence, dict):
        return False
    evidence = influence.get("evidence_id", 0)
    if isinstance(evidence, dict):
        evidence = evidence.get("0", 0)
    try:
        evidence_id = int(evidence)
        revision = int(influence.get("model_revision", 0) or 0)
    except (TypeError, ValueError):
        return False
    return evidence_id != 0 and revision > 0


def _lifecycle_of(record: dict) -> str:
    raw = record.get("lifecycle")
    if raw is None and isinstance(record.get("envelope"), dict):
        raw = record["envelope"].get("lifecycle")
    if raw is None:
        return ""
    return str(raw).strip().lower()


def _unwrap_envelope(record: Any) -> Optional[dict]:
    """A DecisionEnvelope, or a ResolvedDecisionEpisode wrapping one.

    Journal RootAction lines ({timestamp, action, success, reason}) are not
    envelopes. Coercing them would invent a candidate set the ledger never
    wrote.
    """
    if not isinstance(record, dict):
        return None
    inner = record.get("envelope")
    if isinstance(inner, dict):
        envelope = dict(inner)
        if "lifecycle" not in envelope and "lifecycle" in record:
            envelope["lifecycle"] = record["lifecycle"]
        if "id" not in envelope and "id" in record:
            envelope["id"] = record["id"]
    else:
        envelope = record
    action_key = envelope.get("action_key")
    if not isinstance(action_key, str) or not action_key:
        return None
    if "lifecycle" not in envelope and "alternatives" not in envelope:
        return None
    return envelope


def iter_ledger_records(ledger: Any) -> list:
    if not isinstance(ledger, dict):
        return []
    found = []
    for bucket in ("recent", "episodic"):
        items = ledger.get(bucket) or []
        if isinstance(items, list):
            found.extend(items)
    pending = ledger.get("pending") or {}
    if isinstance(pending, dict):
        found.extend(pending.values())
    elif isinstance(pending, list):
        found.extend(pending)
    return found


def extract_envelopes(learned_state: Any, journal_records: Any) -> list:
    envelopes = []
    if isinstance(learned_state, dict) and "decision_ledger" in learned_state:
        ledger = learned_state.get("decision_ledger")
        if isinstance(ledger, dict):
            for record in iter_ledger_records(ledger):
                envelope = _unwrap_envelope(record)
                if envelope is not None:
                    envelopes.append(envelope)
    if isinstance(journal_records, list):
        for record in journal_records:
            envelope = _unwrap_envelope(record)
            if envelope is not None:
                envelopes.append(envelope)
    return envelopes


def collect_trusted_keys(
    learned_state: Any,
    envelopes: list,
    extra: Optional[set] = None,
) -> set:
    """C7 trusted keys, plus any extra the caller labelled, plus influence keys.

    Influence on an envelope is a production fallback when causal_dynamics is
    missing from the file. Extra keys exist so a simulation fixture can name
    the C8 rank_new set without pretending those edges were on disk.
    """
    trusted = trusted_keys_from_learned_state(learned_state)
    keys = trusted if trusted is not None else set()
    if extra:
        keys.update(extra)
    for envelope in envelopes:
        if _influence_valid(envelope.get("causal_influence")):
            key = envelope.get("action_key")
            if isinstance(key, str) and key:
                keys.add(key)
    return keys


def trusted_keys_from_learned_state(learned_state: Any) -> Optional[set]:
    """C7 trusted action keys, or None if the model was not in the file.

    `causal_graph_edges` is the older Pearl graph. A high-confidence edge
    there is not interventional support and must not be treated as trusted.
    """
    if not isinstance(learned_state, dict):
        return None
    dynamics = learned_state.get("causal_dynamics")
    if dynamics is None:
        return None
    keys = set()
    edges = []
    if isinstance(dynamics, dict):
        maybe = dynamics.get("edges")
        if isinstance(maybe, list):
            edges = maybe
        elif isinstance(maybe, dict):
            edges = list(maybe.values())
    for edge in edges:
        if not isinstance(edge, dict):
            continue
        if edge.get("trusted") is True:
            cause = edge.get("cause")
            if isinstance(cause, str) and cause:
                keys.add(cause)
    return keys


def candidates_of(envelope: dict) -> Optional[list]:
    """Chosen action plus recorded alternatives. Missing utility is not zero."""
    action_key = envelope.get("action_key")
    if not isinstance(action_key, str) or not action_key:
        return None
    rows = []
    seen = set()

    def add(key: Any, utility: Any, family_hint: str = "") -> None:
        if not isinstance(key, str) or not key or key in seen:
            return
        seen.add(key)
        rows.append(
            {
                "action_key": key,
                "expected_utility": _finite(utility),
                "family": _family_of(key, family_hint),
            }
        )

    add(action_key, _chosen_utility(envelope))
    alternatives = envelope.get("alternatives") or []
    if isinstance(alternatives, list):
        for alt in alternatives:
            if not isinstance(alt, dict):
                continue
            add(alt.get("action_key"), alt.get("expected_utility"))
    if not rows:
        return None
    return rows


def _family_of(action_key: str, hint: str = "") -> str:
    if hint:
        return hint
    if action_key.startswith("boost:"):
        return "boost"
    if action_key.startswith("throttle:"):
        return "throttle"
    return "other"


def _chosen_utility(envelope: dict) -> Any:
    predictions = envelope.get("predictions") or []
    if isinstance(predictions, list):
        for pred in predictions:
            if isinstance(pred, dict) and "expected_utility" in pred:
                return pred.get("expected_utility")
    return None


def ranking_eligible(candidates: list) -> bool:
    if len(candidates) < 2:
        # A singleton cannot change rank. It is still a decision, but it is
        # not a ranking comparison — leave it out of the old-vs-new table.
        return False
    return all(row["expected_utility"] is not None for row in candidates)


def rank_old(candidates: list) -> list:
    """Pre-C8: utility only, original family blocks preserved."""
    return _rank(candidates, trusted_keys=set(), bump=False)


def rank_new(candidates: list, trusted_keys: set) -> list:
    return _rank(candidates, trusted_keys=trusted_keys, bump=True)


def _rank(candidates: list, trusted_keys: set, bump: bool) -> list:
    def sort_key(row: dict):
        key = row["action_key"]
        trusted = key in trusted_keys
        utility = row["expected_utility"]
        if utility is None:
            utility = float("-inf")
        if bump and row["family"] == "throttle" and trusted:
            utility = utility + TRUSTED_IMPACT_BUMP
        # Boosts: trusted first (True > False). Throttles/others: utility desc.
        if row["family"] == "boost":
            return (0, 0 if (bump and trusted) else 1, -utility, key)
        if row["family"] == "throttle":
            return (1, 0, -utility, key)
        return (2, 0, -utility, key)

    return sorted(candidates, key=sort_key)


def observed_utility(envelope: dict) -> Optional[float]:
    outcome = envelope.get("observed_outcome")
    if not isinstance(outcome, dict):
        return None
    metrics = outcome.get("observed_metrics")
    if not isinstance(metrics, dict):
        return None
    return _finite(metrics.get("utility_delta"))


def compare_envelopes(envelopes: list, trusted_keys: set) -> dict:
    """Old vs new over the same envelopes. Empty in → undefined, never zero."""
    if not envelopes:
        return {
            "n_envelopes": 0,
            "n_ranking_eligible": 0,
            "additional_actions": undefined(
                "no eligible episodes (n_ranking_eligible=0 / n_envelopes=0)"
            ),
            "dropped_actions": undefined(
                "no eligible episodes (n_ranking_eligible=0 / n_envelopes=0)"
            ),
            "vetoes": undefined("no eligible episodes (n_envelopes=0)"),
            "deferrals": undefined("no eligible episodes (n_envelopes=0)"),
            "regressions": undefined("no eligible episodes (n_ranking_eligible=0)"),
            "estimated_utility": undefined(
                "no eligible episodes (n_ranking_eligible=0)"
            ),
            "false_positives": undefined(
                "no eligible episodes (n_ranking_eligible=0)"
            ),
            "cpu_cost": undefined(
                "CPU cost is not stored on ledger envelopes; live snapshot only"
            ),
            "decision_p95": undefined(
                "decision p95 is not stored on ledger envelopes; live snapshot only"
            ),
        }

    ranking_rows = []
    veto_rows = []
    defer_rows = []
    for envelope in envelopes:
        lifecycle = _lifecycle_of(envelope)
        influence = envelope.get("causal_influence")
        veto_rows.append(
            {
                "lifecycle": lifecycle,
                "veto": lifecycle in VETO_LIFECYCLES,
                "influenced": _influence_valid(influence),
                "action_key": envelope.get("action_key"),
            }
        )
        defer_rows.append(
            {
                "lifecycle": lifecycle,
                "deferred": lifecycle in DEFERRED_LIFECYCLES,
            }
        )
        candidates = candidates_of(envelope)
        if candidates is None or not ranking_eligible(candidates):
            continue
        old_order = rank_old(candidates)
        new_order = rank_new(candidates, trusted_keys)
        old_pick = old_order[0]["action_key"]
        new_pick = new_order[0]["action_key"]
        old_utility = old_order[0]["expected_utility"]
        new_utility = new_order[0]["expected_utility"]
        if new_order[0]["family"] == "throttle" and new_pick in trusted_keys:
            new_utility = (new_utility or 0.0) + TRUSTED_IMPACT_BUMP
        realized = observed_utility(envelope)
        ranking_rows.append(
            {
                "action_key": envelope.get("action_key"),
                "old_pick": old_pick,
                "new_pick": new_pick,
                "changed": old_pick != new_pick,
                "old_utility": old_utility,
                "new_utility": new_utility,
                "realized_utility": realized,
                "influenced": _influence_valid(influence),
            }
        )

    n_env = len(envelopes)
    n_rank = len(ranking_rows)
    vetoes = pd.DataFrame(veto_rows)
    deferrals = pd.DataFrame(defer_rows)

    # Historical veto/defer counts have a denominator even when ranking
    # cannot run: they are facts about the recorded lifecycle, not a policy
    # counterfactual.
    veto_count = int(vetoes["veto"].sum())
    influenced_vetoes = int((vetoes["veto"] & vetoes["influenced"]).sum())
    defer_count = int(deferrals["deferred"].sum())

    if n_rank == 0:
        ranking = {
            "additional_actions": undefined(
                "no ranking-eligible episodes (n_ranking_eligible=0 / n_envelopes={})".format(
                    n_env
                )
            ),
            "dropped_actions": undefined(
                "no ranking-eligible episodes (n_ranking_eligible=0 / n_envelopes={})".format(
                    n_env
                )
            ),
            "regressions": undefined(
                "no ranking-eligible episodes (n_ranking_eligible=0 / n_envelopes={})".format(
                    n_env
                )
            ),
            "estimated_utility": undefined(
                "no ranking-eligible episodes (n_ranking_eligible=0 / n_envelopes={})".format(
                    n_env
                )
            ),
            "false_positives": undefined(
                "no ranking-eligible episodes (n_ranking_eligible=0 / n_envelopes={})".format(
                    n_env
                )
            ),
        }
    else:
        frame = pd.DataFrame(ranking_rows)
        additional = int(frame["changed"].sum())
        # Same table, opposite direction: old pick that new did not keep.
        dropped = additional
        realized = frame["realized_utility"]
        realized_known = realized.notna()
        n_realized = int(realized_known.sum())
        if n_realized == 0:
            regressions = undefined(
                "no observed_outcome.utility_delta (n_realized=0 / n_ranking_eligible={})".format(
                    n_rank
                )
            )
            false_positives = undefined(
                "no observed_outcome.utility_delta (n_realized=0 / n_ranking_eligible={})".format(
                    n_rank
                )
            )
        else:
            changed = frame["changed"]
            worse = changed & realized_known & (realized < 0)
            false_pos = changed & realized_known & (realized <= 0)
            regressions = {
                "value": int(worse.sum()),
                "denominator": "n_realized={} / n_ranking_eligible={}".format(
                    n_realized, n_rank
                ),
            }
            false_positives = {
                "value": int(false_pos.sum()),
                "denominator": "n_realized={} / n_ranking_eligible={}".format(
                    n_realized, n_rank
                ),
            }
        ranking = {
            "additional_actions": {
                "value": additional,
                "denominator": "n_ranking_eligible={}".format(n_rank),
            },
            "dropped_actions": {
                "value": dropped,
                "denominator": "n_ranking_eligible={}".format(n_rank),
            },
            "regressions": regressions,
            "estimated_utility": {
                "old": round(float(frame["old_utility"].sum()), 6),
                "new": round(float(frame["new_utility"].sum()), 6),
                "delta": round(
                    float(frame["new_utility"].sum() - frame["old_utility"].sum()),
                    6,
                ),
                "denominator": "n_ranking_eligible={}".format(n_rank),
            },
            "false_positives": false_positives,
        }

    return {
        "n_envelopes": n_env,
        "n_ranking_eligible": n_rank,
        **ranking,
        "vetoes": {
            "historical": veto_count,
            "influenced_then_vetoed": influenced_vetoes,
            "denominator": "n_envelopes={}".format(n_env),
        },
        "deferrals": {
            "historical_expired": defer_count,
            "denominator": "n_envelopes={}".format(n_env),
            "note": (
                "DecisionLifecycle has no Deferred variant; Lab deferrals are "
                "a live metric, not a per-envelope replay field"
            ),
        },
        "cpu_cost": undefined(
            "CPU cost is not stored on ledger envelopes; live snapshot only"
        ),
        "decision_p95": undefined(
            "decision p95 is not stored on ledger envelopes; live snapshot only"
        ),
    }


def live_snapshot(metrics: Read) -> dict:
    if not metrics:
        return {
            "ok": False,
            "describe": metrics.describe(),
            "fields": {},
        }
    fields = {}
    for key in LIVE_METRIC_KEYS:
        if key not in metrics.value:
            fields[key] = undefined("field absent from deployed metrics")
        else:
            fields[key] = {
                "value": metrics.value[key],
                "denominator": "cycles={}".format(metrics.value.get("cycles")),
            }
    return {
        "ok": True,
        "describe": metrics.describe(),
        "source": metrics.source.value if metrics.source else None,
        "age_secs": metrics.age_secs,
        "note": (
            "Snapshot of the deployed daemon. These numbers are not an "
            "old-vs-new policy delta."
        ),
        "fields": fields,
    }


def replay(
    metrics: Read,
    journal: Read,
    learned: Read,
) -> dict:
    sources = {
        "runtime_metrics": describe_source(metrics),
        "journal": describe_source(journal),
        "learned_state": describe_source(learned),
    }

    journal_n = None
    journal_reason = None
    if not journal:
        journal_reason = journal.error or "unreadable"
    else:
        records = journal.value.get("records") if isinstance(journal.value, dict) else None
        malformed = (
            journal.value.get("malformed") if isinstance(journal.value, dict) else None
        )
        if not isinstance(records, list):
            journal_reason = "journal read did not contain a records list"
        else:
            journal_n = len(records)
            sources["journal"]["malformed"] = malformed
            sources["journal"]["n_records"] = journal_n

    learned_present = bool(learned)
    learned_has_ledger = (
        isinstance(learned.value, dict) and "decision_ledger" in learned.value
        if learned
        else False
    )

    envelopes = extract_envelopes(
        learned.value if learned else None,
        (journal.value.get("records") if journal and isinstance(journal.value, dict) else None),
    )

    trusted_keys = collect_trusted_keys(
        learned.value if learned else None,
        envelopes,
    )

    if envelopes:
        comparison = compare_envelopes(envelopes, trusted_keys)
        eligibility = {
            "status": "ok",
            "n_envelopes": comparison["n_envelopes"],
            "n_ranking_eligible": comparison["n_ranking_eligible"],
            "reason": None,
            "trusted_keys": sorted(trusted_keys),
        }
    elif not learned:
        # The ledger is in-memory / learned_state, not journal.jsonl.
        # An unreadable learned_state means the true N is unknown, not zero.
        reason = (
            "learned_state unreadable ({}); cannot know whether a historical "
            "DecisionLedger exists. journal: {}".format(
                learned.error or "unknown",
                journal.describe() if journal else (journal.error or "unreadable"),
            )
        )
        eligibility = {
            "status": "unreadable",
            "n_envelopes": None,
            "n_ranking_eligible": None,
            "reason": reason,
        }
        comparison = {
            "additional_actions": undefined(reason),
            "dropped_actions": undefined(reason),
            "vetoes": undefined(reason),
            "deferrals": undefined(reason),
            "regressions": undefined(reason),
            "estimated_utility": undefined(reason),
            "false_positives": undefined(reason),
            "cpu_cost": undefined(
                "CPU cost is not stored on ledger envelopes; live snapshot only"
            ),
            "decision_p95": undefined(
                "decision p95 is not stored on ledger envelopes; live snapshot only"
            ),
        }
    else:
        eligibility = {
            "status": "none",
            "n_envelopes": 0,
            "n_ranking_eligible": 0,
            "reason": (
                "learned_state readable but no DecisionEnvelope "
                "(decision_ledger {}; n_journal={})".format(
                    "present" if learned_has_ledger else "absent",
                    journal_n,
                )
            ),
        }
        comparison = compare_envelopes([], set())

    canary = undefined("runtime_metrics unreadable")
    operator = undefined("runtime_metrics unreadable")
    if metrics:
        if "canary_intent" in metrics.value:
            canary = {
                "value": metrics.value.get("canary_intent"),
                "denominator": "cycles={}".format(metrics.value.get("cycles")),
            }
        else:
            canary = undefined("canary_intent absent from deployed metrics")
        if "canary_operator_intent" in metrics.value:
            operator = {
                "value": metrics.value.get("canary_operator_intent"),
                "denominator": "cycles={}".format(metrics.value.get("cycles")),
            }
        else:
            operator = undefined(
                "canary_operator_intent absent from deployed metrics (C1 not live)"
            )

    return {
        "sources": sources,
        "eligibility": eligibility,
        "comparison": comparison,
        "live_snapshot": live_snapshot(metrics),
        "operator_canary": {
            "canary_intent": canary,
            "canary_operator_intent": operator,
            "note": (
                "Replay does not recommend activation. Canary intent stays as "
                "the operator set it."
            ),
        },
        "denominators": {
            "journal_records": journal_n,
            "journal_records_reason": journal_reason,
            "learned_state_ok": learned_present,
            "learned_state_has_decision_ledger": learned_has_ledger,
            "n_envelopes": eligibility.get("n_envelopes"),
            "n_ranking_eligible": eligibility.get("n_ranking_eligible"),
            "live_cycles": (
                metrics.value.get("cycles") if metrics and isinstance(metrics.value, dict) else None
            ),
        },
    }


def fixture_is_labelled(data: Any) -> bool:
    if not isinstance(data, dict):
        return False
    if data.get("not_production") is True:
        return True
    label = "{} {}".format(data.get("label") or "", data.get("provenance") or "")
    return "simulation" in label.lower()


def load_fixture(path: Path) -> dict:
    raw = path.read_text(encoding="utf-8")
    data = json.loads(raw)
    if not fixture_is_labelled(data):
        raise ValueError(
            "refusing to replay {}: it is not labelled as a simulation fixture".format(
                path
            )
        )
    return data


def fixture_regression_significance(comparison: dict) -> dict:
    """Whether a fixture regression count is a significance claim. It is not.

    A labelled fixture can contain a designed negative utility_delta so the
    comparison prints a count. That count has a denominator. It does not have
    a hypothesis test, and it is not production.
    """
    n_env = comparison.get("n_envelopes")
    n_rank = comparison.get("n_ranking_eligible")
    regressions = comparison.get("regressions") or {}
    estimated = comparison.get("estimated_utility") or {}
    note = (
        "SIMULATION. Significance on this fixture is not a production "
        "finding. Replay does not recommend activation."
    )
    if not isinstance(regressions, dict) or regressions.get("value") is None:
        return {
            "significant": None,
            "value": None,
            "reason": "undefined ({})".format(
                regressions.get("reason") if isinstance(regressions, dict) else "no comparison"
            ),
            "denominator": "n_ranking_eligible={} / n_envelopes={}".format(n_rank, n_env),
            "note": note,
        }
    count = regressions.get("value")
    denom = regressions.get("denominator")
    delta = estimated.get("delta") if isinstance(estimated, dict) else None
    return {
        "significant": None,
        "value": None,
        "fixture_regression_count": count,
        "estimated_utility_delta": delta,
        "reason": (
            "significance undefined: simulation fixture, "
            "{} , n_ranking_eligible={}, n_envelopes={}. "
            "A count is not a test."
        ).format(denom, n_rank, n_env),
        "denominator": denom,
        "note": note,
    }


def replay_fixture(path: Optional[Path] = None) -> dict:
    """Old vs C8 on a labelled simulation fixture. Never production."""
    fixture_path = Path(path) if path is not None else DEFAULT_FIXTURE
    data = load_fixture(fixture_path)
    learned = data.get("learned_state")
    extra = set()
    for key in data.get("trusted_keys") or []:
        if isinstance(key, str) and key:
            extra.add(key)
    journal_records = data.get("envelopes") if isinstance(data.get("envelopes"), list) else None
    envelopes = extract_envelopes(learned, journal_records)
    trusted_keys = collect_trusted_keys(learned, envelopes, extra=extra)
    comparison = compare_envelopes(envelopes, trusted_keys)
    n_env = comparison.get("n_envelopes")
    n_rank = comparison.get("n_ranking_eligible")
    return {
        "provenance": "simulation-fixture",
        "label": data.get("label") or "simulation-fixture",
        "not_production": True,
        "path": str(fixture_path),
        "note": (
            "SIMULATION. Labelled fixture, not production. "
            "Denominator is this file's n_envelopes and n_ranking_eligible."
        ),
        "n_envelopes": n_env,
        "n_ranking_eligible": n_rank,
        "trusted_keys": sorted(trusted_keys),
        "comparison": comparison,
        "regression_significance": fixture_regression_significance(comparison),
        "denominators": {
            "n_envelopes": n_env,
            "n_ranking_eligible": n_rank,
            "source": "simulation-fixture",
        },
    }


def combine_report(production: dict, fixture: Optional[dict]) -> dict:
    return {
        "production": production,
        "fixture": fixture,
        "note": (
            "Production and simulation fixture are separate blocks. "
            "Fixture N does not fill in an unreadable production read. "
            "Replay does not recommend activation."
        ),
    }


COMPARISON_KEYS = (
    "additional_actions",
    "dropped_actions",
    "vetoes",
    "deferrals",
    "regressions",
    "estimated_utility",
    "false_positives",
    "cpu_cost",
    "decision_p95",
)


def _format_comparison_line(key: str, payload: Any, prefix: str = "") -> str:
    label = "{}{:<28}".format(prefix, key)
    if isinstance(payload, dict) and payload.get("value") is None and "reason" in payload:
        return "{} undefined  ({})".format(label, payload["reason"])
    return "{} {}".format(label, payload)


def render_production(report: dict) -> str:
    lines = []
    lines.append("=== production ===")
    lines.append("Decision Ledger replay  (old ranking vs C8 trusted-edge ranking)")
    lines.append("sources:")
    for name, src in report["sources"].items():
        lines.append("  {:<16} {}".format(name, src.get("describe")))
    elig = report["eligibility"]
    lines.append("eligibility: status={} n_envelopes={} n_ranking_eligible={}".format(
        elig.get("status"),
        elig.get("n_envelopes"),
        elig.get("n_ranking_eligible"),
    ))
    if elig.get("reason"):
        lines.append("  reason: {}".format(elig["reason"]))
    lines.append("comparison:")
    cmp_ = report["comparison"]
    for key in COMPARISON_KEYS:
        lines.append(_format_comparison_line(key, cmp_.get(key), prefix="  "))
    live = report["live_snapshot"]
    lines.append("live snapshot: {}".format(live.get("describe")))
    if live.get("note"):
        lines.append("  {}".format(live["note"]))
    fields = live.get("fields") or {}
    for key in (
        "cycles",
        "p95_cycle_ms",
        "energy_cpu_watts",
        "canary_intent",
        "canary_operator_intent",
        "closed_loop",
        "continuity_speculation_allowed",
        "continuity_reason",
    ):
        payload = fields.get(key)
        if isinstance(payload, dict) and payload.get("value") is None:
            lines.append("  live.{:<22} undefined  ({})".format(key, payload.get("reason")))
        elif isinstance(payload, dict):
            lines.append("  live.{:<22} {}  [{}]".format(
                key, payload.get("value"), payload.get("denominator")
            ))
    lines.append("operator canary: {}".format(report["operator_canary"]["note"]))
    return "\n".join(lines)


def render_fixture(report: dict) -> str:
    tag = SIMULATION_TAG + " "
    lines = []
    lines.append("=== simulation fixture (not production) ===")
    lines.append("{}SIMULATION — not production".format(tag))
    lines.append("{}path={}".format(tag, report.get("path")))
    lines.append("{}{}".format(tag, report.get("note")))
    lines.append(
        "{}n_envelopes={} n_ranking_eligible={}  (denominator = this fixture)".format(
            tag,
            report.get("n_envelopes"),
            report.get("n_ranking_eligible"),
        )
    )
    lines.append("{}trusted_keys={}".format(tag, report.get("trusted_keys")))
    lines.append("{}comparison:".format(tag))
    cmp_ = report.get("comparison") or {}
    for key in COMPARISON_KEYS:
        lines.append(_format_comparison_line(key, cmp_.get(key), prefix="  " + tag))
    significance = report.get("regression_significance") or {}
    lines.append(
        "{}regression_significance significant={}  ({})".format(
            tag,
            significance.get("significant"),
            significance.get("reason"),
        )
    )
    if significance.get("note"):
        lines.append("{}{}".format(tag, significance["note"]))
    return "\n".join(lines)


def render(report: dict) -> str:
    if "production" in report and "eligibility" not in report:
        parts = [render_production(report["production"])]
        if report.get("note"):
            parts.append(report["note"])
        if report.get("fixture"):
            parts.append("")
            parts.append(render_fixture(report["fixture"]))
        return "\n".join(parts)
    return render_production(report)


def load_production() -> tuple:
    return (
        apollo_audit.runtime_metrics(),
        apollo_audit.journal_entries(),
        apollo_audit.learned_state(),
    )


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--out", type=Path, default=OUT_DIR)
    parser.add_argument(
        "--fixture",
        type=Path,
        default=DEFAULT_FIXTURE,
        help="labelled simulation fixture (not production)",
    )
    parser.add_argument(
        "--skip-fixture",
        action="store_true",
        help="production block only; fixture N stays unprinted, not zero",
    )
    args = parser.parse_args(argv)

    metrics, journal, learned = load_production()
    production = replay(metrics, journal, learned)
    fixture = None if args.skip_fixture else replay_fixture(args.fixture)
    report = combine_report(production, fixture)

    if args.json:
        print(json.dumps(report, indent=2, default=str))
    else:
        print(render(report))

    args.out.mkdir(parents=True, exist_ok=True)
    path = args.out / "decision-ledger-replay.json"
    path.write_text(json.dumps(report, indent=2, default=str), encoding="utf-8")
    print("record   : {}".format(path))

    if not metrics and not journal and not learned:
        return apollo_audit.EXIT_UNMEASURABLE
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Read-only audit of Apollo runtime counters and the retained Decision Ledger."""

import argparse
from collections import Counter, defaultdict, deque
import json
import math
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import apollo_audit
import policy_training

LABEL = re.compile(r"[a-zA-Z0-9_@.-]{1,80}\Z")
OBSERVABILITY = (
    "cycles", "daemon_epoch", "failures", "daemon_cycle_p95_ms",
    "user_interaction_p95_ms", "continuity_state", "continuity_reason",
    "memory_pressure", "swap_used_bytes", "energy_savings_wh", "energy_package_wh",
    "foreground_detection_state", "perceptual_latency_health",
    "perceptual_latency_withhold", "perceptual_latency_sample_count",
)
COGNITION = (
    "ais_score", "nars_beliefs_total", "nars_drift_score", "world_model_ready_actions",
    "cognitive_rlcd_mature_records", "cognitive_rlcd_brier", "cognitive_rlcd_utility",
)
ACTUATION_COUNTERS = (
    "applied", "reverted", "failed_execution", "reverted_by_reason", "failed_by_family",
    "failed_by_reason", "failed_retryability", "cognitive_receipts",
)
COUNTERS = (
    "world_model_actuator_positive_outcomes_total", "world_model_actuator_negative_outcomes_total",
    "world_model_actuator_recovery_outcomes_total", "cognitive_rlcd_useful_total",
    "cognitive_rlcd_harmful_total", "microexperiment_pair_gold_total",
)
CONTEXT_NUMBERS = (
    "cycle", "timestamp_unix", "memory_pressure", "swap_used_bytes",
    "refault_delta_per_sec", "fluidity_score", "perceptual_latency_score",
    "scheduler_jitter_p95_ms", "windowserver_cpu_fraction", "package_watts",
)


def obj(value):
    return value if isinstance(value, dict) else {}


def seq(value):
    return value if isinstance(value, list) else []


def label(value):
    return value if isinstance(value, str) and LABEL.fullmatch(value) else None


def count(value):
    return value if type(value) is int and 0 <= value < 2**64 else None


def number(value):
    return value if count(value) is not None or (
        type(value) is float and math.isfinite(value)
    ) else (value if type(value) is int and -2**63 <= value < 0 else None)


def pick(record, fields, clean):
    return {key: clean(record.get(key)) for key in fields}


def counter_tree(value):
    if isinstance(value, dict):
        return {key: count(item) for key, item in value.items() if label(key)}
    return count(value)


def counter_snapshot(metrics):
    act = obj(metrics.get("actuation"))
    schema = count(act.get("schema_version"))
    snapshot = pick(metrics, ("daemon_epoch", "cycles", *COUNTERS), count)
    snapshot["actuation"] = {"schema_version": schema, **pick(act, ACTUATION_COUNTERS, counter_tree)}
    if schema is None or schema < 5:
        snapshot["actuation"]["reverted_by_reason"] = None
    return snapshot


def counter_delta(end, start):
    if isinstance(end, dict) and isinstance(start, dict):
        return {key: counter_delta(val, start.get(key))
                for key, val in end.items() if key != "schema_version"}
    if count(end) is None or count(start) is None:
        return None
    if end < start:
        raise ValueError("counter-decreased")
    return end - start


def runtime_report(metrics, baseline=None):
    snapshot = counter_snapshot(metrics)
    window = {"status": "session-counters-only", "counters": None}
    if baseline is not None:
        start = counter_snapshot(baseline)
        start_cycle, end_cycle = start["cycles"], snapshot["cycles"]
        start_schema = start["actuation"]["schema_version"]
        try:
            if not start["daemon_epoch"] or start["daemon_epoch"] != snapshot["daemon_epoch"]:
                raise ValueError("daemon-epoch-mismatch-or-missing")
            if start_cycle is None or end_cycle is None or end_cycle <= start_cycle:
                raise ValueError("cycles-not-increasing")
            if not start_schema or start_schema != snapshot["actuation"]["schema_version"]:
                raise ValueError("actuation-schema-mismatch-or-missing")
            first = {k: v for k, v in start.items() if k not in ("cycles", "daemon_epoch")}
            last = {k: v for k, v in snapshot.items() if k in first}
            window = {"status": "measured-counter-delta", "cycles": [start_cycle, end_cycle],
                      "counters": counter_delta(last, first)}
        except ValueError as error:
            window = {"status": "incompatible", "reason": str(error), "counters": None}
    failure = obj(obj(metrics.get("actuation")).get("last_execution_failure"))
    latest = obj(metrics.get("latest_resolved_episode"))
    return {
        "observability": pick(metrics, OBSERVABILITY,
                              lambda value: label(value) or number(value)),
        "cognition_snapshot_not_ablation": pick(metrics, COGNITION, number),
        "jepa_snapshot": {
            **pick(obj(metrics.get("jepa")), ("verdict", "abstain_reason"), label),
            **pick(obj(metrics.get("jepa")), ("generation", "inferences_attempted",
                                               "inferences_accepted", "drift"), number),
        },
        "latest_resolved_episode_not_joined": None if latest.get("present") is not True else {
            **pick(latest, ("id", "resolved_cycle", "expected_utility", "measured_utility", "quality"), number),
            **pick(latest, ("tier", "scope", "causal_result", "calibration_result", "trust_transition"), label),
            "action_family": label(str(latest.get("action", "")).split(":", 1)[0]),
            "windowserver_boost": latest.get("action", "").casefold() == "boost:windowserver"
            if isinstance(latest.get("action"), str) else False,
        },
        "counter_snapshot": snapshot,
        "window": window,
        "last_execution_failure": None if not failure.get("operation") else {
            **pick(failure, ("action_family", "actuator", "reason", "retryability"), label),
            **pick(failure, ("cycle", "errno"), number),
        },
        "lab": {
            **pick(metrics, ("microexperiment_phase", "microexperiment_blocker"), label),
            **pick(metrics, ("microexperiment_pair_gold_total",
                             "microexperiment_control_endpoints_total",
                             "microexperiment_treatment_endpoints_total"), count),
        },
    }


def measurement(decision_id, envelope):
    raw = obj(envelope.get("observed_outcome"))
    # ObservedOutcome uses kebab-case; its nested window and contexts do not.
    pre, post = obj(raw.get("pre-state")), obj(raw.get("post-state"))
    window = pick(obj(raw.get("measurement-window")),
                  ("opened_cycle", "closed_cycle", "horizon_cycles"), count)
    values = pick(obj(raw.get("observed-metrics")), ("utility_delta", "quality"), number)
    utility, quality = values["utility_delta"], values["quality"]
    opened, closed, horizon = (window[key] for key in ("opened_cycle", "closed_cycle", "horizon_cycles"))
    if (envelope.get("empirical_closure") != "measured"
            or count(raw.get("decision-id")) != decision_id or not count(raw.get("action-id"))
            or opened is None or closed is None or opened >= closed or not horizon
            or opened != count(pre.get("cycle")) or closed != count(post.get("cycle"))
            or utility is None or not -1 <= utility <= 1 or quality is None or not 0 <= quality <= 1):
        return None
    t0, t1 = count(pre.get("timestamp_unix")), count(post.get("timestamp_unix"))
    elapsed = (t1 - t0 if t0 and t1 and t1 >= t0 and t1 == count(raw.get("timestamp-unix"))
               else None)
    return {"action_id": raw["action-id"], **window, **values, "elapsed_seconds": elapsed,
            "tier": label(raw.get("tier")), "provenance": label(raw.get("provenance")),
            "pre": pick(pre, CONTEXT_NUMBERS, number), "post": pick(post, CONTEXT_NUMBERS, number)}


def trace(row, ack):
    envelope = obj(row.get("envelope", row))
    decision_id = envelope["id"]
    key = envelope["action_key"]
    family = label(key.split(":", 1)[0]) or "unknown"
    windowserver = key.casefold() == "boost:windowserver"
    context = obj(envelope.get("cognitive_context"))
    receipt = obj(envelope.get("receipt"))
    measured = measurement(decision_id, envelope)
    attributed = obj(envelope.get("attributed_outcome"))
    same_outcome = (measured is not None and count(attributed.get("action-id")) == measured["action_id"])
    terminal = label(receipt.get("disposition")) or label(envelope.get("lifecycle")) or "unknown"
    predictions = [
        {**pick(obj(p), ("source", "binary_target"), label),
         **pick(obj(p), ("expected_utility", "uncertainty", "positive_probability"), number),
         "horizon_cycles": count(obj(p).get("horizon_cycles"))}
        for p in seq(envelope.get("predictions"))[:8] if isinstance(p, dict)
    ]
    utility = measured["utility_delta"] if measured else None
    if terminal in ("rejected", "blocked", "vetoed", "expired"):
        stratum = "rejected-or-blocked"
    elif terminal == "failed":
        stratum = "failed"
    elif utility is None and envelope.get("empirical_closure") == "measured":
        stratum = "measurement-unreadable"
    elif utility is None:
        stratum = "not-measured"
    else:
        stratum = "positive" if utility > 0 else "negative" if utility < 0 else "neutral"
    return {
        "decision_id": decision_id, "family": family, "windowserver_boost": windowserver,
        "sample_stratum": stratum, "terminal": terminal,
        "proposed_cycle": count(envelope.get("proposed_cycle")),
        "settled_cycle": count(row.get("settled_cycle")),
        "recorded_authority_eligible": (row.get("authority_eligible")
                                        if type(row.get("authority_eligible")) is bool else None),
        "predictions": predictions,
        "advisers": [
            {"adviser": label(p.get("adviser")), **pick(p, ("support", "uncertainty"), number)}
            for p in seq(envelope.get("adviser_contributions"))[:16] if isinstance(p, dict)
        ],
        "causal_influence": pick(obj(envelope.get("causal_influence")),
                                 ("evidence_id", "model_revision"), count),
        "lineage": {
            **pick(context, ("proposal_id", "materialization_id", "admission_id", "execution_id",
                             "proposal_probability_q", "proposal_confidence_q"), count),
            **pick(context, ("materialization_reason", "admission_reason"), label),
            "terminal_reason": label(envelope.get("terminal_reason")),
        },
        "survival": pick(obj(envelope.get("survival_support")), (
            "strategy_id", "source_episode_id", "recurrence_episode_id",
            "context_match_q", "strategy_uncertainty_q",
        ), count),
        "receipt": (None if not receipt else {
            **pick(receipt, ("receipt_id", "observed_cycle"), count),
            **pick(receipt, ("disposition", "reversion_reason"), label),
            "local_source": label(obj(obj(receipt.get("attribution")).get("local")).get("source")),
        }),
        "empirical_closure": label(envelope.get("empirical_closure")),
        "measurement": measured,
        "checkpoints_seconds": {"5": None, "30": None, "60": None},
        "stored_attribution": (None if not same_outcome else {
            "confidence": number(obj(attributed.get("attribution-confidence")).get("known")),
            "confounders": [label(x) for x in seq(attributed.get("confounders"))[:16]],
            "competing_actions": [count(x) for x in seq(attributed.get("competing-actions"))[:32]],
        }),
        "learning": {"handoff_terminal_ack": (
            True if ack and "observed_outcome" in ack and ack.get("empirical_closure") in ("measured", "censored")
            and ack.get("empirical_closure") == envelope.get("empirical_closure")
            and ack.get("observed_outcome") == envelope.get("observed_outcome") else None
        ), "policy_update": None},
    }


def ledger_report(ledger, limit):
    pending = obj(ledger.get("pending")).values()
    # The recent copy wins over the historical copy. Neither disk bucket is
    # joined to live counters; they do not necessarily describe the same boot.
    buckets = (seq(ledger.get("recent")), seq(ledger.get("episodic")),
               seq(ledger.get("learning_pending")), pending)
    rows, duplicates, malformed = {}, 0, 0
    for bucket in buckets:
        for row in bucket:
            row = obj(row)
            envelope = obj(row.get("envelope", row))
            decision_id = count(envelope.get("id"))
            key = envelope.get("action_key")
            if not decision_id or count(row.get("id")) != decision_id or not isinstance(key, str) or not key:
                malformed += 1
            elif decision_id in rows:
                duplicates += 1
            else:
                rows[decision_id] = row
    acks = {count(item.get("decision_id")): item for item in seq(ledger.get("learning_acks"))
            if isinstance(item, dict) and count(item.get("decision_id"))}
    strata = defaultdict(deque)
    outcomes, terminals, restores = defaultdict(Counter), Counter(), Counter()
    forecast_pairs = []
    windowserver_count = unreadable_measurements = off_schedule_observations = 0
    for decision_id in sorted(rows, reverse=True):
        item = trace(rows[decision_id], acks.get(decision_id))
        strata[item["sample_stratum"]].append(item)
        terminals[item["terminal"]] += 1
        observed = item["measurement"]
        family = outcomes[item["family"]]
        if observed is None:
            if item["empirical_closure"] == "measured":
                unreadable_measurements += 1
                family["measurement_unreadable"] += 1
            else:
                family["not_measured"] += 1
        else:
            utility = observed["utility_delta"]
            direction = "positive" if utility > 0 else "negative" if utility < 0 else "neutral"
            family[direction] += 1
            if utility:
                size = "lt_0.05" if abs(utility) < 0.05 else "lt_0.20" if abs(utility) < 0.20 else "ge_0.20"
                family[f"{direction}_utility_magnitude_{size}"] += 1
        if item["terminal"] == "reverted":
            reason = obj(item["receipt"]).get("reversion_reason")
            restores[reason if reason in ("ttl-expired", "justification-expired") else "unknown"] += 1
        if not item["windowserver_boost"]:
            continue
        windowserver_count += 1
        if observed and item["terminal"] == "applied":
            if observed["closed_cycle"] - observed["opened_cycle"] != observed["horizon_cycles"]:
                off_schedule_observations += 1
                continue
            for p in item["predictions"]:
                expected = p["expected_utility"]
                if p["horizon_cycles"] == observed["horizon_cycles"] and expected is not None and -1 <= expected <= 1:
                    forecast_pairs.append({"decision_id": decision_id, "source": p["source"],
                                           "horizon_cycles": p["horizon_cycles"],
                                           "elapsed_seconds": observed["elapsed_seconds"],
                                           "expected_utility": expected,
                                           "observed_utility": observed["utility_delta"],
                                           "tier": observed["tier"]})
    sample = []
    while len(sample) < limit and any(strata.values()):
        for name in sorted(strata):
            if strata[name] and len(sample) < limit:
                sample.append(strata[name].popleft())
    return {
        "coverage": {"scope": "retained-checkpoint-not-session", "unique_decisions": len(rows),
                     "duplicate_copies": duplicates, "malformed_rows": malformed,
                     "measured_closure_unreadable": unreadable_measurements,
                     "sample_size": len(sample),
                     "sample_method": "round-robin-outcome-strata-newest-id-first"},
        "terminal_counts": terminals, "retained_reversions_by_reason": restores,
        "outcomes_by_family": outcomes,
        "windowserver": {"retained_boosts": windowserver_count,
                         "off_schedule_observations": off_schedule_observations,
                         "same_horizon_forecast_pairs": len(forecast_pairs),
                         "pairs_descriptive_only": forecast_pairs},
        "policy_training": policy_training.report(rows, measurement),
        "sample": sample,
    }


def describe(read):
    return {"ok": bool(read), "source": read.source.value if read.source else None,
            "age_secs": read.age_secs, "error": read.error}


def audit(metrics, state, limit, baseline=None):
    ledger = obj(state.value).get("decision_ledger")
    return {
        "schema_version": 1,
        "sources": {"metrics": describe(metrics), "learned_state": describe(state)},
        "runtime": runtime_report(metrics.value, baseline) if isinstance(metrics.value, dict) else None,
        "ledger": ledger_report(ledger, limit) if isinstance(ledger, dict) else None,
        "studies": {
            "apollo_on_off": "not-evaluated", "ablation": "not-evaluated",
            "criteria": dict.fromkeys((
                "net_energy", "user_latency_and_fluidity", "held_out_calibration",
                "persistent_learning", "safety_in_new_scenarios",
            ), "not-evaluated"),
        },
        "limits": [
            "Session counters, retained ledger outcomes and RLCD are different populations.",
            "A forecast/measurement pair is descriptive, not a controlled experiment.",
            "Ledger supplies one recorded window, not a 5/30/60-second trace.",
            "Pre-state is from the measurement window, not necessarily the proposal observation.",
            "A terminal learning ACK does not distinguish committed from terminally rejected.",
            "No raw targets, PIDs, or free-text diagnostics are exported; WindowServer is flagged explicitly.",
        ],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sample", type=int, choices=range(30, 51), default=40, metavar="30..50")
    parser.add_argument("--metrics", type=Path, help="offline raw metrics JSON")
    parser.add_argument("--state", type=Path, help="offline learned_state.json")
    parser.add_argument("--baseline", type=Path, help="earlier metrics JSON or audit report, same daemon epoch")
    args = parser.parse_args()

    def read_metrics(path, allow_report=False):
        read = apollo_audit.read_json(path)
        if allow_report and read and isinstance(read.value, dict) and "runtime" in read.value:
            snapshot = obj(read.value.get("runtime")).get("counter_snapshot")
            if isinstance(snapshot, dict):
                return apollo_audit.Read(snapshot, read.source, age_secs=read.age_secs)
            return apollo_audit.failed("audit report has no counter snapshot")
        return read if isinstance(read.value, dict) or not read else apollo_audit.failed("expected metrics object")

    baseline = read_metrics(args.baseline, allow_report=True) if args.baseline else None
    if baseline is not None and not baseline:
        parser.error(baseline.describe())
    metrics = (read_metrics(args.metrics) if args.metrics else
               apollo_audit.runtime_metrics(max_age_secs=apollo_audit.MAX_TRUSTWORTHY_AGE_SECS))
    state = apollo_audit.read_json(args.state) if args.state else apollo_audit.learned_state()
    report = audit(metrics, state, args.sample, baseline.value if baseline else None)
    print(json.dumps(report, indent=2, allow_nan=False))
    if report["ledger"] is None or report["runtime"] is None:
        return apollo_audit.EXIT_UNMEASURABLE
    return 2 if report["runtime"]["window"]["status"] == "incompatible" else 0


if __name__ == "__main__":
    sys.exit(main())

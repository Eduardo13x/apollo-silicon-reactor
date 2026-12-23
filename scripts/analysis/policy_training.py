"""Offline forecast calibration. Never an actuator, policy importer, or causal test."""

from collections import Counter, defaultdict
import math


MAX_ROWS = 1024
MAX_FORECASTS = 8
MIN_TRAIN = 8
MIN_HOLDOUT = 8
MAX_CORRECTION = 0.20
FAMILIES = frozenset("""
    boost throttle freeze unfreeze memorystatus sysctl spotlight quarantine
    thread_qos markov_prewarm interaction_qos io_shaping predictive_threshold
    predictive_profile predictive_prethrottle predictive_purge chromium_ecore
    chromium_purge chromium_jetsam coordinated
""".split())
WORKLOADS = frozenset(("build", "coding", "llm-inference", "browsing", "idle"))
SOURCES = frozenset(("world-model", "world-model-temporal", "causal-graph"))


def object_or_empty(value):
    return value if isinstance(value, dict) else {}


def uint(value):
    return value if type(value) is int and 0 <= value < 2**64 else None


def bounded(value, low, high):
    return type(value) in (float, int) and low <= value <= high


def stable_context(before, after):
    hardware = tuple(uint(before.get(key)) for key in ("p_core_count", "e_core_count", "total_ram_bytes"))
    if (None in hardware or not hardware[0] or not hardware[2]
            or hardware != tuple(uint(after.get(key)) for key in
                                 ("p_core_count", "e_core_count", "total_ram_bytes"))):
        return None
    epoch = uint(before.get("source_daemon_epoch"))
    workload = before.get("workload")
    pressure = before.get("memory_pressure")
    audio = before.get("user_audio_active")
    call = before.get("user_call_in_progress")
    if (not epoch or epoch != uint(after.get("source_daemon_epoch"))
            or not isinstance(workload, str) or workload not in WORKLOADS
            or workload != after.get("workload") or not bounded(pressure, 0, 1)
            or before.get("collector_pressure_alive") is not True
            or type(audio) is not bool or type(call) is not bool):
        return None
    band = "low" if pressure < 0.35 else "elevated" if pressure < 0.55 else "high"
    return epoch, hardware, workload, "active" if (audio or call) else "inactive", band


def example(row, decision_id, read_measurement):
    env = object_or_empty(row.get("envelope"))
    closure = env.get("empirical_closure")
    if closure == "censored":
        return "censored", None
    if env.get("lifecycle") != "applied":
        return "not-applied", None
    observed = read_measurement(decision_id, env)
    if observed is None or observed["quality"] <= 0:
        return "unmeasured-or-invalid", None
    if observed["provenance"] != "observed_local":
        return "nonlocal-measurement", None
    receipt = object_or_empty(env.get("receipt"))
    applied = uint(receipt.get("observed_cycle"))
    proposed, settled = uint(env.get("proposed_cycle")), uint(row.get("settled_cycle"))
    local = object_or_empty(object_or_empty(receipt.get("attribution")).get("local"))
    if (row.get("lifecycle") != "settled" or env.get("empirical_conflict", False) is not False
            or receipt.get("disposition") != "applied" or not uint(receipt.get("receipt_id"))
            or not isinstance(local.get("source"), str) or not local["source"]
            or None in (applied, proposed, settled) or not proposed <= applied <= settled
            or applied > observed["opened_cycle"]):
        return "inconsistent-receipt", None
    horizon = observed["horizon_cycles"]
    if observed["closed_cycle"] - observed["opened_cycle"] != horizon:
        return "off-horizon", None
    raw = env["observed_outcome"]
    pre, post = raw["pre-state"], raw["post-state"]
    context = stable_context(pre, post)
    if context is None:
        return "unstable-context", None
    start, end = uint(pre.get("timestamp_unix")), uint(post.get("timestamp_unix"))
    if not start or not end or start >= end or observed["elapsed_seconds"] is None:
        return "missing-chronology", None
    family = env["action_key"].split(":", 1)[0]
    if family not in FAMILIES:
        return "unregistered-family", None
    forecasts = env.get("predictions")
    if not isinstance(forecasts, list) or not 0 < len(forecasts) <= MAX_FORECASTS:
        return "missing-or-oversized-forecast", None
    predictions = {}
    for prediction in forecasts:
        prediction = object_or_empty(prediction)
        source = prediction.get("source")
        if (not isinstance(source, str) or source not in SOURCES
                or uint(prediction.get("horizon_cycles")) != horizon):
            continue
        value = prediction.get("expected_utility")
        if not bounded(value, -1, 1) or (source in predictions and predictions[source] != value):
            return "ambiguous-forecast", None
        predictions[source] = value
    if not predictions:
        return "no-matched-forecast", None
    epoch, hardware, workload, media, band = context
    return None, [
        ((family, workload, media, band, hardware, source, horizon),
         (end, start, epoch, observed["opened_cycle"], observed["closed_cycle"],
          decision_id, value, observed["utility_delta"]))
        for source, value in predictions.items()
    ]


def chronological_groups(rows, excluded):
    # Earliest finish keeps non-overlapping measurements; timestamps alone
    # can jump, so also enforce cycle order within the same daemon boot.
    windows = []
    last_end = 0
    ends_by_epoch = {}
    for row in sorted(rows):
        end, start, epoch, opened, closed, *_ = row
        # A shared endpoint is shared telemetry, not another independent row.
        if start <= last_end or opened <= ends_by_epoch.get(epoch, -1):
            excluded["overlap"] += 1
            continue
        windows.append(row)
        last_end = end
        ends_by_epoch[epoch] = closed
    if not windows:
        return [], []
    cut = windows[len(windows) * 2 // 3][1]
    return ([row for row in windows if row[0] < cut],
            [row for row in windows if row[1] >= cut])


def compare(train, holdout):
    correction = math.fsum(row[-1] - row[-2] for row in train) / len(train)
    correction = max(-MAX_CORRECTION, min(MAX_CORRECTION, correction))
    recorded, candidate, zero = [], [], []
    for *_, expected, actual in holdout:
        challenger = max(-1.0, min(1.0, expected + correction))
        recorded.append(abs(expected - actual))
        candidate.append(abs(challenger - actual))
        zero.append(abs(actual))
    return {
        "correction": correction,
        "recorded_mae": math.fsum(recorded) / len(holdout),
        "challenger_mae": math.fsum(candidate) / len(holdout),
        "zero_change_mae": math.fsum(zero) / len(holdout),
    }


def report(rows, read_measurement):
    result = {
        "schema_version": 1,
        "evidence": "descriptive-exact-horizon-forecast-calibration",
        "promotion_authority": False,
        "causal_effect_verified": False,
        "coverage": {"input_decisions": len(rows), "excluded": {}},
        "groups": [],
    }
    if len(rows) > MAX_ROWS:
        result["coverage"]["status"] = "input-over-limit"
        return result
    strata, excluded = defaultdict(list), Counter()
    for decision_id, raw in rows.items():
        reason, windows = example(raw, decision_id, read_measurement)
        if reason:
            excluded[reason] += 1
            continue
        for key, window in windows:
            strata[key].append(window)
    for key, windows in sorted(strata.items()):
        family, workload, media, pressure, hardware, producer, horizon = key
        train, holdout = chronological_groups(windows, excluded)
        comparison = (compare(train, holdout)
                      if len(train) >= MIN_TRAIN and len(holdout) >= MIN_HOLDOUT else None)
        result["groups"].append({
            "family": family, "workload": workload, "media": media, "pressure_band": pressure,
            "hardware": dict(p_cores=hardware[0], e_cores=hardware[1], ram_bytes=hardware[2]),
            "forecaster": producer, "horizon_cycles": horizon,
            "training_rows": len(train), "holdout_rows": len(holdout),
            "status": "scored-descriptive" if comparison else "insufficient-historical-coverage",
            "comparison": comparison,
        })
    result["coverage"]["status"] = "retained-checkpoint-only"
    result["coverage"]["excluded"] = dict(sorted(excluded.items()))
    return result

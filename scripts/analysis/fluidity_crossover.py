#!/usr/bin/env python3
"""Operator-controlled, read-only crossover: matched workload, independent AppKit probe."""
import argparse
import json
import math
import random
import secrets
import statistics
import subprocess
import sys
import time
from pathlib import Path


SCENARIOS = ("wake", "idle", "web", "build-browser", "call", "memory-pressure")


def ack(m, arm, now_ms):
    if (m.get("fluidity_trial_arm") != arm
            or not 0 <= now_ms - m.get("fluidity_trial_observed_ms", 0) <= 12_000
            or not m.get("daemon_epoch") or not m.get("fluidity_trial_arm_since_cycle")):
        raise ValueError("daemon has not freshly acknowledged " + arm)
    return m["daemon_epoch"], m["fluidity_trial_arm_since_cycle"]


def snapshot():
    return json.loads(subprocess.check_output(["apollo-optimizerctl", "metrics"], timeout=8))


def arms(pair):
    return ("normal", "sentinel-only") if pair % 2 == 0 else ("sentinel-only", "normal")


def allocate(pairs, seed):
    rng = random.Random(seed)
    orders = [arms(i) for i in range(pairs - pairs % 2)]
    if pairs % 2:
        orders.append(arms(rng.randrange(2)))
    rng.shuffle(orders)
    return orders


def number(v):
    return type(v) in (float, int) and math.isfinite(v) and v >= 0


def daemon_cpu():
    """Cumulative process CPU, not an instantaneous percentage sampled at arm boundaries."""
    try:
        pids = subprocess.check_output(["/usr/bin/pgrep", "-x", "apollo-optimizerd"], timeout=2,
                                       text=True).split()
        if len(pids) != 1 or not pids[0].isdigit():
            return None
        raw = subprocess.check_output(["/bin/ps", "-p", pids[0], "-o", "time="],
                                      timeout=2, text=True).strip()
        days, _, clock = raw.rpartition("-")
        elapsed = 0.0
        for field in clock.split(":"):
            elapsed = elapsed * 60 + float(field)
        return int(pids[0]), int(days or 0) * 86400 + elapsed
    except (OSError, ValueError, subprocess.SubprocessError):
        return None


def reactor_window(before, after, cpu0, cpu1):
    def delta(key):
        a, b = before.get(key), after.get(key)
        return b - a if type(a) is int and type(b) is int and 0 <= a <= b else None
    return {"cycles": delta("cycles"), "spawn_notifications": delta("reactor_events_spawn"),
            "spawn_wake_requests": delta("reactor_spawn_wake_requests"),
            "daemon_cpu_seconds": (cpu1[1] - cpu0[1] if cpu0 and cpu1 and
                                   cpu0[0] == cpu1[0] and cpu1[1] >= cpu0[1] else None)}


def wake_receipt(before, after, scenario):
    first, last = before.get("fluidity_wakes_total"), after.get("fluidity_wakes_total")
    wakes = int(scenario == "wake")
    if type(first) is not int or type(last) is not int or first < 0 or last - first != wakes:
        raise ValueError("missing or unexpected daemon wake count; discard trial")
    dispatch = after.get("wake_callback_to_tick_ms") if wakes else None
    completion = after.get("wake_callback_to_completed_tick_ms") if wakes else None
    if not number(dispatch):
        dispatch = None
    if dispatch is None or not number(completion) or completion < dispatch:
        completion = None
    return {
        "daemon_wake_callback_to_tick_ms": dispatch,
        "daemon_wake_callback_to_completed_tick_ms": completion,
    }


def measure(probe, seconds, scenario, arm, before):
    stamp = ack(before, arm, time.time() * 1000)
    cpu_before = daemon_cpu()
    raw = subprocess.check_output([str(probe), str(seconds), "wake" if scenario == "wake" else "awake"],
                                  timeout=seconds + (600 if scenario == "wake" else 20))
    cpu_after = daemon_cpu()
    obs = json.loads(raw)
    after = snapshot()
    if (ack(after, arm, time.time() * 1000) != stamp
            or after["fluidity_trial_observed_ms"] <= before["fluidity_trial_observed_ms"]):
        raise ValueError("arm, epoch or heartbeat changed unexpectedly; discard trial")
    if (type(obs.get("draws")) is not int or not seconds * 10 + 1 <= obs["draws"] <= 20_001
            or not number(obs.get("p99_draw_gap_ms")) or not number(obs.get("max_draw_gap_ms"))
            or not 0 < obs["p99_draw_gap_ms"] <= obs["max_draw_gap_ms"]):
        raise ValueError("no independent drawing measurement")
    if scenario == "wake" and not number(obs.get("wake_notice_to_draw_ms")):
        raise ValueError("wake not observed")
    obs.update(wake_receipt(before, after, scenario))
    obs["reactor_window"] = reactor_window(before, after, cpu_before, cpu_after)
    return obs


def verdict(trials, scenario):
    # Exploratory recommendation only: small, noisy or conflicting effects abstain.
    if len(trials) < 4:
        return "insufficient-pairs"
    for arm, other in (arms(0), arms(1)):
        def better(row):
            a, b = row[arm], row[other]
            return (b["p99_draw_gap_ms"] - a["p99_draw_gap_ms"] >= max(1.0, 0.10 * b["p99_draw_gap_ms"])
                    and a["max_draw_gap_ms"] <= b["max_draw_gap_ms"]
                    and (scenario != "wake" or a["wake_notice_to_draw_ms"] <= b["wake_notice_to_draw_ms"]))
        if all(better(row) for row in trials):
            return "repeat-to-confirm:" + arm
    return "inconclusive"


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--probe", required=True, type=Path)
    p.add_argument("--scenario", required=True, choices=SCENARIOS)
    p.add_argument("--pairs", type=int, choices=range(2, 11), default=4)
    p.add_argument("--seconds", type=int, choices=range(10, 121), default=30)
    p.add_argument("--seed", type=int, help="replay a previously recorded allocation")
    args = p.parse_args()
    seed = args.seed if args.seed is not None else secrets.randbits(64)
    order = allocate(args.pairs, seed)
    design = {"allocation_version": 1, "seed": seed, "arm_order": order, "seconds": args.seconds}
    print("Preassigned: " + json.dumps(design), file=sys.stderr, flush=True)
    trials, diffs = [], []
    epoch = None
    for pair, pair_order in enumerate(order):
        samples = {}
        for arm in pair_order:
            print(f"Pair {pair+1}, {arm}. Set arm, repeat identical workload and allow washout. "
                  + ("Sleep/wake manually once AFTER the probe opens. " if args.scenario == "wake" else "")
                  + "Press Enter when ready.", file=sys.stderr)
            input()
            m = snapshot()
            current_epoch, _ = ack(m, arm, time.time() * 1000)
            if epoch is not None and epoch != current_epoch:
                raise ValueError("daemon restarted between trials; repeat experiment")
            epoch = current_epoch
            initial = ack(m, arm, time.time() * 1000)
            time.sleep(15)
            m = snapshot()
            if ack(m, arm, time.time() * 1000) != initial:
                raise ValueError("arm changed during washout")
            samples[arm] = measure(args.probe.resolve(), args.seconds, args.scenario, arm, m)
        trials.append(samples)
        diffs.append(samples["normal"]["p99_draw_gap_ms"] - samples["sentinel-only"]["p99_draw_gap_ms"])
    print(json.dumps({"design": design, "scenario": args.scenario, "epoch": epoch, "trials": trials,
                      "median_paired_normal_minus_sentinel_p99_ms": statistics.median(diffs),
                      "verdict": verdict(trials, args.scenario),
                      "control": "sentinel-only-not-daemon-off",
                      "production_credit": False,
                      "meaning": "Negative favors normal for this probe; not a machine-wide verdict."}, indent=2))


if __name__ == "__main__":
    main()

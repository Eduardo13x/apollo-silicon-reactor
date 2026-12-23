#!/usr/bin/env python3
"""Reproducible episodes, so the learning loop can be observed rather than waited for.

Apollo only speculates when Continuity permits it, and Continuity correctly
suspends speculation while media is playing. On this machine media is playing
most of the time - 632 consecutive cycles blocked when this was written - so
the Lab sees roughly one eligible opportunity every four hours. That is the
guardrail working, not a defect, and it is also why the closed loop cannot be
demonstrated by waiting.

This runs bounded, repeatable episodes and records what Apollo did during each
one, in a form two runs can be compared with.

Scenarios here are observational or gently loaded. Nothing allocates until the
machine hurts: that is `apollo-stress-bench.py`, which has its own abort
guards, and this defers to it rather than reimplementing pressure.

    python3 scripts/analysis/scenario_runner.py --list
    python3 scripts/analysis/scenario_runner.py quiet-window --seconds 300
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import apollo_audit  # noqa: E402

OUT_DIR = Path.home() / ".apollo-audit" / "scenarios"

# Everything the episode record in the spec asks for that can be read without
# inventing it. Anything Apollo does not publish is absent rather than zero.
SAMPLED = [
    "daemon_epoch",
    "cycles",
    "memory_pressure",
    "p95_cycle_ms",
    "user_interaction_p95_ms",
    "gpu_active_residency",
    "ioreport_available",
    "swap_total_bytes",
    "ais_score",
    "continuity_state",
    "continuity_reason",
    "continuity_speculation_allowed",
    "user_media_playback_active",
    "markov_prewarm_blocker",
    "markov_resource_gate_detail",
    "canary_eligible_seen",
    "canary_sampled",
    "canary_intent",
    "canary_operator_intent",
    "canary_refused_no_intent",
    "microexperiment_phase",
    "microexperiment_shadow_would_open_total",
    "microexperiment_open_pairs",
    "microexperiment_opportunities_observed",
    "microexperiment_opportunities_allowed",
    "microexperiment_opportunities_deferred",
    "microexperiment_opportunities_vetoed",
    "microexperiment_opportunities_shadow_only",
    "boosts_applied",
    "boosts_applied_last_5m",
    "throttles_applied",
    "throttles_applied_last_5m",
    "preexec_filter_input",
    "preexec_filter_survivors",
    "preexec_recently_active_drops",
]


def sample() -> dict:
    """One observation, or an explicit record that none could be taken."""
    read = apollo_audit.runtime_metrics()
    if not read:
        return {"at": time.time(), "unreadable": read.error}
    return {
        "at": time.time(),
        "source": read.source.value if read.source else None,
        "metrics": {k: read.value.get(k) for k in SAMPLED if k in read.value},
    }


def scenario_quiet_window(args) -> dict:
    """Watch, and record whether a window where Apollo *may* speculate appears.

    The most informative scenario on this machine and the cheapest: it applies
    no load at all. If `continuity_speculation_allowed` never becomes true for
    the whole run, that is the finding - the loop is starved by a guardrail
    doing its job, and no amount of Lab tuning changes it.
    """
    samples = []
    deadline = time.time() + args.seconds
    permitted = 0
    while time.time() < deadline:
        s = sample()
        samples.append(s)
        if s.get("metrics", {}).get("continuity_speculation_allowed"):
            permitted += 1
        time.sleep(args.interval)
    return {
        "samples": samples,
        "derived": {
            "samples_taken": len(samples),
            "samples_with_speculation_allowed": permitted,
            "speculation_fraction": (permitted / len(samples)) if samples else None,
        },
    }


def scenario_cpu_sustained(args) -> dict:
    """A bounded, single-core arithmetic load. No allocation, no I/O.

    Enough to be a foreground workload Apollo can see, small enough that it
    cannot hurt: one core, and it stops on its own deadline.
    """
    import multiprocessing

    def burn(stop_at):
        x = 0
        while time.time() < stop_at:
            x = (x * 31 + 7) % 1_000_003
        return x

    samples = [sample()]
    stop_at = time.time() + args.seconds
    worker = multiprocessing.Process(target=burn, args=(stop_at,))
    worker.start()
    try:
        while time.time() < stop_at:
            samples.append(sample())
            time.sleep(args.interval)
    finally:
        worker.join(timeout=5)
        if worker.is_alive():
            worker.terminate()
    samples.append(sample())
    return {"samples": samples, "derived": {"samples_taken": len(samples)}}


def scenario_idle_burst(args) -> dict:
    """Alternating quiet and short bursts, which is what a real session is."""
    samples = []
    rounds = max(1, int(args.seconds // 60))
    for _ in range(rounds):
        quiet_until = time.time() + 40
        while time.time() < quiet_until:
            samples.append(sample())
            time.sleep(args.interval)
        burst = scenario_cpu_sustained(
            argparse.Namespace(seconds=20, interval=args.interval)
        )
        samples.extend(burst["samples"])
    return {"samples": samples, "derived": {"samples_taken": len(samples), "rounds": rounds}}


SCENARIOS = {
    "quiet-window": scenario_quiet_window,
    "cpu-sustained": scenario_cpu_sustained,
    "idle-burst": scenario_idle_burst,
}


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scenario", nargs="?", choices=sorted(SCENARIOS))
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--seconds", type=float, default=300.0)
    parser.add_argument("--interval", type=float, default=5.0)
    parser.add_argument("--seed", type=int, default=0, help="recorded for comparability")
    parser.add_argument("--out", type=Path, default=OUT_DIR)
    args = parser.parse_args(argv)

    if args.list or not args.scenario:
        for name, fn in sorted(SCENARIOS.items()):
            first = (fn.__doc__ or "").strip().splitlines()[0]
            print("  {:<16} {}".format(name, first))
        return 0

    started = time.time()
    before = sample()
    if "unreadable" in before:
        print("cannot measure: {}".format(before["unreadable"]), file=sys.stderr)
        return apollo_audit.EXIT_UNMEASURABLE

    body = SCENARIOS[args.scenario](args)
    after = sample()

    record = {
        "scenario_id": args.scenario,
        "episode_id": str(uuid.uuid4()),
        "config": {"seconds": args.seconds, "interval": args.interval, "seed": args.seed},
        "started_at": started,
        "ended_at": time.time(),
        "baseline": before,
        "final": after,
        **body,
        # Deliberately absent rather than guessed. A counterfactual needs a
        # paired run without the intervention; one run cannot produce one, and
        # writing `null` is the honest placeholder.
        "counterfactual": None,
        "credit": None,
    }

    args.out.mkdir(parents=True, exist_ok=True)
    path = args.out / "{}-{}.json".format(args.scenario, int(started))
    path.write_text(json.dumps(record, indent=2), encoding="utf-8")

    d = body["derived"]
    print("scenario : {}".format(args.scenario))
    print("episode  : {}".format(record["episode_id"]))
    for k, v in d.items():
        print("  {:<34} {}".format(k, v))
    print("record   : {}".format(path))
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Run or replay a bounded, non-root Metal presentation experiment."""

import argparse
from contextlib import ExitStack
import itertools
import json
import math
from pathlib import Path
import platform
import random
import secrets
import statistics
import subprocess
import sys
import tempfile

PAIRS = 12
FRAMES = 6
MIN_EFFECT_MS = 8.0
TIMER_MIN_EFFECT_MS = 0.5
TIMER_DELAY_NS = 8_000_000
QOS = {"control": "default", "treatment": "user-initiated"}

# A separate process keeps the offered CPU load outside the tested Mach task.
CONTENDER = """
import time
deadline = time.monotonic() + 40
while time.monotonic() < deadline:
    burst = time.monotonic() + 0.003
    while time.monotonic() < burst:
        pass
    time.sleep(0.007)
"""


def make_plan(seed):
    rng = random.Random(seed)
    return [
        ["treatment", "control"] if rng.getrandbits(1) else ["control", "treatment"]
        for _ in range(PAIRS)
    ]


def trace_summary(rows):
    windows = {}
    gpu_frames = 0
    keys = ("worker_started_at", "work_started_at", "work_finished_at",
            "encode_started_at", "submit_started_at")
    for row in rows:
        trace = row.get("native_timing")
        if not isinstance(trace, dict):
            return None
        clocks = [row["requested_at"], *(trace.get(k) for k in keys), row["presented_at"]]
        if any(type(v) not in (float, int) or not math.isfinite(v) for v in clocks):
            return None
        if clocks != sorted(clocks):
            return None
        request, worker, start, finish, encode, submit, presented = clocks
        wall_ms = (finish - start) * 1000
        cpu, priority, gpu = (trace.get(k) for k in ("thread_cpu_ms", "thread_priority", "gpu_ms"))
        if type(cpu) not in (float, int) or not 0 < cpu <= wall_ms + 0.1:
            return None
        if type(priority) is not int or not 0 <= priority <= 127:
            return None
        if gpu is not None and (
            type(gpu) not in (float, int) or not 0 < gpu <= row["latency_ms"]
        ):
            return None
        stages = {
            "enqueue_to_worker_ms": (worker - request) * 1000,
            "worker_setup_ms": (start - worker) * 1000,
            "work_wall_ms": wall_ms,
            "work_cpu_ms": cpu,
            "worker_to_main_ms": (encode - finish) * 1000,
            "main_encoding_ms": (submit - encode) * 1000,
            "submit_to_present_ms": (presented - submit) * 1000,
            "thread_priority": priority,
        }
        if gpu is not None:
            gpu_frames += 1
            stages["metal_gpu_ms"] = gpu
        window = windows.setdefault((row["pair"], row["arm"]), {})
        for stage, value in stages.items():
            window.setdefault(stage, []).append(value)
    summaries = {}
    for stage in next(iter(windows.values())):
        if stage == "metal_gpu_ms" and gpu_frames != len(rows):
            continue
        control = [statistics.median(windows[pair, "control"][stage]) for pair in range(PAIRS)]
        treatment = [statistics.median(windows[pair, "treatment"][stage]) for pair in range(PAIRS)]
        summaries[stage] = {
            "control_median": statistics.median(control),
            "treatment_median": statistics.median(treatment),
            "paired_control_minus_treatment": statistics.mean(c - t for c, t in zip(control, treatment)),
        }
    return {"gpu_frames": gpu_frames, "total_frames": len(rows), "stages": summaries}


def measured_experience_chains(rows):
    """Export cooperative per-frame intervals with their original local clock.

    The timing can describe this experiment's own Metal window. No offset to
    Apollo's daemon clock, kernel scheduler wait or third-party application is
    implied. CPU and GPU duration-only readings stay as auxiliary scalars.
    """
    result = []
    stage_names = (
        "dispatch-queue", "worker-elapsed", "worker-elapsed",
        "dispatch-queue", "main-thread", "presentation",
    )
    for row in rows:
        native = row["native_timing"]
        points = [
            row["requested_at"], native["worker_started_at"], native["work_started_at"],
            native["work_finished_at"], native["encode_started_at"],
            native["submit_started_at"], row["presented_at"],
        ]
        stages = []
        for index, kind in enumerate(stage_names):
            stages.append({
                "id": index + 1,
                "parent": index if index else None,
                "parent_link": "explicit-trace" if index else None,
                "kind": kind,
                "evidence": "direct",
                "started_ns": round(points[index] * 1e9),
                "finished_ns": round(points[index + 1] * 1e9),
            })
        result.append({
            "episode_id": row["id"],
            "source": "native-cooperative",
            "clock_domain": "core-animation-producer-local",
            "aligned_to_daemon": False,
            "pair": row["pair"], "arm": row["arm"], "frame": row["frame"],
            "stages": stages,
            "thread_cpu_ms": native["thread_cpu_ms"],
            "gpu_duration_ms_unplaced": native.get("gpu_ms"),
            "production_credit": False,
        })
    return result


def timer_windows(rows):
    windows = {}
    signed = {"control": [], "treatment": []}
    for row in rows:
        timing = row.get("native_timing")
        timer = timing.get("timer_wakeup") if isinstance(timing, dict) else None
        if not isinstance(timer, dict):
            return None
        armed, deadline, fired = (timer.get(k) for k in ("armed_ns", "deadline_ns", "fired_ns"))
        if any(type(tick) is not int or not 0 < tick < (1 << 64) for tick in (armed, deadline, fired)):
            return None
        if deadline - armed != TIMER_DELAY_NS or not 0 <= fired - armed <= row["latency_ms"] * 1e6:
            return None
        error = (fired - deadline) / 1e6
        signed[row["arm"]].append(error)
        windows.setdefault((row["pair"], row["arm"]), []).append(abs(error))
    medians = [
        {arm: statistics.median(windows[pair, arm]) for arm in QOS}
        for pair in range(PAIRS)
    ]
    return medians, {
        arm: {
            "signed_median_ms": statistics.median(values),
            "early_count": sum(v < 0 for v in values),
            "late_count": sum(v > 0 for v in values),
        }
        for arm, values in signed.items()
    }


def analyze(data):
    def reject(reason):
        return {"status": "unmeasurable", "reason": reason, "production_credit": False}

    if not isinstance(data, dict):
        return reject("invalid-record")
    seed, plan, rows = (data.get(k) for k in ("seed", "plan", "rows"))
    if type(seed) is not int or not 0 <= seed < (1 << 64) or plan != make_plan(seed):
        return reject("invalid-assignment")
    if data.get("complete") is not True or not isinstance(rows, list) or len(rows) != PAIRS * 2 * FRAMES:
        return reject(data.get("failure") or "incomplete-trial")
    actuator = data.get("actuator", "dispatch-qos")
    if actuator not in ("dispatch-qos", "apollo-mach-task-qos"):
        return reject("unknown-actuator")
    native = actuator == "apollo-mach-task-qos"
    receipts = data.get("arm_receipts")
    if native and (not isinstance(receipts, list) or len(receipts) != PAIRS * 2):
        return reject("missing-native-arm-closures")

    pairs = []
    index = 0
    previous_presented = 0.0
    for pair, order in enumerate(plan):
        windows, work = {}, {}
        for position, arm in enumerate(order):
            decision = pair * 2 + position + 1
            if native and receipts[decision - 1] != {
                "decision_id": decision, "pair": pair, "arm": arm,
                "before": 0, "enter": 0, "restore": 0,
            }:
                return reject(f"native-arm-unverified:{decision}")
            windows[arm], work[arm] = [], []
            for frame in range(FRAMES):
                row = rows[index]
                index += 1
                if not isinstance(row, dict) or any(
                    row.get(key) != value for key, value in
                    {"id": index, "pair": pair, "arm": arm, "frame": frame}.items()
                ):
                    return reject(f"receipt-mismatch:{index}")
                if row.get("failure") is not None:
                    return reject(f"failed-frame:{index}:{row['failure']}")
                if native and row.get("decision_id") != decision:
                    return reject(f"decision-link-mismatch:{index}")
                if row.get("actual_qos") != ("default" if native else QOS[arm]):
                    return reject(f"qos-readback-mismatch:{index}")
                latency, checksum = row.get("latency_ms"), row.get("checksum")
                request, presented = row.get("requested_at"), row.get("presented_at")
                if (
                    type(latency) not in (float, int) or not 0 < latency <= 1500
                    or type(request) not in (float, int) or type(presented) not in (float, int)
                    or not 0 < request
                    or not previous_presented <= request < presented
                    or not math.isclose((presented - request) * 1000, latency, abs_tol=0.001)
                ):
                    return reject(f"invalid-presentation:{index}")
                previous_presented = presented
                if type(checksum) is not int or not 0 <= checksum < (1 << 64):
                    return reject(f"invalid-work-checksum:{index}")
                windows[arm].append(latency)
                work[arm].append(checksum)
        if work["control"] != work["treatment"]:
            return reject(f"workload-mismatch:{pair}")
        pairs.append({arm: statistics.median(values) for arm, values in windows.items()})

    presentation_effect = statistics.mean(pair["control"] - pair["treatment"] for pair in pairs)
    presentation_p95 = {}
    for arm in QOS:
        frames = sorted(row["latency_ms"] for row in rows if row["arm"] == arm)
        presentation_p95[arm] = frames[math.ceil(len(frames) * 0.95) - 1]
    minimum_effect = MIN_EFFECT_MS
    primary = "request-to-metal-presented-time"
    timer_stats = None
    if data.get("timer_wakeup") is True:
        if not native or data.get("deep_trace") is not True:
            return reject("timer-requires-native-trace")
        timer = timer_windows(rows)
        if timer is None:
            return reject("timer-readback-missing-or-invalid")
        pairs, timer_stats = timer
        minimum_effect = TIMER_MIN_EFFECT_MS
        primary = "absolute-timer-deadline-error"
    differences = [pair["control"] - pair["treatment"] for pair in pairs]
    statistic = abs(math.fsum(differences))
    extreme = sum(
        abs(math.fsum(sign * delta for sign, delta in zip(signs, differences))) >= statistic - 1e-9
        for signs in itertools.product((-1, 1), repeat=PAIRS)
    )
    p = extreme / (2 ** PAIRS)
    effect = statistics.mean(differences)
    status = "inconclusive"
    if p <= 0.05 and abs(effect) >= minimum_effect:
        status = "benefit-candidate" if effect > 0 else "harm-candidate"
    result = {
        "status": status, "complete_pairs": PAIRS, "frames": len(rows),
        "evidence_scope": "isolated-local-presentation",
        "actuator": actuator, "verified_native_arm_closures": PAIRS * 2 if native else 0,
        "control_minus_treatment_ms": effect, "randomization_p": p,
        "primary_outcome": primary, "presentation_p95_ms": presentation_p95,
        "minimum_candidate_effect_ms": minimum_effect, "window_medians_ms": pairs,
        "production_credit": False,
    }
    if timer_stats is not None:
        result["timer_readback"] = timer_stats
        result["presentation_control_minus_treatment_ms"] = presentation_effect
    if data.get("deep_trace") is True:
        if not native:
            return reject("trace-requires-native-actuator")
        trace = trace_summary(rows)
        if trace is None:
            return reject("native-trace-missing-or-invalid")
        result["native_trace"] = trace
        result["measured_experience_chains"] = measured_experience_chains(rows)
    return result


def stop_contender(process):
    if process.poll() is None:
        process.terminate()
    try:
        process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def run(seed, apollo_actuator=None, deep_trace=False, contenders=0, timer_wakeup=False):
    plan = make_plan(seed)
    request = {"plan": plan, "frames": FRAMES, "deep_trace": deep_trace, "timer_wakeup": timer_wakeup}
    source = Path(__file__).with_name("presentation_trial.swift")
    with tempfile.TemporaryDirectory(prefix="apollo-presentation-") as folder:
        binary = Path(folder) / "presentation-trial"
        subprocess.run(["xcrun", "swiftc", "-O", str(source), "-o", str(binary)], check=True, timeout=120)
        try:
            with ExitStack() as children:
                for _ in range(contenders):
                    worker = subprocess.Popen([sys.executable, "-c", CONTENDER])
                    children.callback(stop_contender, worker)
                process = subprocess.run(
                    [str(binary)] + ([str(apollo_actuator)] if apollo_actuator else []),
                    input=json.dumps(request), text=True,
                    capture_output=True, timeout=40, check=False,
                )
            payload = json.loads(process.stdout) if process.returncode == 0 else {
                "complete": False, "rows": [], "failure": f"worker-exit:{process.returncode}",
            }
            if process.stderr:
                payload["worker_diagnostic"] = process.stderr[-2048:]
        except subprocess.TimeoutExpired:
            payload = {"complete": False, "rows": [], "failure": "worker-timeout"}
        except json.JSONDecodeError:
            payload = {"complete": False, "rows": [], "failure": "invalid-worker-output"}
    return {
        **payload, "schema": 1, "seed": seed, "plan": plan,
        "actuator": "apollo-mach-task-qos" if apollo_actuator else "dispatch-qos",
        "deep_trace": deep_trace, "timer_wakeup": timer_wakeup, "offered_cpu_load": {
            "processes": contenders, "busy_ms": 3, "sleep_ms": 7,
        },
        "measurement": "synthetic-request-to-metal-presented-time",
        "machine": platform.machine(), "macos": platform.mac_ver()[0],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group(required=True)
    modes.add_argument("--run", action="store_true", help="show a temporary Metal test window")
    modes.add_argument("--analyze", type=Path, help="replay saved JSON without opening a window")
    parser.add_argument("--out", type=Path, help="required destination for a live trial")
    parser.add_argument("--seed", type=int, help="reproducible assignment (default: OS randomness)")
    parser.add_argument("--apollo-actuator", type=Path, help="load the local presentation_qos example")
    parser.add_argument("--deep-trace", action="store_true", help="capture native timing per stage")
    parser.add_argument("--timer-wakeup", action="store_true", help="test one-shot timer deadlines")
    parser.add_argument("--contenders", type=int, default=0, choices=range(5),
                        help="offer bounded background CPU load in separate processes")
    args = parser.parse_args()
    if args.run:
        if platform.system() != "Darwin" or args.out is None:
            parser.error("--run requires macOS and --out")
        if args.out.exists():
            parser.error("--out must not overwrite an existing record")
        if args.seed is not None and not 0 <= args.seed < (1 << 64):
            parser.error("--seed must be an unsigned 64-bit integer")
        if args.apollo_actuator is not None and not args.apollo_actuator.is_file():
            parser.error("--apollo-actuator must be a local built library")
        if args.deep_trace and args.apollo_actuator is None:
            parser.error("--deep-trace requires --apollo-actuator")
        if args.contenders and not args.deep_trace:
            parser.error("--contenders requires --deep-trace")
        if args.timer_wakeup and not args.deep_trace:
            parser.error("--timer-wakeup requires --deep-trace")
        library = args.apollo_actuator.resolve() if args.apollo_actuator else None
        data = run(args.seed if args.seed is not None else secrets.randbits(64),
                   library, args.deep_trace, args.contenders, args.timer_wakeup)
        result = analyze(data)
        with args.out.open("x", encoding="utf-8") as out:
            json.dump({**data, "result": result}, out, indent=2, allow_nan=False)
    else:
        if args.apollo_actuator is not None or args.deep_trace or args.contenders or args.timer_wakeup:
            parser.error("actuator, trace and workload options require --run")
        with args.analyze.open(encoding="utf-8") as source:
            data = json.load(source)
        result = analyze(data)
    print(json.dumps({k: v for k, v in result.items() if k != "window_medians_ms"}, indent=2))
    return 2 if result["status"] == "unmeasurable" else 0


if __name__ == "__main__":
    raise SystemExit(main())

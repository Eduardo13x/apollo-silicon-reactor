#!/usr/bin/env python3
"""Measure one operator-driven wake; never suspend or reconfigure the machine."""
import argparse
import json
import os
import re
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path

from fluidity_crossover import number, wake_receipt


DAEMON = Path("/usr/local/libexec/apollo-optimizerd")
CTL = "/usr/local/bin/apollo-optimizerctl"
LOG = Path("/var/log/apollo-optimizer.out.log")
RECEIPT = re.compile(
    r"first active control cycle completed after wake daemon_epoch=(\d+) cycle_count=(\d+) "
    r"callback_to_completed_tick_ms=Some\((\d+)\)"
    r"(?: callback_to_cycle_start_ms=\S+)? tail_io_off_cycle=(true|false)"
)
ANSI = re.compile(r"\x1b\[[0-9;]*m")
PROFILE = re.compile(
    r"wake stage profile daemon_epoch=(\d+) cycle_count=(\d+) wall_cpu_us=(.+)$"
)
SPAN = re.compile(r"([a-z_]+):(\d+)/(na|\d+)")
START = re.compile(r"callback_to_cycle_start_ms=Some\((\d+)\)")
POWER_EVENT = re.compile(
    r"^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2} [+-]\d{4})\s+"
    r"(WakeTime|DarkWake|Wake)\s+(WakeTime: ([0-9.]+) sec|(?:DarkWake|Wake) from .*)"
)


def stage_profile(lines, epoch, cycle, elapsed):
    """A previous wake, clipped line or missing thread clock is not a zero."""
    rows, starts = [], []
    for line in lines:
        line = ANSI.sub("", line)
        match = PROFILE.search(line)
        if match and (int(match[1]), int(match[2])) == (epoch, cycle):
            rows.append(match[3])
        receipt = RECEIPT.search(line)
        if receipt and tuple(map(int, receipt.groups()[:3])) == (epoch, cycle, elapsed):
            start = START.search(line)
            if start:
                starts.append(int(start[1]))
    if not rows:
        return None
    if len(rows) != 1 or len(starts) != 1:
        raise ValueError("ambiguous wake stage profile")
    stages = {}
    for token in rows[0].split():
        span = SPAN.fullmatch(token)
        if not span or span[1] in stages or len(stages) >= 64:
            raise ValueError("invalid wake stage profile")
        wall = int(span[2])
        cpu = None if span[3] == "na" else int(span[3])
        # Includes scheduling delays and work on other threads. This is
        # not proof of a particular blocking syscall.
        stages[span[1]] = {
            "wall_us": wall, "thread_cpu_us": cpu,
            "off_thread_us": None if cpu is None else max(0, wall - cpu),
        }
    if not {"pre_drain", "thaw", "census", "dispatch", "cleanup"} <= stages.keys():
        raise ValueError("incomplete wake stage profile")
    active = {k: v["wall_us"] for k, v in stages.items() if not k.startswith("pre_")}
    total_us = sum(active.values())
    # Callback clocks truncate to ms and individual spans to us.
    if abs(total_us - (elapsed - starts[0]) * 1000) > 1000 + len(active):
        raise ValueError("wake spans do not reconcile with completion")
    census_us = sum(v for k, v in active.items() if k == "census" or k.startswith("census_"))
    return {"active_us": total_us, "slowest_active": max(active, key=active.get),
            "census_total_us": census_us,
            "stages": stages}


def latest_profile():
    with LOG.open("rb") as log:
        log.seek(max(0, os.fstat(log.fileno()).st_size - 1_048_576))
        lines = log.read(1_048_576).decode("utf-8", "replace").splitlines()
    for line in reversed(lines):
        match = RECEIPT.search(ANSI.sub("", line))
        if match:
            epoch, cycle, elapsed = map(int, match.groups()[:3])
            start = START.search(ANSI.sub("", line))
            return {"epoch": epoch, "cycle": cycle, "callback_to_completion_ms": elapsed,
                    "callback_to_start_ms": int(start[1]) if start else None,
                    "profile": stage_profile(lines, epoch, cycle, elapsed)}
    raise ValueError("no completed native wake in the last MiB of daemon log")


def select_receipt(lines, epoch, first_cycle, last_cycle, arm):
    matching = []
    for line in lines:
        match = RECEIPT.search(ANSI.sub("", line))
        if not match:
            continue
        source, cycle, elapsed = map(int, match.groups()[:3])
        if source == epoch and first_cycle < cycle <= last_cycle:
            matching.append((cycle, elapsed, match[4] == "true"))
    if len(matching) != 1 or matching[0][2] != (arm == "off-cycle"):
        raise ValueError("expected one new daemon wake receipt for the requested I/O arm")
    return matching[0][:2]


def select_full_wake(lines, from_epoch, to_epoch):
    wakes, intervals = [], []
    for line in lines:
        match = POWER_EVENT.match(line)
        if not match:
            continue
        at = datetime.strptime(match[1], "%Y-%m-%d %H:%M:%S %z").timestamp()
        if not from_epoch - 1 <= at <= to_epoch:
            continue
        if match[2] == "DarkWake":
            raise ValueError("dark wake present in observation window")
        if match[2] == "Wake":
            wakes.append(at)
        if match[2] == "WakeTime" and match[4] is not None:
            intervals.append((at, round(float(match[4]) * 1000)))
    if len(wakes) != 1 or len(intervals) != 1 or abs(wakes[0] - intervals[0][0]) > 2:
        raise ValueError("expected exactly one full wake with a kernel interval")
    return intervals[0][1]


def metrics():
    return json.loads(subprocess.check_output(["/usr/bin/sudo", "-n", CTL, "metrics"], timeout=8))


def binary_hash():
    return subprocess.check_output(["/usr/bin/shasum", "-a", "256", DAEMON],
                                   text=True, timeout=8).split()[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--last-profile", action="store_true",
                        help="read the last daemon wake only, no probe or sudo")
    parser.add_argument("--probe", type=Path)
    parser.add_argument("--arm", choices=("inline", "off-cycle"))
    parser.add_argument("--seconds", type=int, choices=range(5, 121), default=20)
    args = parser.parse_args()
    try:
        if args.last_profile:
            if args.probe or args.arm:
                parser.error("--last-profile is read-only and cannot start a trial")
            print(json.dumps(latest_profile(), indent=2))
            return
        if not args.probe or not args.arm:
            parser.error("a trial requires --probe and --arm")
        before = metrics()
        digest = binary_hash()
        with LOG.open(encoding="utf-8", errors="replace") as log:
            log.seek(0, 2)
            print("Wait for the AppKit probe to appear, then sleep and wake the Mac once.",
                  file=sys.stderr, flush=True)
            from_epoch = time.time()
            drawn = json.loads(subprocess.check_output(
                [str(args.probe.resolve()), str(args.seconds), "wake"], timeout=305,
            ))
            to_epoch = time.time()
            after = metrics()
            current, opened = LOG.stat(), os.fstat(log.fileno())
            if ((current.st_dev, current.st_ino) != (opened.st_dev, opened.st_ino)
                    or current.st_size < log.tell() or current.st_size - log.tell() > 4_194_304):
                raise ValueError("wake log truncated or observation window too large")
            lines = log.read(4_194_305).splitlines()
        if (not before["daemon_epoch"] or before["daemon_epoch"] != after["daemon_epoch"]
                or digest != binary_hash()):
            raise ValueError("daemon restarted or binary changed during wake")
        wake = wake_receipt(before, after, "wake")
        cycle, elapsed = select_receipt(lines, after["daemon_epoch"], before["cycles"],
                                        after["cycles"], args.arm)
        if wake["daemon_wake_callback_to_completed_tick_ms"] != elapsed:
            raise ValueError("daemon socket and wake journal disagree")
        draw_fields = ("wake_notice_to_draw_ms", "p99_draw_gap_ms", "max_draw_gap_ms")
        if (not all(number(drawn.get(k)) for k in draw_fields)
                or not 0 < drawn["p99_draw_gap_ms"] <= drawn["max_draw_gap_ms"]):
            raise ValueError("independent AppKit wake not measured")
        safety = {k: (before[k], after[k]) for k in ("failures", "reverts_failed")}
        if any(a != b for a, b in safety.values()):
            raise ValueError("safety counter changed during this wake")
        power_log = subprocess.check_output(["/usr/bin/pmset", "-g", "log"],
                                            text=True, errors="replace", timeout=20)
        kernel_ms = select_full_wake(power_log.splitlines(), from_epoch, to_epoch)
        print(json.dumps({
            "arm": args.arm, "daemon_sha256": digest, "epoch": after["daemon_epoch"],
            "cycle": cycle, "visible_appkit": drawn, "daemon": wake, "safety": safety,
            "kernel_wake_ms": kernel_ms,
            "profile": stage_profile(lines, after["daemon_epoch"], cycle, elapsed),
            "cycle_p95_ms": [before["p95_cycle_ms"], after["p95_cycle_ms"]],
        }, indent=2))
    except (ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Wake discarded: {error}\n")


if __name__ == "__main__":
    main()

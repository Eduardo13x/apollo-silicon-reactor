#!/usr/bin/env python3
"""Measure self-only Apollo QoS with bounded, real local workload processes."""

import argparse
from collections import Counter
from contextlib import contextmanager
import ctypes
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import itertools
import json
import math
from pathlib import Path
import signal
import statistics
import subprocess
import tempfile
import threading
import time

import presentation_trial


HERE = Path(__file__).resolve().parent
SCENARIOS = ("web", "build", "call", "memory")
PRESSURE_LIMIT = 0.53
MAX_SWAP_GROWTH = 64 * 1024**2
MEMORY_MIB = 192
MAX_WORK_SECONDS = 48
CTL = "/usr/local/bin/apollo-optimizerctl"
BROWSER = Path("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser")
PAYLOAD = bytes(range(256)) * 1024


def metrics():
    result = subprocess.run(["/usr/bin/sudo", "-n", CTL, "metrics"], check=True,
                            capture_output=True, text=True, timeout=4)
    raw = json.loads(result.stdout)
    keys = ("daemon_epoch", "memory_pressure", "swap_used_bytes", "failures",
            "thermal_state", "p95_cycle_ms", "continuity_state")
    return {key: raw.get(key) for key in keys}


def guard(baseline, latest):
    pressure = latest.get("memory_pressure")
    swap, old_swap = latest.get("swap_used_bytes"), baseline.get("swap_used_bytes")
    if (type(pressure) not in (int, float) or not math.isfinite(pressure)
            or not 0 <= pressure < PRESSURE_LIMIT):
        raise RuntimeError("memory-pressure-guard")
    if (type(swap) is not int or type(old_swap) is not int or swap < 0 or old_swap < 0
            or swap - old_swap > MAX_SWAP_GROWTH):
        raise RuntimeError("swap-growth-guard")
    if (not baseline.get("daemon_epoch") or latest.get("daemon_epoch") != baseline["daemon_epoch"]
            or type(latest.get("failures")) is not int or latest["failures"] != baseline["failures"]
            or str(latest.get("thermal_state")).lower() != "nominal"):
        raise RuntimeError("daemon-health-guard")


@contextmanager
def browser_fixture(scenario, path):
    counters = Counter()
    lock = threading.Lock()
    fixture = (HERE / "native_load_fixture.html").read_bytes()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path.startswith("/?scenario="):
                body, content = fixture, "text/html; charset=utf-8"
            elif self.path == "/payload":
                body, content = PAYLOAD, "application/octet-stream"
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", content)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            key = self.path.removeprefix("/")
            length = self.headers.get("Content-Length", "")
            if key not in ("frames", "transfers", "audio-packets", "error") or not (
                length.isascii() and length.isdigit() and 1 <= int(length) <= 9
            ):
                self.send_error(400)
                return
            body = self.rfile.read(int(length))
            if not body.isdigit():
                self.send_error(400)
                return
            with lock:
                counters[key] = max(counters[key], int(body))
            self.send_response(204)
            self.end_headers()

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as http:
        thread = threading.Thread(target=http.serve_forever, daemon=True)
        thread.start()
        try:
            argv = [str(BROWSER), "--headless=new", "--no-first-run", "--no-default-browser-check",
                    "--disable-background-networking", "--disable-component-update", "--disable-sync",
                    "--disable-extensions", "--disable-background-timer-throttling",
                    "--autoplay-policy=no-user-gesture-required", f"--user-data-dir={path}",
                    f"http://127.0.0.1:{http.server_port}/?scenario={scenario}"]

            def snapshot():
                with lock:
                    return dict(counters)

            yield argv, snapshot, ("frames", "transfers" if scenario == "web" else "audio-packets")
        finally:
            http.shutdown()
            thread.join()


def repeat_native_work(scenario, count_file):
    stop = time.monotonic() + MAX_WORK_SECONDS
    n = 0
    if scenario == "build":
        source = "\n".join(
            f"unsigned f{i}(unsigned v) {{ for (unsigned j=0; j<{i % 31 + 4}; ++j)"
            f" v=(v^{i}u)*1664525u+j; return v; }}" for i in range(500)
        ).encode()
    else:
        pages = bytearray(MEMORY_MIB * 1024**2)
    while time.monotonic() < stop:
        if scenario == "build":
            subprocess.run(["/usr/bin/clang", "-O2", "-x", "c", "-c", "-", "-o", "/dev/null"],
                           check=True, input=source, capture_output=True, timeout=10)
        else:
            for offset in range(0, len(pages), 16 * 1024):
                pages[offset] = (n + 1) % 256
            time.sleep(0.15)
        n += 1
        count_file.write_text(str(n), encoding="ascii")


def timer_probe(library, seed):
    verify = ctypes.CDLL(str(library)).apollo_presentation_qos
    verify.argtypes = [ctypes.c_int]
    verify.restype = ctypes.c_int
    rows = []
    for order in presentation_trial.make_plan(seed):
        readings = {}
        for arm in order:
            treatment = arm == "treatment"
            if verify(0) != 0:
                raise RuntimeError("qos-baseline-unverified")
            try:
                if treatment and verify(1) != 0:
                    raise RuntimeError("qos-apply-unverified")
                readings[arm] = []
                for _ in range(10):
                    start = time.monotonic_ns()
                    time.sleep(0.012)
                    readings[arm].append((time.monotonic_ns() - start - 12_000_000) / 1e6)
                if verify(3 if treatment else 0) != 0:
                    raise RuntimeError("qos-window-unverified")
            finally:
                if verify(2 if treatment else 0) != 0:
                    raise RuntimeError("qos-restore-unverified")
        rows.append(readings)
    return rows


def timer_result(rows):
    differences = [statistics.median(row["control"]) - statistics.median(row["treatment"])
                   for row in rows]
    effect = statistics.mean(differences)
    observed = abs(math.fsum(differences))
    extreme = sum(abs(math.fsum(a * b for a, b in zip(signs, differences))) >= observed - 1e-9
                  for signs in itertools.product((-1, 1), repeat=len(rows)))
    p = extreme / 2 ** len(rows)
    tail = {}
    for arm in ("control", "treatment"):
        values = sorted(value for row in rows for value in row[arm])
        tail[arm] = values[math.ceil(len(values) * 0.95) - 1]
    status = "inconclusive"
    if abs(effect) >= 0.5 and p <= 0.0125:
        status = "benefit-candidate" if effect > 0 else "harm-candidate"
    return {"status": status, "complete_pairs": len(rows), "timer_p95_ms": tail,
            "verified_native_arm_closures": 2 * len(rows), "control_minus_treatment_ms": effect,
            "randomization_p": p, "primary_outcome": "headless-timer-lateness",
            "production_credit": False}


@contextmanager
def isolated_process(argv):
    with subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL, start_new_session=True) as proc:
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()


@contextmanager
def workload(scenario, path):
    if scenario in ("web", "call"):
        with browser_fixture(scenario, path) as (argv, snapshot, fields):
            with isolated_process(argv) as proc:
                yield proc, snapshot, fields
    else:
        import sys
        counter = path / "progress"
        path.mkdir()

        def snapshot():
            try:
                value = counter.read_text(encoding="ascii")
                return {"iterations": int(value)} if value.isdigit() else {}
            except FileNotFoundError:
                return {}

        argv = [sys.executable, str(Path(__file__).resolve()), "--worker", scenario, str(counter)]
        with isolated_process(argv) as proc:
            yield proc, snapshot, ("iterations",)


def run(scenario, scratch, binary, library, seed, health):
    import sys
    health.append(metrics())
    guard(health[0], health[0])
    plan = presentation_trial.make_plan(seed)
    request = json.dumps({"plan": plan, "frames": presentation_trial.FRAMES, "deep_trace": False})
    with workload(scenario, scratch / scenario) as (proc, progress, fields):
        deadline = time.monotonic() + 20
        while True:
            before = progress()
            if before.get("error") or proc.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError("workload-not-established")
            if all(before.get(key, 0) >= 2 for key in fields):
                break
            health.append(metrics())
            guard(health[0], health[-1])
            time.sleep(0.15)
        argv = ([str(binary), str(library)] if binary else
                [sys.executable, str(Path(__file__).resolve()), "--timer", str(library), str(seed)])
        with subprocess.Popen(argv, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as probe:
            pending_input = request if binary else None
            end = time.monotonic() + 32
            try:
                while time.monotonic() < end:
                    try:
                        out, err = probe.communicate(input=pending_input, timeout=1.5)
                        break
                    except subprocess.TimeoutExpired:
                        pending_input = None
                        health.append(metrics())
                        guard(health[0], health[-1])
                        if proc.poll() is not None or progress().get("error"):
                            raise RuntimeError("workload-ended")
                else:
                    raise RuntimeError("probe-deadline")
            finally:
                if probe.poll() is None:
                    probe.kill()
                    probe.communicate()
            if probe.returncode != 0:
                raise RuntimeError("probe-exit:" + str(probe.returncode) + ":" + err[-240:])
        after = progress()
        health.append(metrics())
        guard(health[0], health[-1])
        if after.get("error") or proc.poll() is not None or not all(
            after.get(key, 0) > before[key] for key in fields
        ):
            raise RuntimeError("workload-progress-unverified")
    native = json.loads(out)
    raw = {"seed": seed, "plan": plan, "actuator": "apollo-mach-task-qos"}
    if binary:
        raw.update(native)
        result = presentation_trial.analyze(raw)
    else:
        raw["timer_readings"] = native
        result = timer_result(native)
    return {"raw": raw, "result": result,
            "workload": {"before": before, "after": after,
                         "private_mib": MEMORY_MIB if scenario == "memory" else None},
            "guard_samples": health}


def main():
    import sys
    if len(sys.argv) == 4 and sys.argv[1] == "--worker" and sys.argv[2] in ("build", "memory"):
        repeat_native_work(sys.argv[2], Path(sys.argv[3]))
        return
    if len(sys.argv) == 4 and sys.argv[1] == "--timer":
        print(json.dumps(timer_probe(Path(sys.argv[2]), int(sys.argv[3])), allow_nan=False))
        return
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--out", type=Path, required=True)
    cli.add_argument("--library", type=Path, required=True)
    cli.add_argument("--scenario", choices=SCENARIOS, action="append")
    cli.add_argument("--seed", type=int, default=20261213)
    cli.add_argument("--headless", action="store_true", help="measure timer lateness, not visible frames")
    args = cli.parse_args()
    if args.out.exists() or not args.library.is_file() or not 0 <= args.seed < 2**64 - 4:
        cli.error("provide a new output file, built library and unsigned seed")
    selected = args.scenario or SCENARIOS
    if len(set(selected)) != len(selected):
        cli.error("each scenario can run once per record")
    with tempfile.TemporaryDirectory(prefix="apollo-load-matrix-") as folder:
        scratch = Path(folder)
        binary = None if args.headless else scratch / "presentation"
        if binary:
            subprocess.run(["xcrun", "swiftc", "-O", str(HERE / "presentation_trial.swift"),
                            "-o", str(binary)], check=True, timeout=120)
        results = {}
        for scenario in selected:
            print("running", scenario, flush=True)
            health = []
            try:
                results[scenario] = run(scenario, scratch, binary, args.library.resolve(),
                                        args.seed + SCENARIOS.index(scenario), health)
            except (RuntimeError, ValueError, OSError, subprocess.SubprocessError) as failure:
                results[scenario] = {"result": {"status": "unmeasurable", "reason": str(failure)},
                                     "guard_samples": health}
            print(json.dumps({scenario: results[scenario]["result"]}), flush=True)
    with args.out.open("x", encoding="utf-8") as out:
        json.dump({"production_credit": False, "results": results}, out, indent=2, allow_nan=False)


if __name__ == "__main__":
    main()

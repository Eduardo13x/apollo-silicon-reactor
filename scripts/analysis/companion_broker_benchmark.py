#!/usr/bin/env python3
"""Read-only local benchmark of a disposable user broker, no root/production mutation.

This tests user IPC cost, not computer responsiveness, energy, or causal uplift.
"""

import json
import os
from pathlib import Path
import socket
import statistics
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[2]
BINARY = ROOT / "target/apollo-adaptive-multicore/debug/apollo-companiond"
SAMPLES = 128


def read_line(sock):
    data = bytearray()
    while len(data) <= 32768:
        byte = sock.recv(1)
        if not byte:
            raise RuntimeError("broken broker reply")
        if byte == b"\n":
            return json.loads(data)
        data.extend(byte)
    raise RuntimeError("oversized broker reply")


def query(path, index):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.settimeout(2.5)
        conn.connect(str(path))
        hello_id = 2000 + 2 * index
        first = dict(
            schema_version=1, request_id=hello_id, session=0, command={"type": "hello"}
        )
        conn.sendall((json.dumps(first) + "\n").encode())
        hello = read_line(conn)
        if not hello.get("ok"):
            raise RuntimeError("hello denied")
        command = dict(
            schema_version=1,
            request_id=hello_id + 1,
            session=hello["result"]["session"],
            command={"type": "health"},
        )
        conn.sendall((json.dumps(command) + "\n").encode())
        reply = read_line(conn)
        if not reply.get("ok") or reply["result"]["status"] != "ready":
            raise RuntimeError("health denied")


def run():
    if not BINARY.is_file():
        raise RuntimeError(f"first build broker: {BINARY}")
    with tempfile.TemporaryDirectory(prefix="ab-", dir="/private/tmp") as home:
        os.chmod(home, 0o700)
        env = os.environ.copy()
        env["HOME"] = home
        path = Path(home) / "Library/Application Support/Apollo/companion-v1.sock"
        server = subprocess.Popen(
            [str(BINARY), "--dev-unverified-peer", "--max-connections", str(SAMPLES + 2)],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            until = time.monotonic() + 5
            while time.monotonic() < until:
                if server.poll() is not None:
                    raise RuntimeError("broker exited before benchmark")
                if path.exists():
                    try:
                        query(path, 1000)
                        break
                    except (OSError, RuntimeError):
                        pass
                time.sleep(0.01)
            else:
                raise RuntimeError("broker socket unavailable")

            times = []
            for n in range(SAMPLES):
                start = time.perf_counter()
                query(path, n)
                times.append((time.perf_counter() - start) * 1000)
            times.sort()
            p50 = times[int((len(times) - 1) * 0.50)]
            p95 = times[int((len(times) - 1) * 0.95)]
            p99 = times[int((len(times) - 1) * 0.99)]
            output = subprocess.run(
                ["ps", "-o", "rss=", "-p", str(server.pid)],
                capture_output=True,
                text=True,
            )
            rss_kib = output.stdout.strip() if output.returncode == 0 else "unavailable"
            print(f"DEBUG USER-IPC BENCHMARK PASS samples={len(times)}")
            print(f"roundtrip_ms p50={p50:.3f} p95={p95:.3f} p99={p99:.3f}")
            print(f"process_rss_KiB={rss_kib} mean_ms={statistics.mean(times):.3f}")
            print("Scope: local synthetic health requests only; energy and human benefit unmeasured")
        finally:
            server.terminate()
            try:
                server.communicate(timeout=3)
            except subprocess.TimeoutExpired:
                server.kill()
                server.communicate(timeout=3)


if __name__ == "__main__":
    run()

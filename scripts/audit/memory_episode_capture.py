#!/usr/bin/env python3
"""Capture one memory-demand episode as Apollo sees it, next to what the
kernel actually reports.

No root. Reads Apollo over its socket via apollo-optimizerctl, and the kernel
via vm_stat / sysctl. Writes JSONL and prints a live line.

    python3 ~/.apollo-audit/memory-episode-capture.py --label emulator
    (run your Android emulator / build, then Ctrl-C)
"""
import argparse, json, os, subprocess, sys, threading, time
import sys as _sys
from pathlib import Path as _P

_sys.path.insert(0, str(_P(__file__).resolve().parents[1]))
import apollo_audit
from datetime import datetime, timezone

CTL = "apollo-optimizerctl"

# Apollo-side fields worth keeping. Missing keys record as None rather than
# vanishing, so a field that disappears is visible in the capture.
FIELDS = [
    "cycles", "memory_pressure", "last_pressure_score", "si_pressure_smooth",
    "si_pressure_velocity", "compressed_memory_ratio", "swap_used_bytes",
    "swap_total_bytes", "swap_delta_bps", "swap_trend",
    "refault_delta_per_sec", "refault_peak_per_sec", "thrashing_score",
    "stall_fraction", "cycles_high_pressure", "fluidity_score",
    "fluidity_degraded", "fluidity_predicted_3s", "windowserver_cpu_pct",
    "adaptive_stutter_regime", "adaptive_stutter_risk", "adaptive_stutter_score",
    # campaign 2026-08-23
    "memory_regime", "memory_regime_score", "memory_regime_sustained",
    "vm_work_saturation", "refault_fraction_per_sec",
    # scheduler-side: the rival hypothesis
    "cpu_max_busy", "cpu_mean_busy", "cpu_pegged_fraction", "system_cpu_percent",
    "scheduler_jitter_p95_ms", "perceptual_latency_score", "p95_cycle_ms",
    "overflow_workload_mode", "windowserver_cpu_pct", "foreground_app",
    # 2026-09-05: the three that decide whether Apollo is allowed to work.
    # An idle dashboard showed continuity=protected (1 worker, 20ms reason
    # budget) with the predictor, the Lab and Markov prewarm all reporting
    # "block continuity-protected", 12k purges blocked, and the reflex broker
    # newly out of Shadow. None of that is interpretable without load.
    "continuity_state", "continuity_reason", "continuity_persistence_allowed",
    "continuity_max_workers", "continuity_reason_budget_ms",
    "continuity_purges_blocked_total", "continuity_purge_authority",
    "reflex_phase", "reflex_valid_cycles", "reflex_blocker",
    # 2026-09-06: attribution, computed by the daemon at the moment it was
    # true. Two episode classes with almost no shared signal were being pooled.
    "stutter_class",
    "overflow_workload_mode", "overflow_threshold_offset_pp", "rl_threshold_current",
    "si_p_oom_30s", "survival_mode_activations", "throttle_level",
    # relief-gate skip counters: the whole point is which one blocks
    "maintenance_purge_total", "maintenance_purge_skipped_pressure_low_total",
    "maintenance_purge_skipped_pressure_survival_total",
    "maintenance_purge_skipped_rising_edge_total",
    "maintenance_purge_skipped_swap_floor_total",
    "maintenance_purge_skipped_growing_total",
    "maintenance_purge_skipped_build_mode_total",
    "maintenance_purge_skipped_rate_limit_total",
    "maintenance_purge_skipped_bus_saturated_total",
    "maintenance_purge_skipped_idle_total",
    "apollo_overhead_page_reclaim_skips_total",
    # actuation: did anything actually happen
    "actions_pushed_freeze_total", "actions_pushed_throttle_total",
    "actions_pushed_set_memorystatus_total", "paging_hints_applied",
    "freezes_applied", "throttles_applied", "unfreezes_applied",
    "throttle_below_resource_floor_total", "user_presence_suppressions_total",
]

VM_KEYS = {
    "Pages free": "free", "Pages active": "active", "Pages inactive": "inactive",
    "Pages speculative": "speculative", "Pages wired down": "wired",
    "Pages purgeable": "purgeable", "Pages stored in compressor": "comp_stored",
    "Pages occupied by compressor": "comp_occupied", "Decompressions": "decompressions",
    "Compressions": "compressions", "Pageins": "pageins", "Pageouts": "pageouts",
    "Swapins": "swapins", "Swapouts": "swapouts", "Pages reactivated": "reactivated",
}


def sh(cmd):
    """Command output, or "" with the reason on stderr.

    Returning "" for every failure made a tool that could not run `vm_stat`
    produce the same empty episode as a machine under no memory demand. The
    empty string stays, because callers parse it, but the failure is now
    visible instead of being folded into the data.
    """
    result = apollo_audit.run_command(cmd, timeout=8)
    if not result:
        print("  ! {}".format(result.error), file=_sys.stderr)
        return ""
    return result.value


def vm_stat():
    out, d = sh(["vm_stat"]), {}
    for line in out.splitlines():
        if ":" not in line:
            continue
        k, v = line.split(":", 1)
        key = VM_KEYS.get(k.strip().rstrip("."))
        if key:
            try:
                d[key] = int(v.strip().rstrip("."))
            except ValueError:
                pass
    return d


def swapusage():
    out = sh(["sysctl", "-n", "vm.swapusage"])
    d = {}
    for tok, name in (("total =", "total"), ("used =", "used"), ("free =", "free")):
        if tok in out:
            try:
                d[name + "_mb"] = float(out.split(tok, 1)[1].split("M", 1)[0].strip())
            except (IndexError, ValueError):
                # The token was present but the number was not where it should
                # be; leaving the key absent is correct, swallowing a wider
                # class of error is not.
                pass
    return d


def apollo():
    out = sh([CTL, "metrics"])
    try:
        m = json.loads(out)
    except Exception:
        return None
    return {k: m.get(k) for k in FIELDS}


def top_rss(n=8):
    out = sh(["ps", "-Ao", "rss=,comm="])
    rows = []
    for line in out.splitlines():
        line = line.strip()
        if not line:
            continue
        rss, _, comm = line.partition(" ")
        try:
            rows.append((int(rss) // 1024, os.path.basename(comm.strip())))
        except ValueError:
            pass
    rows.sort(reverse=True)
    return [{"mb": mb, "name": nm} for mb, nm in rows[:n]]


# The human label. Telemetry says what the machine did; only the person at the
# keyboard can say when it felt wrong — and Apollo's own fluidity score cannot
# stand in for that, since reading 0.995 through a stutter is the defect under
# investigation.
_marks = []


def _mark_reader():
    while True:
        line = sys.stdin.readline()
        if not line:
            return
        _marks.append({
            "at": datetime.now(timezone.utc).isoformat(),
            "note": line.strip(),
        })
        print("   >>> marcado <<<")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--label", default="episode")
    ap.add_argument("--interval", type=float, default=1.0)
    ap.add_argument("--out", default=None)
    ap.add_argument("--samples", type=int, default=0,
                    help="stop after N samples (0 = until Ctrl-C)")
    a = ap.parse_args()

    stamp = datetime.now().strftime("%Y%m%d-%H%M%S")
    path = a.out or os.path.expanduser(
        f"~/.apollo-audit/memory-episode-{a.label}-{stamp}.jsonl")

    if apollo() is None:
        print(f"cannot read Apollo via `{CTL} metrics` — is the daemon running?",
              file=sys.stderr)
        return 2

    threading.Thread(target=_mark_reader, daemon=True).start()
    print(f"capturing -> {path}")
    print("ENTER = marcar 'lo sentí ahora' (puedes escribir una nota antes)")
    print("Ctrl-C = terminar\n")
    print(f"{'time':>8} | {'MEMORY':^33} | {'SCHEDULER':^21} | {'APOLLO':^6} | {'CONTINUITY / REFLEX':^45}")
    print(f"{'':>8} | {'press':>6} {'comp%':>6} {'refault/s':>10} {'swapMB':>7} "
          f"| {'stall':>6} {'cpumax':>6} {'wsCPU':>6} | {'fluid':>6} {'gate':>9}")
    prev, n = None, 0
    try:
        with open(path, "w") as fh:
            while True:
                t = time.time()
                rec = {
                    "ts": datetime.now(timezone.utc).isoformat(),
                    "mono": t,
                    "apollo": apollo(),
                    "vm_stat": vm_stat(),
                    "swap": swapusage(),
                    "top_rss": top_rss(),
                    "marks": [_marks.pop(0) for _ in range(len(_marks))],
                }
                # kernel-side derivative Apollo does not expose per-cycle
                if prev:
                    dt = max(t - prev["mono"], 1e-3)
                    pv, cv = prev["vm_stat"], rec["vm_stat"]
                    rec["kernel_rates_per_sec"] = {
                        k: (cv.get(k, 0) - pv.get(k, 0)) / dt
                        for k in ("decompressions", "compressions", "pageins",
                                  "pageouts", "swapins", "swapouts", "reactivated")
                        if k in cv and k in pv
                    }
                fh.write(json.dumps(rec) + "\n")
                fh.flush()
                prev, n = rec, n + 1

                m = rec["apollo"] or {}
                kr = rec.get("kernel_rates_per_sec", {})
                skip = "-"
                for k in FIELDS:
                    if k.startswith("maintenance_purge_skipped_") and m.get(k):
                        skip = k[len("maintenance_purge_skipped_"):-len("_total")]
                acts = sum(int(m.get(k) or 0) for k in
                           ("freezes_applied", "throttles_applied",
                            "paging_hints_applied", "maintenance_purge_total"))
                refault = (kr.get("decompressions", 0) + kr.get("pageins", 0)
                           + kr.get("swapins", 0))
                print(f"{datetime.now().strftime('%H:%M:%S'):>8} | "
                      f"{(m.get('memory_pressure') or 0):>6.3f} "
                      f"{(m.get('compressed_memory_ratio') or 0)*100:>6.2f} "
                      f"{refault:>10.0f} "
                      f"{(rec['swap'].get('used_mb') or 0):>7.0f} | "
                      f"{(m.get('stall_fraction') or 0):>6.3f} "
                      f"{(m.get('cpu_max_busy') or 0):>6.3f} "
                      f"{(m.get('windowserver_cpu_pct') or 0):>6.1f} | "
                      f"{(m.get('fluidity_score') or 0):>6.3f} | "
                      f"{str(m.get('continuity_state') or '-')[:9]:>9} "
                      f"{str(m.get('continuity_reason') or '-')[:14]:>14} "
                      f"{(m.get('continuity_max_workers') or 0):>2} "
                      f"{(m.get('continuity_purges_blocked_total') or 0):>7} "
                      f"{str(m.get('reflex_phase') or '-')[:7]:>7} "
                      f"{str(m.get('stutter_class') or '-')[:15]:>15} "
                      f"{skip[:9]:>9}")
                if a.samples and n >= a.samples:
                    break
                time.sleep(max(a.interval - (time.time() - t), 0))
    except KeyboardInterrupt:
        print(f"\n{n} samples -> {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

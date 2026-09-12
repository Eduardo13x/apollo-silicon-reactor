#!/usr/bin/env python3
"""Fase 1: el cableado dormido recibe oportunidades y no emite actuaciones.

Sin root. python3 ~/.apollo-audit/canary-dormant-check.py [muestras] [gap_s]
"""
import json, os, subprocess, sys, time, io, datetime

CTL = "/usr/local/bin/apollo-optimizerctl"
OUT = os.path.expanduser("~/.apollo-audit/canary-dormant-check.txt")
N = int(sys.argv[1]) if len(sys.argv) > 1 else 8
GAP = int(sys.argv[2]) if len(sys.argv) > 2 else 30

KEYS = ["cycles", "canary_enabled", "canary_eligible_seen", "canary_sampled",
        "canary_refused_disabled", "canary_treatment_issued", "canary_control_issued",
        "canary_control_honoured", "canary_open_experiments", "canary_pairs_completed",
        "canary_pairs_censored", "canary_treatment_confounded", "canary_control_confounded",
        "canary_treatment_incomplete", "canary_control_incomplete",
        "microexperiment_causal_pairs_consumed", "microexperiment_rollout_progress",
        "microexperiment_lab_pairs_seen", "microexperiment_pair_gold_total",
        "p95_cycle_ms", "memory_pressure", "failures",
        "decision_ledger_unattributed_applied_total", "markov_prewarm_applied"]

buf = io.StringIO()
def say(*a):
    print(*a); print(*a, file=buf)

def sample():
    r = subprocess.run([CTL, "metrics"], capture_output=True, text=True)
    if r.returncode != 0: return None
    try: d = json.loads(r.stdout)
    except Exception: return None
    m = d.get("metrics", d)
    return {k: m.get(k) for k in KEYS}

say("=" * 66)
say("FASE 1 — cableado dormido: recibe oportunidades, no actua")
say(datetime.datetime.now().isoformat(timespec="seconds"))
say("=" * 66)

rows = []
for i in range(N):
    r = sample()
    if r: rows.append(r)
    if i < N - 1: time.sleep(GAP)

if not rows:
    say("!! el daemon no respondio"); open(OUT, "w").write(buf.getvalue()); sys.exit(1)

first, last = rows[0], rows[-1]
def d(k):
    a, b = first.get(k), last.get(k)
    return b - a if isinstance(a, (int, float)) and isinstance(b, (int, float)) else None

def check(label, ok, detail):
    tag = "ok " if ok is True else ("REVISAR" if ok is False else "s/dato")
    say(f"  [{tag}] {label:44} {detail}")

say(f"\nciclos {first['cycles']} -> {last['cycles']}  (delta {d('cycles')})")
say(f"canary_enabled = {last.get('canary_enabled')}\n")

missing = [k for k in KEYS if last.get(k) is None]
check("binario nuevo (campos presentes)", not missing, missing or "todos")
check("canary apagado", last.get("canary_enabled") is False, str(last.get("canary_enabled")))

el = d("canary_eligible_seen")
if el is None or el == 0:
    check("recibe oportunidades", None, "ninguna oportunidad en la ventana")
else:
    check("recibe oportunidades", True, f"delta={el}  (el cableado esta vivo)")

ref = d("canary_refused_disabled")
check("y las rechaza por estar apagado", (el or 0) == (ref or 0), f"elegibles={el} rechazadas={ref}")

for k in ("canary_sampled", "canary_treatment_issued", "canary_control_issued",
          "canary_open_experiments", "canary_pairs_completed"):
    check(f"{k} en cero", (last.get(k) or 0) == 0, str(last.get(k)))

check("gate quieto", (d("microexperiment_rollout_progress") or 0) == 0,
      f"delta={d('microexperiment_rollout_progress')} total={last.get('microexperiment_rollout_progress')}")
check("Gold/huerfanos/fallos limpios",
      (d("microexperiment_pair_gold_total") or 0) == 0
      and (last.get("failures") or 0) == 0
      and (last.get("decision_ledger_unattributed_applied_total") or 0) == 0,
      f"gold_delta={d('microexperiment_pair_gold_total')} failures={last.get('failures')} "
      f"huerfanos={last.get('decision_ledger_unattributed_applied_total')}")

p95 = [r.get("p95_cycle_ms") for r in rows if isinstance(r.get("p95_cycle_ms"), (int, float))]
if p95:
    ps = sorted(p95)
    say(f"\n  p95 mediana={ps[len(ps)//2]:.1f} (baseline 37.0)  pressure={last.get('memory_pressure'):.3f}")

say("\nSi todo sale ok:  sudo apollo-optimizerctl canary on")
open(OUT, "w").write(buf.getvalue())
print(f"\n--> {OUT}")

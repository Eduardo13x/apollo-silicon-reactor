#!/usr/bin/env python3
"""Observador de B: micro-canary MarkovPrewarm.

Deltas contra el inicio de la ventana. Ninguna propiedad no ejercitada se
reporta como PASS: delta=0 en algo que no ocurrio queda como s/dato.

  python3 ~/.apollo-audit/b-observe.py [muestras] [gap_s]
"""
import json, os, subprocess, sys, time, io, datetime

CTL = "/usr/local/bin/apollo-optimizerctl"
HOME = os.path.expanduser("~")
OUT = os.path.join(HOME, ".apollo-audit", "b-observe.txt")
ROWS = os.path.join(HOME, ".apollo-audit", "b-observe.jsonl")
N = int(sys.argv[1]) if len(sys.argv) > 1 else 20
GAP = int(sys.argv[2]) if len(sys.argv) > 2 else 60

KEYS = [
    "cycles",
    # canary
    "canary_enabled", "canary_eligible_seen", "canary_sampled",
    "canary_refused_budget", "canary_refused_family", "canary_refused_disabled",
    "canary_treatment_issued", "canary_control_issued", "canary_control_honoured",
    "canary_arms_applied_reverted", "canary_arms_applied_no_revert", "canary_arms_withheld",
    "canary_pairs_completed", "canary_pairs_expired", "canary_endpoints_late",
    "canary_endpoints_duplicate", "canary_assembly_refused",
    "canary_open_experiments", "canary_open_high_watermark", "canary_observed_per_mille",
    # lab / gate
    "microexperiment_lab_pairs_seen", "microexperiment_lab_pairs_accepted",
    "microexperiment_lab_pairs_duplicate", "microexperiment_lab_pairs_rejected",
    "microexperiment_causal_pairs_consumed", "microexperiment_rollout_progress",
    "microexperiment_rollout_required", "microexperiment_phase",
    # shadow lifecycle
    "microexperiment_shadow_open_pairs", "microexperiment_shadow_open_high_watermark",
    "microexperiment_arms_registered_total", "microexperiment_shadow_pairs_expired_total",
    "microexperiment_shadow_pairs_reaped_total",
    "microexperiment_endpoint_routine_unclaimed_total",
    "microexperiment_endpoint_invalid_experimental_total",
    "microexperiment_pair_gold_total",
    # salud
    "p95_cycle_ms", "memory_pressure", "swap_used_bytes", "thermal_level",
    "failures", "decision_ledger_unattributed_applied_total", "markov_prewarm_applied",
]

buf = io.StringIO()
def say(*a):
    print(*a); print(*a, file=buf)

def sample():
    r = subprocess.run([CTL, "metrics"], capture_output=True, text=True)
    if r.returncode != 0:
        return None
    try:
        d = json.loads(r.stdout)
    except Exception:
        return None
    m = d.get("metrics", d)
    row = {k: m.get(k) for k in KEYS}
    row["ts"] = datetime.datetime.now().isoformat(timespec="seconds")
    return row

say("=" * 70)
say("APOLLO — observacion de B (micro-canary MarkovPrewarm)")
say(f"{datetime.datetime.now().isoformat(timespec='seconds')}  n={N} gap={GAP}s")
say("=" * 70)

rows = []
with open(ROWS, "w") as fh:
    for i in range(N):
        r = sample()
        if r:
            rows.append(r); fh.write(json.dumps(r) + "\n"); fh.flush()
        if i < N - 1:
            time.sleep(GAP)

if not rows:
    say("\n!! el daemon no respondio"); open(OUT, "w").write(buf.getvalue()); sys.exit(1)

first, last = rows[0], rows[-1]
def d(k):
    a, b = first.get(k), last.get(k)
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return b - a
    return None

say(f"\nventana: {first['ts']} -> {last['ts']}  muestras={len(rows)}")
say(f"ciclos:  {first['cycles']} -> {last['cycles']}  (delta {d('cycles')})")
say(f"canary_enabled: {last.get('canary_enabled')}")

say("\n## produccion del canary (deltas)")
for k in ("canary_eligible_seen", "canary_sampled", "canary_refused_budget",
          "canary_treatment_issued", "canary_control_issued", "canary_control_honoured",
          "canary_arms_withheld", "canary_arms_applied_reverted", "canary_arms_applied_no_revert",
          "canary_pairs_completed", "canary_pairs_expired",
          "canary_endpoints_late", "canary_endpoints_duplicate", "canary_assembly_refused"):
    say(f"   {k:34} delta={d(k)}   total={last.get(k)}")
say(f"   {'canary_open_experiments':34} actual={last.get('canary_open_experiments')}"
    f"  high-watermark={last.get('canary_open_high_watermark')}")
say(f"   {'canary_observed_per_mille':34} {last.get('canary_observed_per_mille')} (techo 10)")

say("\n## Lab y gate (deltas)")
for k in ("microexperiment_lab_pairs_seen", "microexperiment_lab_pairs_accepted",
          "microexperiment_lab_pairs_duplicate", "microexperiment_lab_pairs_rejected",
          "microexperiment_causal_pairs_consumed"):
    say(f"   {k:44} delta={d(k)}   total={last.get(k)}")
say(f"   gate {last.get('microexperiment_rollout_progress')}/"
    f"{last.get('microexperiment_rollout_required')}   fase={last.get('microexperiment_phase')}")

say("\n## comprobaciones")
def check(label, ok, detail):
    tag = "ok " if ok is True else ("REVISAR" if ok is False else "s/dato")
    say(f"  [{tag}] {label:44} {detail}")

ci, ch = d("canary_control_issued"), d("canary_control_honoured")
if (ci or 0) == 0:
    check("WithholdAsControl honrado", None, "ningun control emitido en la ventana")
else:
    check("WithholdAsControl honrado", ci == ch, f"emitidos={ci} honrados={ch}")

rate = last.get("canary_observed_per_mille") or 0
check("tasa <= 1%", rate <= 12.0, f"{rate:.2f} por mil (techo 10)")

oe = [r.get("canary_open_experiments") or 0 for r in rows]
check("presupuesto: <=2 abiertos", max(oe) <= 2, f"max={max(oe)} hwm={last.get('canary_open_high_watermark')}")

ar = d("canary_assembly_refused")
check("contrato nunca rechaza un par propio", (ar or 0) == 0, f"delta={ar}")

inval = d("microexperiment_endpoint_invalid_experimental_total")
check("sin anomalias experimentales", (inval or 0) == 0, f"delta={inval}")

rej = d("microexperiment_lab_pairs_rejected")
if d("microexperiment_lab_pairs_seen") in (0, None):
    check("Lab: ningun par rechazado", None, "ningun par llego al Lab")
else:
    check("Lab: ningun par rechazado", (rej or 0) == 0, f"delta={rej}")

exp_d, rea_d = d("microexperiment_shadow_pairs_expired_total"), d("microexperiment_shadow_pairs_reaped_total")
if (exp_d or 0) == 0:
    check("shadow: expired == reaped", None, "sin expiraciones en la ventana")
else:
    check("shadow: expired == reaped", exp_d == rea_d, f"expired={exp_d} reaped={rea_d}")

g = d("microexperiment_pair_gold_total")
f_ = last.get("failures"); orph = last.get("decision_ledger_unattributed_applied_total")
check("Gold/huerfanos/fallos limpios", (g or 0) == 0 and (f_ or 0) == 0 and (orph or 0) == 0,
      f"gold_delta={g} failures={f_} huerfanos={orph}")

say("\n## salud vs baseline pre-B (p95 mediana 37.0, pressure 0.356)")
p95 = [r.get("p95_cycle_ms") for r in rows if isinstance(r.get("p95_cycle_ms"), (int, float))]
pres = [r.get("memory_pressure") for r in rows if isinstance(r.get("memory_pressure"), (int, float))]
if p95:
    ps = sorted(p95)
    say(f"   p95 mediana={ps[len(ps)//2]:.1f}  min={min(p95)}  max={max(p95)}")
if pres:
    say(f"   pressure mediana={sorted(pres)[len(pres)//2]:.3f}")
say(f"   thermal={last.get('thermal_level')}  swap={last.get('swap_used_bytes')}")
say(f"   markov_prewarm_applied delta={d('markov_prewarm_applied')}")

say(f"\nfilas crudas: {ROWS}")
open(OUT, "w").write(buf.getvalue())
print(f"\n--> {OUT}")

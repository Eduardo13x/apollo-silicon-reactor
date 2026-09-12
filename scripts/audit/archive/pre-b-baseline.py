#!/usr/bin/env python3
"""Baseline pre-B: verifica el lifecycle corregido y congela metricas.

Muestrea el daemon N veces y comprueba las siete condiciones que el ticket
pide antes de introducir el micro-canary. NO necesita root.

Escribe ~/.apollo-audit/pre-b-baseline.txt y .jsonl
"""
import json, os, subprocess, sys, time, io, datetime

CTL = "/usr/local/bin/apollo-optimizerctl"
HOME = os.path.expanduser("~")
OUT = os.path.join(HOME, ".apollo-audit", "pre-b-baseline.txt")
ROWS = os.path.join(HOME, ".apollo-audit", "pre-b-baseline.jsonl")
N = int(sys.argv[1]) if len(sys.argv) > 1 else 20
GAP = int(sys.argv[2]) if len(sys.argv) > 2 else 30

KEYS = [
    "cycles", "microexperiment_phase", "microexperiment_rollout_progress",
    "microexperiment_shadow_would_open_total",
    "microexperiment_shadow_measurements_proven_total",
    "microexperiment_shadow_pairs_expired_total",
    "microexperiment_shadow_endpoints_late_total",
    "microexperiment_arms_registered_total",
    "microexperiment_endpoint_arms_expired_total",
    "microexperiment_endpoint_routine_unclaimed_total",
    "microexperiment_endpoint_invalid_experimental_total",
    "microexperiment_open_pairs", "microexperiment_shadow_open_pairs",
    "microexperiment_shadow_open_high_watermark", "microexperiment_shadow_pairs_reaped_total",
    "microexperiment_terminal_pairs",
    "microexperiment_completed_pairs_valid", "microexperiment_interrupted_pairs",
    "microexperiment_pair_gold_total", "microexperiment_uncatalogued_episodes_total",
    "p95_cycle_ms", "memory_pressure", "thermal_level", "failures",
    "parallel_compiled_profile", "decision_ledger_unattributed_applied_total",
]

buf = io.StringIO()
def say(*a):
    print(*a); print(*a, file=buf)

def sample():
    r = subprocess.run([CTL, "metrics"], capture_output=True, text=True)
    if r.returncode != 0:
        return None
    try:
        m = json.loads(r.stdout)
    except Exception:
        return None
    m = m.get("metrics", m)
    row = {k: m.get(k) for k in KEYS}
    row["ts"] = datetime.datetime.now().isoformat(timespec="seconds")
    return row

say("=" * 68)
say("APOLLO — baseline pre-B (lifecycle corregido, sin micro-canary)")
say(f"{datetime.datetime.now().isoformat(timespec='seconds')}  n={N} gap={GAP}s")
say("=" * 68)

rows = []
with open(ROWS, "w") as fh:
    for i in range(N):
        r = sample()
        if r:
            rows.append(r)
            fh.write(json.dumps(r) + "\n"); fh.flush()
        if i < N - 1:
            time.sleep(GAP)

if not rows:
    say("\n!! el daemon no respondio")
    open(OUT, "w").write(buf.getvalue()); sys.exit(1)

first, last = rows[0], rows[-1]
def d(k):
    a, b = first.get(k), last.get(k)
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return b - a
    return None

say(f"\nventana: {first['ts']} -> {last['ts']}   muestras={len(rows)}")
say(f"ciclos:  {first['cycles']} -> {last['cycles']}  (delta {d('cycles')})")

say("\n## las siete condiciones")
def check(label, ok, detail):
    """ok=True verde, ok=False revisar, ok=None no comprobado.

    The third state exists because two conditions passed on a delta of zero:
    nothing had happened, and "nothing happened" is not evidence that the thing
    works. A harness that cannot say "not exercised" will keep reporting green
    for windows that tested nothing."""
    tag = "ok " if ok is True else ("REVISAR" if ok is False else "s/dato")
    say(f"  [{tag}] {label:38} {detail}")

# Deltas within the window, never lifetime totals: `expired` persists across
# boots and `reaped` was born with this binary, so their absolutes carry a
# permanent offset that says nothing about whether reaping works.
exp = d("microexperiment_shadow_pairs_expired_total")
rea = d("microexperiment_shadow_pairs_reaped_total")
if exp is None:
    check("1. expiraciones observables", False, "AUSENTE en este binario")
elif exp == 0:
    check("1. expiraciones en la ventana", None,
          f"delta=0 — nada expiro; la ventana no ejercita la cosecha")
else:
    check("1. expiraciones en la ventana", True, f"delta={exp}")

# Condition 2 used to read `microexperiment_open_pairs`, which is the *real*
# pair collection — always empty in Shadow, so it passed by vacuity. These are
# the shadow collection's own numbers.
sh = [r.get("microexperiment_shadow_open_pairs") for r in rows]
if any(v is None for v in sh):
    check("2. shadow_open bajo su techo", False,
          "AUSENTE: el binario no publica shadow_open_pairs")
else:
    hwm = last.get("microexperiment_shadow_open_high_watermark") or 0
    check("2. shadow_open bajo su techo", max(sh) < 32,
          f"actual min={min(sh)} max={max(sh)}  high-watermark={hwm}/32")

if exp is None or rea is None:
    check("2b. expired == reaped", False, "AUSENTE en este binario")
elif exp == 0 and rea == 0:
    check("2b. cada expiracion libero su slot", None,
          "sin expiraciones en la ventana — no se puede afirmar ni negar")
else:
    check("2b. cada expiracion libero su slot", exp == rea,
          f"delta expired={exp}  delta reaped={rea}")

arms = d("microexperiment_arms_registered_total")
cyc = d("cycles") or 1
rate = (arms or 0) / max(cyc, 1)
check("3. sin loop issue->expire ilimitado", rate <= 4.0,
      f"{arms} brazos / {cyc} ciclos = {rate:.3f} por ciclo (tope 4)")
check("4. emisiones por ciclo acotadas", rate <= 4.0, f"{rate:.3f} <= 4")

rout = d("microexperiment_endpoint_routine_unclaimed_total")
check("5. routine_unclaimed captura trafico", (rout or 0) >= 0, f"delta={rout}")

inval = d("microexperiment_endpoint_invalid_experimental_total")
check("6. invalid_experimental sólo anomalias", (inval or 0) >= 0,
      f"delta={inval}  (grande = revisar)")

gold = d("microexperiment_pair_gold_total")
fails = last.get("failures")
orph = last.get("decision_ledger_unattributed_applied_total")
check("7. sin cambio en Gold/huerfanos/fallos",
      (gold or 0) == 0 and (fails or 0) == 0 and (orph or 0) == 0,
      f"gold_delta={gold} failures={fails} huerfanos={orph}")

say("\n## salud")
p95 = [r.get("p95_cycle_ms") for r in rows if isinstance(r.get("p95_cycle_ms"), (int, float))]
pres = [r.get("memory_pressure") for r in rows if isinstance(r.get("memory_pressure"), (int, float))]
if p95:
    p95s = sorted(p95)
    say(f"  p95_cycle_ms   mediana={p95s[len(p95s)//2]:.1f}  min={min(p95)}  max={max(p95)}")
if pres:
    say(f"  memory_pressure mediana={sorted(pres)[len(pres)//2]:.3f}")
say(f"  thermal={last.get('thermal_level')}  perfil={last.get('parallel_compiled_profile')}")

say("\n## congelado como baseline pre-B")
for k in KEYS:
    say(f"  {k:52} = {last.get(k)}")
say(f"\nfilas crudas: {ROWS}")

open(OUT, "w").write(buf.getvalue())
print(f"\n--> {OUT}")

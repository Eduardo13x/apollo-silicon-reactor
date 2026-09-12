#!/usr/bin/env python3
"""Inventario de evidencia experimental real. Solo lectura sobre /var/lib/apollo.

Responde: ¿el exploration scheduler ha producido alguna vez pares
treatment/control deliberados? De eso depende elegir C o B.

Escribe en ~/.apollo-audit/exploration-inventory.txt
"""
import json, os, pwd, io, sys, collections
import sys as _sys
from pathlib import Path as _P

_sys.path.insert(0, str(_P(__file__).resolve().parents[1]))
import apollo_audit

_malformed = [0]

STATE = "/var/lib/apollo"
real_user = os.environ.get("SUDO_USER") or pwd.getpwuid(os.getuid()).pw_name
home = pwd.getpwnam(real_user).pw_dir
OUT = os.path.join(home, ".apollo-audit", "exploration-inventory.txt")

buf = io.StringIO()
def say(*a):
    print(*a); print(*a, file=buf)

def finish(code=0):
    try:
        os.makedirs(os.path.dirname(OUT), exist_ok=True)
        open(OUT, "w").write(buf.getvalue())
        i = pwd.getpwnam(real_user)
        os.chown(OUT, i.pw_uid, i.pw_gid); os.chmod(OUT, 0o644)
        print(f"\n--> {OUT}")
    except Exception as e:
        print(f"!! {e}", file=sys.stderr)
    if _malformed[0]:
        # Counted, and said. A count nobody prints is the same silence in a
        # different coat: these totals are evidence about how much
        # experimental data exists, and a total short by an unknown number is
        # not a total. This lives inside `finish` because `finish` exits -
        # anything after its call site never runs.
        print("\n  ! {} line(s) would not parse and are excluded from every "
              "count above".format(_malformed[0]), file=sys.stderr)
    sys.exit(code)

say("=" * 68)
say("APOLLO — inventario de evidencia experimental (solo lectura)")
say("=" * 68)

if os.geteuid() != 0:
    say("\n!! necesita sudo:  sudo python3 " + __file__)
    finish(2)

# ── 1. exploration scheduler persistido ─────────────────────────────────
say("\n## 1. exploration scheduler (learned_state.json)")
sched = None
try:
    with open(os.path.join(STATE, "learned_state.json"), errors="replace") as fh:
        learned = json.load(fh)
    sched = learned.get("exploration_scheduler")
except Exception as e:
    say(f"   no se pudo leer learned_state.json: {e}")

if sched is None:
    say("   !! NO hay estado de exploration_scheduler persistido")
    say("   -> el scheduler nunca guardo nada: sin asignaciones deliberadas")
else:
    say(f"   claves presentes: {sorted(sched.keys())}")
    nc = sched.get("next_correlation")
    commits = sched.get("commits") or []
    cooldowns = sched.get("cooldowns") or []
    dedup = sched.get("terminal_dedup") or []
    say(f"   next_correlation      = {nc}   <- correlaciones acunadas EN TOTAL")
    say(f"   commits               = {len(commits)}")
    say(f"   cooldowns             = {len(cooldowns)}")
    say(f"   terminal_dedup        = {len(dedup)}")
    say(f"   arm_sequence          = {sched.get('arm_sequence')}")
    if cooldowns[:3]:
        say("   muestra de cooldowns (revela familia/clave si la lleva):")
        for c in cooldowns[:3]:
            say(f"      {json.dumps(c)[:150]}")
    if commits[:2]:
        say("   muestra de commits:")
        for c in commits[:2]:
            say(f"      {json.dumps(c)[:150]}")
    say("")
    if not nc or nc <= 1:
        say("   VEREDICTO PARCIAL: el scheduler NUNCA acuno una correlacion")
        say("   -> no existen pares treatment/control -> hipotesis C NO viable")
    else:
        say(f"   VEREDICTO PARCIAL: se acunaron {nc} correlaciones -> revisar pares")

# ── 2. rastro de decisiones ─────────────────────────────────────────────
say("\n## 2. policy_audit.jsonl — razones de decision")
reasons = collections.Counter(); explor = collections.Counter(); n = 0
for fname in ("policy_audit.jsonl.1", "policy_audit.jsonl"):
    p = os.path.join(STATE, fname)
    try:
        fh = open(p, errors="replace")
    except OSError:
        continue
    with fh:
        for line in fh:
            line = line.strip()
            if not line: continue
            try: e = json.loads(line)
            except json.JSONDecodeError:
                _malformed[0] += 1
                continue
            n += 1
            reasons[str(e.get("decision_reason"))] += 1
            blob = json.dumps(e).lower()
            for token in ("exploration", "omission", "control", "treatment", "correlation"):
                if token in blob: explor[token] += 1
say(f"   entradas leidas: {n:,}")
say("   decision_reason (top 12):")
for r, c in reasons.most_common(12):
    say(f"      {c:>8,d}  {r}")
say("   menciones de vocabulario experimental:")
if explor:
    for t, c in explor.most_common():
        say(f"      {t:<14} {c:,}")
else:
    say("      ninguna -> ninguna decision registrada lleva metadata de experimento")

# ── 3. journal: acciones ejecutadas ─────────────────────────────────────
say("\n## 3. journal.jsonl — ¿alguna omision deliberada?")
hits = collections.Counter(); jn = 0
for fname in ("journal.jsonl.1", "journal.jsonl"):
    p = os.path.join(STATE, fname)
    try: fh = open(p, errors="replace")
    except OSError: continue
    with fh:
        for line in fh:
            line = line.strip()
            if not line: continue
            try: e = json.loads(line)
            except json.JSONDecodeError:
                _malformed[0] += 1
                continue
            jn += 1
            r = str(e.get("reason", "")).lower()
            for token in ("omission", "exploration", "control", "holdout", "withheld"):
                if token in r: hits[token] += 1
say(f"   entradas leidas: {jn:,}")
say(f"   coincidencias: {dict(hits) if hits else 'ninguna'}")

say("\n" + "=" * 68)
say("DECISION")
say("=" * 68)
if sched is None or not (sched.get("next_correlation") or 0) > 1:
    say("  C NO viable: el scheduler no ha producido asignaciones deliberadas.")
    say("  -> pasar a B (micro-canary con holdout explicito).")
else:
    say("  Hay correlaciones acunadas. Revisar si forman pares completos")
    say("  antes de confirmar C.")
finish(0)


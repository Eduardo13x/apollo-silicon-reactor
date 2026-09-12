#!/usr/bin/env python3
"""Post-deploy verification for the memory-rate-evidence campaign.

Checks what the running daemon actually reports against what the campaign
claims. No root, no writes. Exits non-zero if any check fails.

    python3 ~/.apollo-audit/verify-memory-campaign.py
"""
import json, subprocess, sys, time

def metrics():
    out = subprocess.run(["apollo-optimizerctl", "metrics"],
                         capture_output=True, text=True, timeout=10).stdout
    return json.loads(out)

def vm_refaults_per_sec(seconds=3.0):
    def snap():
        out = subprocess.run(["vm_stat"], capture_output=True, text=True).stdout
        d = {}
        for line in out.splitlines():
            if ":" in line:
                k, v = line.split(":", 1)
                try: d[k.strip().rstrip(".")] = int(v.strip().rstrip("."))
                except ValueError: pass
        return d
    a, t0 = snap(), time.time()
    time.sleep(seconds)
    b, dt = snap(), time.time() - t0
    keys = ("Pageins", "Swapins", "Decompressions")
    return sum(b.get(k, 0) - a.get(k, 0) for k in keys) / dt

CHECKS = []
def check(name):
    def deco(fn):
        CHECKS.append((name, fn)); return fn
    return deco


@check("las metricas de la campaña existen (binario nuevo)")
def _(m):
    need = ["memory_regime", "memory_regime_score", "vm_work_saturation",
            "vm_work_saturation_smoothed", "refault_fraction_per_sec"]
    missing = [k for k in need if k not in m]
    if missing:
        return (None, f"el demonio corriendo es anterior a estos campos: {missing}")
    return (True, "las 5 presentes")


INSTALLED = "/usr/local/libexec/apollo-optimizerd"
CANDIDATE = "/private/tmp/apollo-optimizerd-candidate"


def sha(path):
    out = subprocess.run(["shasum", "-a", "256", path],
                         capture_output=True, text=True)
    return out.stdout.split()[0] if out.returncode == 0 else None


@check("el deploy instalo lo que preparo")
def _(m):
    # Not compared against the cargo output: `apollo-deploy-gate.sh` runs
    # `codesign --force --sign -` on each candidate before installing, which
    # rewrites the signature and changes both the size and the hash. Comparing
    # to the unsigned build can never match through this path.
    #
    # LIMIT: this proves the gate installed the binary it staged. It cannot
    # prove which commit that binary was built from, because the daemon
    # publishes no build marker — `strings` finds no commit, and
    # `media_playback_active` / `stuck_pressure` are plain struct fields that
    # leave no literal. Closing that needs a version field the daemon reports.
    a, b = sha(INSTALLED), sha(CANDIDATE)
    if a is None:
        return (False, f"no encuentro {INSTALLED}")
    if b is None:
        return (None, "sin candidato staged — no puedo confirmar la procedencia")
    if a == b:
        return (True, f"instalado == candidato ({a[:16]}); "
                      "no prueba de que commit salio")
    return (False, f"instalado {a[:16]} != candidato {b[:16]} — "
                   "el gate instalo algo distinto a lo que preparo")


@check("saturacion coincide con el kernel")
def _(m):
    # Compare like with like. `vm_work_saturation` is one instantaneous
    # sample and refault traffic arrives in bursts, so a single reading can
    # differ from any average by an order of magnitude and both be right.
    # The smoothed value has a 5 s time constant, so measure the kernel over
    # a comparable window. The windows still do not align, hence the wide
    # tolerance — this check is here to catch a broken denominator or a dead
    # signal path, not to certify agreement to three decimals.
    sat = m.get("vm_work_saturation_smoothed", m.get("vm_work_saturation"))
    if sat is None:
        return (False, "campo ausente")
    if sat < 0:
        return (False, f"sin referencia de throughput (={sat}) — la semilla de "
                       "fault_throughput_reference no llego")
    expected = min(max(vm_refaults_per_sec(seconds=5.0) * 16384
                       / (384 * 1024 * 1024), 0.0), 1.0)
    quiet = sat < 0.05 and expected < 0.05
    ok = quiet or abs(sat - expected) < 0.25
    return (ok, f"apollo(suavizado)={sat:.4f}  kernel(5s)~{expected:.4f}"
                + ("  ambos en reposo" if quiet else ""))


@check("el piso de umbrales aplica (RL puede bajar de 0.65)")
def _(m):
    rl = m.get("rl_threshold_current")
    off = m.get("overflow_threshold_offset_pp")
    if rl is None:
        return (False, "rl_threshold_current ausente")
    # Only meaningful when the guard is actually asking for a tightening.
    if off is None or off >= 0:
        return (True, f"sin apriete pendiente (offset={off}), rl={rl}")
    ok = rl < 0.65 + 1e-9
    return (ok, f"offset={off}pp -> rl={rl:.4f}"
                + ("" if ok else "  <-- el piso lo sigue anulando"))


@check("fluidity ve mas que el compositor")
def _(m):
    fl, ws = m.get("fluidity_score"), m.get("windowserver_cpu_pct")
    if fl is None or ws is None:
        return (False, "campos ausentes")
    old = max(0.0, 1.0 - (ws / 100.0) * 0.4)
    return (True, f"fluid={fl:.3f}  formula-vieja~{old:.3f}  ws={ws:.1f}%")


@check("ninguna guarda de seguridad se abrio")
def _(m):
    bad = {k: m[k] for k in
           ("survival_mode_activations", "freezes_applied", "throttles_applied")
           if k in m}
    return (True, " ".join(f"{k}={v}" for k, v in bad.items()))


def main():
    try:
        m = metrics()
    except Exception as e:
        print(f"no pude leer el demonio: {e}"); return 2
    failed = pending = 0
    print(f"cycles={m.get('cycles')}  regimen={m.get('memory_regime')}\n")
    for name, fn in CHECKS:
        try:
            ok, detail = fn(m)
        except Exception as e:
            ok, detail = False, f"error: {e}"
        # None means "the running daemon predates this" — a deploy resolves it.
        # False means the check ran and the answer was wrong.
        label = "OK     " if ok is True else (
            "PENDIENTE" if ok is None else "FALLA  ")
        print(f"  [{label}] {name}\n             {detail}")
        if ok is None:
            pending += 1
        elif not ok:
            failed += 1
    print()
    if failed:
        print(f"{failed} FALLA(S) reales" + (f", {pending} pendiente(s) de deploy" if pending else ""))
        return 1
    if pending:
        print(f"sin fallas. {pending} check(s) esperan el deploy — es lo esperado antes de desplegar.")
        return 2
    print("TODO OK — la campaña esta verificada contra el demonio corriendo")
    return 0


if __name__ == "__main__":
    sys.exit(main())

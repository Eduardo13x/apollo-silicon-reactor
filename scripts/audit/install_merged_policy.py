#!/usr/bin/env python3
"""Instala la politica fusionada en /var/lib/apollo/learned_policy.json.

Corre con sudo. Hace respaldo, valida, instala, reinicia el daemon y verifica.
Si la verificacion falla, REVIERTE solo. Escribe un informe legible por el
usuario en ~/.apollo-audit/install-merged-policy.txt
"""
import json, os, pwd, grp, shutil, subprocess, sys, time, io, datetime
import sys as _sys
from pathlib import Path as _P

_sys.path.insert(0, str(_P(__file__).resolve().parents[1]))
import apollo_audit

LIVE = "/var/lib/apollo/learned_policy.json"
LABEL = "system/com.eduardocortez.systemoptimizerd"
CTL = "/usr/local/bin/apollo-optimizerctl"

real_user = os.environ.get("SUDO_USER") or pwd.getpwuid(os.getuid()).pw_name
home = pwd.getpwnam(real_user).pw_dir
AUDIT = os.path.join(home, ".apollo-audit")
MERGED = os.path.join(AUDIT, "learned_policy.merged.json")
REPORT = os.path.join(AUDIT, "install-merged-policy.txt")

buf = io.StringIO()
def say(*a):
    print(*a); print(*a, file=buf)

def finish(code):
    try:
        with open(REPORT, "w") as fh:
            fh.write(buf.getvalue())
        i = pwd.getpwnam(real_user)
        os.chown(REPORT, i.pw_uid, i.pw_gid)
        os.chmod(REPORT, 0o644)
        print(f"\n--> informe en {REPORT}")
    except Exception as e:
        print(f"!! no se pudo escribir el informe: {e}", file=sys.stderr)
    sys.exit(code)

REQUIRED = ["interactive_patterns", "noise_patterns", "protected_patterns",
            "learned_at", "pattern_weights"]

def load_policy(path, label):
    """Carga y valida forma. Devuelve None si no sirve."""
    try:
        with open(path, "r", errors="replace") as fh:
            d = json.load(fh)
    except Exception as e:
        say(f"   {label}: ILEGIBLE ({e})")
        return None
    missing = [k for k in REQUIRED if k not in d]
    if missing:
        say(f"   {label}: faltan claves {missing}")
        return None
    for k in REQUIRED[:3]:
        if not isinstance(d[k], list) or not all(isinstance(x, str) for x in d[k]):
            say(f"   {label}: '{k}' no es una lista de strings")
            return None
    return d

say("=" * 66)
say("Apollo — instalar politica fusionada")
say(f"{datetime.datetime.now().isoformat(timespec='seconds')}")
say("=" * 66)

if os.geteuid() != 0:
    say("\n!! Se necesita root. Corre:  sudo python3 " + __file__)
    finish(2)

# ── 1. validar el candidato ──────────────────────────────────────────────
say("\n## 1. validar el archivo a instalar")
new = load_policy(MERGED, "fusionado")
if new is None:
    say("   -> abortado, no se toco nada")
    finish(3)
say(f"   interactive={len(new['interactive_patterns'])} "
    f"noise={len(new['noise_patterns'])} protected={len(new['protected_patterns'])}")

# ── 2. leer el actual y comprobar que no se pierde nada ──────────────────
say("\n## 2. comparar contra el actual")
cur = load_policy(LIVE, "actual") if os.path.exists(LIVE) else None
if cur is None:
    say("   no hay politica actual legible — se instala sin comparacion")
else:
    lost = []
    for k in REQUIRED[:3]:
        missing = sorted(set(cur[k]) - set(new[k]))
        say(f"   {k:22} actual={len(cur[k]):3d} nuevo={len(new[k]):3d} perderia={len(missing)}")
        if missing:
            lost.append((k, missing))
    if lost:
        say("\n   !! el archivo nuevo PERDERIA patrones que el daemon ya aprendio:")
        for k, ms in lost:
            say(f"      {k}: {', '.join(ms[:10])}{' …' if len(ms) > 10 else ''}")
        say("   -> abortado. Regenera la fusion contra la politica actual.")
        finish(4)
    say("   -> ningun patron se pierde")

# ── 3. respaldo ──────────────────────────────────────────────────────────
say("\n## 3. respaldo")
backup = None
if os.path.exists(LIVE):
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    backup = os.path.join(AUDIT, f"learned_policy.backup-{stamp}.json")
    shutil.copy2(LIVE, backup)
    i = pwd.getpwnam(real_user)
    os.chown(backup, i.pw_uid, i.pw_gid)
    if load_policy(backup, "respaldo") is None:
        say("   -> el respaldo no se puede releer. Abortado sin tocar nada.")
        finish(5)
    say(f"   ok: {backup}")
else:
    say("   (no habia archivo previo)")

def restart_and_verify():
    """Reinicia el daemon y devuelve (ok, detalle)."""
    r = subprocess.run(["/bin/launchctl", "kickstart", "-k", LABEL],
                       capture_output=True, text=True)
    if r.returncode != 0:
        return False, f"kickstart fallo: {r.stderr.strip() or r.returncode}"
    for attempt in range(12):
        time.sleep(5)
        p = subprocess.run([CTL, "dump-policy"], capture_output=True, text=True)
        if p.returncode != 0:
            continue
        try:
            got = json.loads(p.stdout)
        except json.JSONDecodeError as error:
            # This tool writes to /var/lib/apollo. Skipping a verification
            # step in silence is how a policy gets installed on the strength
            # of a check that never ran.
            print("  ! verification output was not JSON: {}".format(error),
                  file=_sys.stderr)
            continue
        counts = {k: len(got.get(k) or []) for k in REQUIRED[:3]}
        want = {k: len(new[k]) for k in REQUIRED[:3]}
        if counts == want:
            return True, f"cargada tras {(attempt + 1) * 5}s: {counts}"
        return False, f"el daemon reporta {counts}, se esperaba {want}"
    return False, "el daemon no respondio a dump-policy en 60s"

# ── 4. instalar ──────────────────────────────────────────────────────────
say("\n## 4. instalar")
shutil.copy2(MERGED, LIVE)
os.chown(LIVE, 0, 0)
os.chmod(LIVE, 0o600)
st = os.stat(LIVE)
say(f"   escrito {LIVE}  modo={oct(st.st_mode & 0o777)} "
    f"owner={pwd.getpwuid(st.st_uid).pw_name}:{grp.getgrgid(st.st_gid).gr_name}")

# ── 5. reiniciar y verificar ─────────────────────────────────────────────
say("\n## 5. reiniciar el daemon y verificar")
ok, detail = restart_and_verify()
say(f"   {detail}")

if not ok:
    say("\n   !! verificacion fallida — REVIRTIENDO")
    if backup:
        shutil.copy2(backup, LIVE)
        os.chown(LIVE, 0, 0)
        os.chmod(LIVE, 0o600)
        r = subprocess.run(["/bin/launchctl", "kickstart", "-k", LABEL],
                           capture_output=True, text=True)
        say(f"   respaldo restaurado desde {backup}")
        say(f"   daemon reiniciado: {'ok' if r.returncode == 0 else r.stderr.strip()}")
    else:
        os.remove(LIVE)
        say("   no habia respaldo — se elimino el archivo instalado")
    say("\nRESULTADO: FALLO (revertido)")
    finish(6)

say("\nRESULTADO: OK — politica fusionada activa")
if backup:
    say(f"para revertir a mano:\n"
        f"  sudo cp {backup} {LIVE} && sudo chmod 600 {LIVE} && \\\n"
        f"  sudo launchctl kickstart -k {LABEL}")
finish(0)

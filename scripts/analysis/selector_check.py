"""Read-only, paired forecast check. No process names, raw snapshots or files saved."""
import argparse
import json
import math
import subprocess
import sys
import time

CTL = "/usr/local/bin/apollo-optimizerctl"
COUNTS = ("pairs", "changed", "wins", "losses")
ERRORS = ("baseline_error", "changed_baseline_error", "changed_pick_error")
NATIVE = {"Peak5s": "busiest_core_fraction", "Sys5s": "system_cpu_fraction",
          "VMio5s": "vm_recovery_bytes_per_sec"}
RESOURCES = ("CPU", "GPU", "RAM", "Watts", "Fluidez")


def checked(values):
    for key in COUNTS:
        if type(values[key]) is not int or values[key] < 0:
            raise ValueError("contador inválido: " + key)
    for key in ERRORS:
        x = values[key]
        if type(x) not in (int, float) or not math.isfinite(x) or x < 0:
            raise ValueError("error inválido: " + key)
    if not values["wins"] + values["losses"] <= values["changed"] <= values["pairs"]:
        raise ValueError("contadores no reconciliados")
    if values["changed_baseline_error"] > values["baseline_error"] + 1e-9 * max(1, values["baseline_error"]):
        raise ValueError("pérdidas no reconciliadas")
    if not values["changed"] and (values["changed_baseline_error"] or values["changed_pick_error"]):
        raise ValueError("error registrado sin elecciones distintas")
    if not values["pairs"] and values["baseline_error"]:
        raise ValueError("error registrado sin pares")
    return {key: values[key] for key in COUNTS + ERRORS}


def snapshot():
    result = subprocess.run([CTL, "status"], check=True, capture_output=True, timeout=15)
    m = json.loads(result.stdout)["metrics"]
    cpu = m["kernel_outlook"]
    if "cpu_audit_since_cycle" not in cpu:
        raise ValueError("versión sin auditoría del selector")
    identity = (m["daemon_epoch"], cpu["cpu_audit_since_cycle"], cpu["cpu_capability_revision"])
    cycle = m["cycles"]
    if any(type(v) is not int or v <= 0 for v in (*identity, cycle)) or identity[1] > cycle:
        raise ValueError("espera a que el daemon termine el arranque")
    if m["failures"] != 0:
        raise ValueError("el daemon reporta fallos; revisa health")
    axes = {"CPU5s": checked(cpu["cpu_selection_audit"])}
    if "expert_forecasts" in m:
        experts = m["expert_forecasts"]
        generation = experts["generation"]
        if type(generation) is not int or generation < 0:
            raise ValueError("generación de expertos inválida")
        identity += (generation,)
        axes["Ens5s-vs-previo"] = checked(experts["audit"])
        axes["Ens5s-sombra"] = checked(experts["shadow"])
    if "resource_experts" in m:
        bank = m["resource_experts"]
        if (len(bank["axes"]) != len(RESOURCES)
                or len(bank["response_audit"]) != len(RESOURCES)):
            raise ValueError("esquema de recursos incompatible")
        for name, axis, response in zip(RESOURCES, bank["axes"], bank["response_audit"]):
            selector = axis["selector"]
            if selector["generation"] != m["expert_forecasts"]["generation"]:
                raise ValueError("generaciones de expertos distintas")
            axes["Ens-" + name] = checked(selector["audit"])
            axes["Act-" + name] = checked(response)
    for seconds in (5, 30):
        axis = m[f"pressure_forecast_{seconds}s"]
        axes[f"Pres{seconds}s"] = checked(axis["selection_audit"])
    for name, key in NATIVE.items():
        axis = m["native_resource_forecast"][key]
        axes[name] = checked(axis["selection_audit"])
        axes[name + "-sombra"] = checked(axis["shadow_audit"])
    return identity, cycle, axes


def compare(start, end):
    if start[0] != end[0] or start[1] >= end[1] or start[2].keys() != end[2].keys():
        raise ValueError("reinicio, wake, cambio de equipo o ciclos detenidos; repite la prueba")
    return {name: checked({key: end[2][name][key] - value for key, value in before.items()})
            for name, before in start[2].items()}


def verdict(rows):
    if not any(r["pairs"] for r in rows):
        return "sin pares"
    if not any(r["changed"] for r in rows):
        return "sin cambios"
    gains = [r["changed_baseline_error"] - r["changed_pick_error"] for r in rows]
    if any(r["changed"] < 8 for r in rows):
        return "muestra corta"
    if all(g > 0 for g in gains):
        return "menor error"
    if all(g < 0 for g in gains):
        return "mayor error"
    return "empate" if all(g == 0 for g in gains) else "mixto"


def render(windows):
    if "Ens-Watts" in windows[0]:
        print("Ens-: sin actuación, 5–7 s (Watts: 6–11 s). Act-: tras decisión Gold, "
              "horizonte de la acción. Fluidez: indicador indirecto.")
    print("Eje                pares cambios  MAE base -> elegido     solo cambios: base -> elegido")
    for name in windows[0]:
        rows = [w[name] for w in windows]
        totals = {key: sum(r[key] for r in rows) for key in COUNTS + ERRORS}
        n, changed = totals["pairs"], totals["changed"]
        base = totals["baseline_error"]
        before, after = totals["changed_baseline_error"], totals["changed_pick_error"]
        scale, units = (1 / 1048576, "MiB/s") if name.startswith("VMio") else (100, "pp")
        if name.endswith("-Watts"):
            scale, units = 1, "W"

        def pair(a, b, count):
            if not count:
                return "--"
            return f"{a * scale / count:.4f} -> {b * scale / count:.4f}"

        print(f"{name:17} {n:6} {changed:7}  {pair(base, base - before + after, n):23}"
              f" {pair(before, after, changed):22} {units:5} {verdict(rows)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--minutes", type=int, default=20, help="minutos por ventana (1-240)")
    parser.add_argument("--windows", type=int, default=3, help="ventanas consecutivas (1-12)")
    args = parser.parse_args()
    if not 1 <= args.minutes <= 240 or not 1 <= args.windows <= 12:
        parser.error("duración o número de ventanas fuera de rango")
    windows = []
    try:
        previous = snapshot()
        print(f"Ciclo {previous[1]}. {args.windows} ventanas de {args.minutes} min. "
              "Usa la Mac normalmente, sin suspenderla.", flush=True)
        for i in range(args.windows):
            time.sleep(args.minutes * 60)
            current = snapshot()
            windows.append(compare(previous, current))
            print(f"Ventana {i + 1}: ciclos {previous[1]} a {current[1]}")
            render(windows[-1:])
            sys.stdout.flush()
            previous = current
    except (OSError, KeyError, ValueError, TypeError, subprocess.SubprocessError) as exc:
        print(f"Comparación inválida: {exc}. Comprueba versión y salud del daemon.", file=sys.stderr)
        return 2
    if len(windows) > 1:
        print("Balance: mismo signo y al menos 8 cambios por ventana. "
              "Comparación descriptiva, no prueba de beneficio causal.")
        render(windows)
    return 0


if __name__ == "__main__":
    sys.exit(main())

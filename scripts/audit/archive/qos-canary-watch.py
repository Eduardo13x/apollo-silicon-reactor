#!/usr/bin/env python3
"""Stages 5-8 of the InteractionQoS campaign: read the canary + lab counters
through the daemon socket (no root) and say which case we are in.

  qos-canary-watch.py            store a baseline
  qos-canary-watch.py delta      compare against it

Everything is reported as a delta. Canary and LSE counters are in-memory and
reset on daemon restart, so an absolute number after a deploy says nothing
about what the deploy did.
"""
import json, os, subprocess, sys, time

BASE = os.path.expanduser("~/.apollo-audit/qos-canary-baseline.json")

CANARY = ["canary_enabled", "canary_eligible_seen", "canary_sampled",
          "canary_forced_draws", "canary_burst_remaining",
          "canary_treatment_issued", "canary_control_issued",
          "canary_control_honoured", "canary_arms_applied_reverted",
          "canary_arms_applied_no_revert", "canary_arms_withheld",
          "canary_pairs_completed", "canary_pairs_expired",
          "canary_pairs_censored", "canary_open_experiments",
          "canary_refused_disabled", "canary_refused_family",
          "canary_refused_budget", "canary_assembly_refused",
          "canary_endpoints_late", "canary_endpoints_duplicate",
          "canary_treatment_confounded", "canary_control_confounded",
          "canary_treatment_incomplete", "canary_control_incomplete",
          "canary_observed_per_mille"]
LAB = ["microexperiment_phase", "microexperiment_lab_pairs_seen",
       "microexperiment_lab_pairs_accepted", "microexperiment_lab_pairs_rejected",
       "microexperiment_causal_pairs_consumed",
       "microexperiment_protocol_pairs_validated",
       "microexperiment_rollout_progress", "microexperiment_rollout_required",
       "microexperiment_shadow_open_pairs", "microexperiment_unbound_expiries_total"]
MARKOV = ["markov_shadow_predictions_total", "markov_shadow_resolved_total",
          "markov_shadow_hits", "markov_shadow_hits_actionable",
          "markov_shadow_late_hits", "markov_shadow_misses",
          "markov_shadow_miss_timeout", "markov_shadow_miss_wrong_app",
          "markov_shadow_timeout_unresolved", "markov_shadow_hit_lead_ms_total",
          "markov_shadow_hits_blocked_timing", "markov_shadow_hits_blocked_resources"]
CTX = ["cycles", "interaction_qos_activations", "interaction_qos_reverts",
       "acceleration_lease_general_total"]
FIELDS = CANARY + LAB + MARKOV + CTX


def read():
    out = subprocess.run(["apollo-optimizerctl", "metrics"],
                         capture_output=True, text=True, timeout=20)
    if out.returncode != 0:
        sys.exit("daemon not answering: " + out.stderr.strip())
    m = json.loads(out.stdout)
    return {k: m.get(k, "<absent>") for k in FIELDS}, m


def show(title, keys, cur, base):
    print(f"\n── {title} ──")
    for k in keys:
        a, z = base.get(k, "<none>") if base else None, cur[k]
        if base is None:
            print(f"   {k:44s} {z}")
        elif isinstance(a, (int, float)) and isinstance(z, (int, float)) and not isinstance(a, bool):
            d = z - a
            print(f"{'→ ' if d else '   '}{k:44s} {a} → {z}   (Δ {d:+g})")
        else:
            print(f"   {k:44s} {a} → {z}")


def main():
    cur, full = read()
    delta = len(sys.argv) > 1
    if not delta:
        cur["_captured"] = time.time()
        with open(BASE, "w") as f:
            json.dump(cur, f, indent=2)
        print("BASELINE stored:", BASE)
        for t, ks in (("canary", CANARY), ("lab", LAB), ("markov shadow", MARKOV), ("context", CTX)):
            show(t, ks, cur, None)
        return

    with open(BASE) as f:
        b = json.load(f)
    print(f"elapsed {time.time()-b['_captured']:.0f}s")
    cyc = cur["cycles"] - b["cycles"]
    if cyc < 0:
        print("!! cycle count went backwards — the daemon restarted. In-memory "
              "counters restarted too; treat every value as absolute, not delta.")
    for t, ks in (("canary", CANARY), ("lab", LAB), ("markov shadow", MARKOV), ("context", CTX)):
        show(t, ks, cur, b)

    d = {k: (cur[k] - b[k]) if isinstance(cur[k], (int, float)) and not isinstance(cur[k], bool) else None
         for k in FIELDS}
    seen, samp = d["canary_eligible_seen"], d["canary_sampled"]
    pairs, acts = d["canary_pairs_completed"], d["interaction_qos_activations"]

    print("\n══ case ══")
    if not cur["canary_enabled"]:
        print("D: the canary is OFF.  →  sudo apollo-optimizerctl canary on")
    elif seen == 0 and acts == 0:
        print("A: no QoS acceleration happened at all in this window, so the "
              "offer could not be reached. Not a canary question — nothing "
              "was going to be accelerated.")
    elif seen == 0:
        print(f"A: {acts} QoS activations but eligible_seen = 0. The offer site "
              "is NOT on the path those activations take. This is a wiring "
              "bug, not a rate problem.")
    elif samp == 0:
        exp = seen * 5 / 1000.0
        print(f"B: offer reached {seen}x, sampled 0. Expected ~{exp:.2f} at 5‰.")
        print("   " + ("consistent with the lottery — arm a burst: "
                       "sudo apollo-optimizerctl canary-burst 8"
                       if exp < 3 else
                       "NOT consistent with the lottery — suspect the draw itself."))
        print(f"   refused_budget Δ{d['canary_refused_budget']:+g}  "
              f"refused_family Δ{d['canary_refused_family']:+g}  "
              f"refused_disabled Δ{d['canary_refused_disabled']:+g}")
    elif pairs == 0:
        print(f"C: sampled {samp}, no pair completed.  "
              f"treatment Δ{d['canary_treatment_issued']:+g}  "
              f"control Δ{d['canary_control_issued']:+g}  "
              f"open {cur['canary_open_experiments']}")
        print(f"   expired Δ{d['canary_pairs_expired']:+g}  "
              f"censored Δ{d['canary_pairs_censored']:+g}  "
              f"late endpoints Δ{d['canary_endpoints_late']:+g}  "
              f"assembly_refused Δ{d['canary_assembly_refused']:+g}")
        print("   an arm settled outside its window, or only one arm settled.")
    else:
        print(f"PAIRS: {pairs} complete "
              f"({d['canary_forced_draws']:+g} of the draws were forced).")
        print(f"   protocol_pairs_validated Δ{d['microexperiment_protocol_pairs_validated']:+g}  (target 8)")
        print(f"   causal_pairs_consumed    Δ{d['microexperiment_causal_pairs_consumed']:+g}  (MUST be 0)")
        print(f"   phase = {cur['microexperiment_phase']}  (MUST be shadow)")

    print("\n══ stop conditions ══")
    bad = []
    if d["microexperiment_causal_pairs_consumed"] and pairs:
        bad.append("QoS evidence advanced the Markov rollout counter — authority leak")
    if str(cur["microexperiment_phase"]).lower() != "shadow":
        bad.append(f"phase left shadow: {cur['microexperiment_phase']}")
    ci, ch = d["canary_control_issued"], d["canary_control_honoured"]
    if ci != ch:
        bad.append(f"control issued {ci:+g} but honoured {ch:+g} — a withhold was not respected")
    if d["canary_assembly_refused"]:
        bad.append(f"assembly_refused Δ{d['canary_assembly_refused']:+g} — the producer emitted "
                   "something the contract rejects")
    if d["canary_burst_remaining"] is not None and cur["canary_burst_remaining"] > 24:
        bad.append("burst above its cap")
    print("\n".join("  HALT: " + x for x in bad) if bad else "  none tripped")


main()

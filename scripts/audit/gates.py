import json, os, statistics
import sys as _sys
from pathlib import Path as _P

_sys.path.insert(0, str(_P(__file__).resolve().parents[1]))
import apollo_audit
H = os.environ['HOME']

def load(name):
    """Records from an audit capture, with unparsable lines counted aloud.

    Dropping a malformed line is right - a capture caught mid-write loses its
    last one. Dropping it without saying so is not: these rows feed confidence
    intervals, and an interval computed over silently fewer samples is
    narrower than the evidence supports.
    """
    path = _P(H) / ".apollo-audit" / "{}.jsonl".format(name)
    result = apollo_audit.read_jsonl(path)
    if not result:
        print("  ! {}".format(result.error), file=_sys.stderr)
        return []
    if result.value["malformed"]:
        print("  ! {} line(s) in {} would not parse".format(
            result.value["malformed"], path.name), file=_sys.stderr)
    return result.value["records"]

def dist(rows, key):
    vals = [r[key] for r in rows if r.get(key) is not None]
    if not vals:
        return None
    m = statistics.mean(vals)
    sd = statistics.stdev(vals) if len(vals) > 1 else 0.0
    ci = 1.96 * sd / len(vals) ** 0.5 if len(vals) > 1 else 0.0
    return dict(n=len(vals), med=statistics.median(vals), mean=m, sd=sd,
                lo=min(vals), hi=max(vals), ci_lo=m - ci, ci_hi=m + ci)

base, post = load('baseline'), load('postdeploy')
print(f"muestras: baseline n={len(base)}  postdeploy n={len(post)}\n")
print(f"{'metrica':10} {'fase':11} {'n':>3} {'mediana':>8} {'media':>8} {'sd':>6} {'rango':>12} {'IC95 media':>18}")
for key, label in [('p95_ms', 'p95 ms'), ('rss_kb', 'RSS kB')]:
    for rows, name in [(base, 'baseline'), (post, 'postdeploy')]:
        d = dist(rows, key)
        if d:
            print(f"{label:10} {name:11} {d['n']:>3} {d['med']:>8.1f} {d['mean']:>8.2f} "
                  f"{d['sd']:>6.2f} {d['lo']:>5.0f}-{d['hi']:<6.0f} [{d['ci_lo']:>7.2f},{d['ci_hi']:>7.2f}]")
    print()

bp, pp = dist(base, 'p95_ms'), dist(post, 'p95_ms')
br, pr = dist(base, 'rss_kb'), dist(post, 'rss_kb')
print("=== GATES ===")
if bp and pp:
    delta = (pp['mean'] - bp['mean']) / bp['mean'] * 100.0
    overlap = pp['ci_lo'] <= bp['ci_hi'] and bp['ci_lo'] <= pp['ci_hi']
    verdict = 'OK' if delta <= 5.0 else 'FALLA'
    print(f"  p95 degradacion <=5%: media {bp['mean']:.2f} -> {pp['mean']:.2f} = {delta:+.1f}%  {verdict}")
    print(f"     IC95 se solapan: {overlap}  (sin diferencia detectable)" if overlap
          else f"     IC95 disjuntos: diferencia real")
if br and pr:
    d_mib = (pr['med'] - br['med']) / 1024.0
    print(f"  RSS adicional <10 MiB: mediana {br['med']:.0f} -> {pr['med']:.0f} kB = {d_mib:+.1f} MiB  "
          f"{'OK' if d_mib < 10 else 'FALLA'}")
fails = {r.get('failures') for r in post}
print(f"  failures = {fails}  {'OK' if fails <= {0} else 'FALLA'}")
fg = {r.get('foreground') for r in post} | {r.get('foreground') for r in base}
wl = {r.get('workload') for r in post} | {r.get('workload') for r in base}
print(f"\n  condiciones equivalentes: foreground={fg}  workload={wl}")

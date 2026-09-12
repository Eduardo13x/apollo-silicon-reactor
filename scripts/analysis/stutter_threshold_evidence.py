#!/usr/bin/env python3
"""Does the stutter attribution cut sit where its comment claims it does?

`stutter_attribution.rs` states a rationale for MEMORY_SATURATION_CUT = 0.10:
memory-bound episodes reach vm_work_saturation ~0.142 while nominal ones sit
at 0.000-0.001, so any cut in that gap separates them. That claim was made
from a handful of eyeballed quantiles. This checks it against every labelled
episode captured since.

WHAT THIS IS NOT
----------------
It does not fit the threshold. `stutter_class` in the capture is read straight
out of the daemon's own metrics, so it is the *output* of the cut being
examined. Fitting a cut to labels that cut produced recovers the cut and
dresses a guess in statistics. What can be asked without circularity is
narrower and still worth asking:

  - do the feature distributions of the two classes actually separate, or did
    the original quantiles come from a lucky sample?
  - how much room is there on each side of the current cut?
  - is any episode sitting close enough to the boundary that a small
    measurement error would reclassify it?

A threshold whose margin is wide has evidence behind it even if that evidence
cannot move it. A threshold with episodes crowding both sides does not, and
that is a finding.

    .venv/bin/python scripts/analysis/stutter_threshold_evidence.py
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

import pandas as pd

# The values the Rust side compiles in today.
MEMORY_SATURATION_CUT = 0.10
COMPOSITOR_CPU_CUT = 20.0

DEFAULT_EPISODES = Path.home() / ".apollo-audit" / "labeled-episodes.jsonl"


def load(path: Path) -> pd.DataFrame:
    rows = []
    malformed = 0
    with path.open(encoding="utf-8", errors="replace") as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError:
                malformed += 1
    if malformed:
        print("  ! {} line(s) would not parse and are excluded".format(malformed),
              file=sys.stderr)
    if not rows:
        raise SystemExit("no episodes in {}".format(path))
    return pd.DataFrame(rows)


def describe_by_class(frame: pd.DataFrame, feature: str) -> pd.DataFrame:
    return (
        frame.groupby("stutter_class")[feature]
        .describe(percentiles=[0.5, 0.75, 0.95])
        .round(4)
    )


def margin_report(frame: pd.DataFrame, feature: str, cut: float, positive: str) -> None:
    """How much room the cut has on the side where it actually decides.

    Only the positive class is informative here. `classify` returns Nominal
    *before* consulting either cut when fluidity is not degraded, so a nominal
    episode with a high feature value never reached the comparison - it is not
    a misclassification and counting it as one would invent an overlap that
    the rule does not have. The labelled capture does not carry
    `fluidity_degraded`, so the two reasons for "nominal" cannot be told
    apart, and the negative side simply cannot be judged from this data.

    What can be judged is the margin above the cut: how close the nearest
    episode that *was* classified sits to the boundary.
    """
    positives = frame.loc[frame["stutter_class"] == positive, feature].dropna()
    if positives.empty:
        print("    no {} episodes in this capture".format(positive))
        return

    nearest = positives.min()
    below_cut = int((positives < cut).sum())
    print("    cut                          {:.4f}".format(cut))
    print("    nearest {:<20} {:.4f}".format(positive + ":", nearest))
    print("    margin                       {:+.4f}  ({:.1f}% of the cut)".format(
        nearest - cut, 100.0 * (nearest - cut) / cut if cut else float("nan")))
    if below_cut:
        print("    !! {} episode(s) labelled {} sit BELOW the cut — the capture"
              " spans a threshold change".format(below_cut, positive))
    print("    negative side: not judgeable — `fluidity_degraded` is absent from"
          "\n                   the capture, so an episode labelled nominal may"
          "\n                   never have reached this comparison at all")


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--episodes", type=Path, default=DEFAULT_EPISODES)
    args = parser.parse_args(argv)

    if not args.episodes.exists():
        raise SystemExit("no episode capture at {}".format(args.episodes))

    frame = load(args.episodes)
    print("episodes: {:,}".format(len(frame)))
    print("\nlabel distribution (produced by the daemon, not by this script)")
    print(frame["stutter_class"].value_counts().to_string())

    print("\n── vm_work_saturation by class ──")
    print(describe_by_class(frame, "vm_work_saturation").to_string())
    print("\n  MEMORY_SATURATION_CUT = {}".format(MEMORY_SATURATION_CUT))
    margin_report(frame, "vm_work_saturation", MEMORY_SATURATION_CUT, "memory-bound")

    print("\n── windowserver_cpu_pct by class ──")
    print(describe_by_class(frame, "windowserver_cpu_pct").to_string())
    print("\n  COMPOSITOR_CPU_CUT = {}".format(COMPOSITOR_CPU_CUT))
    margin_report(frame, "windowserver_cpu_pct", COMPOSITOR_CPU_CUT, "compositor-bound")

    print("\nReminder: these labels are the cuts' own output. This says whether"
          "\nthe separation the comment claims is real in the full capture, not"
          "\nwhat the cut should be. Moving a cut needs labels the cut did not make.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

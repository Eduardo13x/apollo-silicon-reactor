#!/bin/sh

# Classify live post-deploy progress independently of AIS. Compare epochs as
# integers so adjacent 64-bit identities cannot collapse to the same float.
apollo_deploy_progress_verdict() {
    /usr/bin/python3 - "$1" "$2" "$3" <<'PY'
import json
import sys

def load(path):
    with open(path) as stream:
        return json.load(stream)

def verdict():
    try:
        pre, first, current = (load(path) for path in sys.argv[1:])
    except (OSError, ValueError):
        return "fail-telemetry"
    if not all(isinstance(m, dict) for m in (pre, first, current)):
        return "fail-telemetry"
    for m in (first, current):
        for key, minimum in (("daemon_epoch", 1), ("cycles", 0), ("failures", 0)):
            if type(m.get(key)) is not int or m[key] < minimum:
                return "fail-telemetry"
        if m["failures"]:
            return "fail-failures"
        if "last_error" not in m:
            return "fail-telemetry"
        if m["last_error"] not in (None, ""):
            return "fail-last-error"
    epoch = current["daemon_epoch"]
    if first["daemon_epoch"] != epoch or pre.get("daemon_epoch") == epoch:
        return "fail-epoch"
    if current["cycles"] < first["cycles"]:
        return "fail-cycles"
    return "progress" if current["cycles"] > first["cycles"] else "wait-progress"

print(verdict())
PY
}

# Score AIS only after independently proving progress. Failures and errors
# stay authoritative even at the first cycle.
apollo_deploy_health_verdict() {
    pre_ais=$1
    post_ais=$2
    cycles=$3
    failures=$4
    last_error=$5
    ais_mature=$6

    case "$cycles" in ''|*[!0-9]*) echo fail-cycles; return ;; esac
    case "$failures" in ''|*[!0-9]*) echo fail-failures; return ;; esac
    [ "$cycles" -gt 0 ] || { echo fail-cycles; return; }

    [ "$failures" -eq 0 ] || { echo fail-failures; return; }
    case "$last_error" in None|null|'') ;; *) echo fail-last-error; return ;; esac

    [ "$ais_mature" = 1 ] || { echo pass-warming; return; }

    /usr/bin/python3 - \
        "$pre_ais" "$post_ais" \
        "${APOLLO_AIS_ABSOLUTE_FLOOR:-75.0}" \
        "${APOLLO_AIS_MAX_REGRESSION:-3.0}" \
        "${APOLLO_AIS_BELOW_FLOOR_TOLERANCE:-0.5}" \
        "${APOLLO_AIS_COMPARISON_EPSILON:-0.01}" <<'PY'
import math
import sys

try:
    pre, post, absolute, regression, recovery, epsilon = map(float, sys.argv[1:])
except (TypeError, ValueError):
    print("fail-ais-invalid")
    raise SystemExit

if not all(math.isfinite(value) for value in (pre, post, absolute, regression, recovery, epsilon)):
    print("fail-ais-invalid")
elif pre <= 0:
    print("pass" if post + epsilon >= absolute else "fail-ais")
elif pre < absolute:
    floor = max(0.0, pre - recovery)
    print("pass" if post + epsilon >= floor else "fail-ais")
else:
    floor = max(absolute, pre - regression)
    print("pass" if post + epsilon >= floor else "fail-ais")
PY
}

#!/bin/sh
set -u

REPO_ROOT=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
. "$REPO_ROOT/scripts/lib/apollo-deploy-health.sh"

TESTS=0
FAILED=0

check() {
    description=$1
    expected=$2
    shift 2
    TESTS=$((TESTS + 1))
    actual=$(apollo_deploy_health_verdict "$@")
    if [ "$actual" != "$expected" ]; then
        echo "not ok - $description: expected '$expected', got '$actual'" >&2
        FAILED=$((FAILED + 1))
    else
        echo "ok - $description"
    fi
}

# Arguments after the expected verdict:
# pre_ais post_ais cycles failures last_error ais_mature
check "fresh AIS regression does not reject a healthy daemon" \
    pass-warming 83.91 80.11 834 0 None 0
check "zero AIS is tolerated while the daemon is still warming" \
    pass-warming 83.91 0.0 834 0 None 0
check "mature AIS regression remains a health failure" \
    fail-ais 83.91 80.11 3000 0 None 1
check "mature AIS within the regression budget passes" \
    pass 83.91 81.00 3000 0 None 1
check "daemon failures dominate AIS warmup" \
    fail-failures 83.91 83.00 834 1 None 0
check "last error dominates AIS warmup" \
    fail-last-error 83.91 83.00 834 0 timeout 0
check "no cycle progress is unhealthy" \
    fail-cycles 83.91 83.00 0 0 None 0
check "slow healthy startup can pass warming after proving progress" \
    pass-warming 83.91 83.00 420 0 None 0
check "failures cannot hide behind an immature cycle count" \
    fail-failures 83.91 83.00 2 1 None 0
check "errors cannot hide behind an immature cycle count" \
    fail-last-error 83.91 83.00 2 0 timeout 0
check "recovery baseline below absolute floor may remain close" \
    pass 74.9 74.5 3000 0 None 1
check "non-finite mature AIS is rejected" \
    fail-ais-invalid 83.91 NaN 3000 0 None 1

DIR=$(mktemp -d)
trap 'rm "$DIR/pre" "$DIR/first" "$DIR/current"; rmdir "$DIR"' EXIT
printf '%s\n' '{"daemon_epoch":1795831089295028005,"cycles":5245,"failures":0,"last_error":null}' > "$DIR/pre"
printf '%s\n' '{"daemon_epoch":1795874894454148238,"cycles":45,"failures":0,"last_error":null}' > "$DIR/first"

probe() {
    description=$1 expected=$2 payload=$3
    printf '%s\n' "$payload" > "$DIR/current"
    TESTS=$((TESTS + 1))
    actual=$(apollo_deploy_progress_verdict "$DIR/pre" "$DIR/first" "$DIR/current")
    if [ "$actual" = "$expected" ]; then
        echo "ok - $description"
    else
        echo "not ok - $description: expected '$expected', got '$actual'" >&2
        FAILED=$((FAILED + 1))
    fi
}

probe 'progress is checked in the candidate epoch' progress \
    '{"daemon_epoch":1795874894454148238,"cycles":420,"failures":0,"last_error":null}'
probe 'stalled cycles do not pass' wait-progress \
    '{"daemon_epoch":1795874894454148238,"cycles":45,"failures":0,"last_error":null}'
probe 'previous daemon cannot pass' fail-epoch \
    '{"daemon_epoch":1795831089295028005,"cycles":5400,"failures":0,"last_error":null}'
probe 'restart during verification cannot pass' fail-epoch \
    '{"daemon_epoch":1795874894454148239,"cycles":51,"failures":0,"last_error":null}'
probe 'cycle counter must not regress in the same epoch' fail-cycles \
    '{"daemon_epoch":1795874894454148238,"cycles":44,"failures":0,"last_error":null}'
probe 'missing last_error is not proof of health' fail-telemetry \
    '{"daemon_epoch":1795874894454148238,"cycles":46,"failures":0}'
probe 'daemon error aborts while waiting for progress' fail-last-error \
    '{"daemon_epoch":1795874894454148238,"cycles":45,"failures":0,"last_error":"timeout"}'
probe 'failed sample is not a slow sample' fail-telemetry '{}'
probe 'real execution failure aborts while waiting for progress' fail-failures \
    '{"daemon_epoch":1795874894454148238,"cycles":45,"failures":1,"last_error":null}'

if [ "$FAILED" -ne 0 ]; then
    echo "$FAILED of $TESTS deploy health tests failed" >&2
    exit 1
fi
echo "ok - $TESTS deploy health policy tests"

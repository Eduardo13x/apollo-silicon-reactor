#!/bin/sh
set -eu

REPO_ROOT=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
DOCTOR="$REPO_ROOT/scripts/apollo-release-doctor.sh"

help_output=$("$DOCTOR" --help)
printf '%s' "$help_output" | grep -F -- '--verify' >/dev/null
printf '%s' "$help_output" | grep -F -- '--deploy' >/dev/null

if "$DOCTOR" --auto-revert >/dev/null 2>&1; then
    echo "--auto-revert without --deploy should be rejected" >&2
    exit 1
fi

if "$DOCTOR" --unknown >/dev/null 2>&1; then
    echo "unknown options should be rejected" >&2
    exit 1
fi

grep -F -- 'apollo-deploy-gate.sh' "$DOCTOR" >/dev/null
grep -F -- 'scripts/pipeline.sh' "$DOCTOR" >/dev/null
grep -F -- 'MODE=verify' "$DOCTOR" >/dev/null
grep -F -- 'MODE=deploy' "$DOCTOR" >/dev/null
grep -F -- 'AUTO_REVERT=0' "$DOCTOR" >/dev/null

echo "ok - release doctor is verify-first and deploy is explicit"

#!/usr/bin/env bash
# Verify Apollo release readiness; deployment is opt-in and delegated to the
# existing guarded deploy gate so build, snapshot, rollback, and health policy
# remain centralized.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
source scripts/hardware-build-profile.sh

MODE=verify
AUTO_REVERT=0
REPORT="${APOLLO_RELEASE_DOCTOR_REPORT:-/tmp/apollo-release-doctor-$(date -u +%Y%m%dT%H%M%SZ).log}"

usage() {
  sed -n '1,14p' "$0" | sed 's/^# \{0,1\}//'
  cat <<'EOF'

Usage:
  ./scripts/apollo-release-doctor.sh [--verify] [--report PATH]
  ./scripts/apollo-release-doctor.sh --deploy [--auto-revert] [--report PATH]

--verify is the default and never deploys or invokes sudo.
--deploy explicitly invokes the guarded deploy gate and its post-deploy health check.
--auto-revert is accepted only with --deploy.
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --verify) MODE=verify; shift ;;
    --deploy) MODE=deploy; shift ;;
    --auto-revert) AUTO_REVERT=1; shift ;;
    --report) REPORT="${2:?--report needs a path}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown flag: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [ "$AUTO_REVERT" = 1 ] && [ "$MODE" != deploy ]; then
  echo "--auto-revert requires --deploy" >&2
  exit 2
fi

mkdir -p "$(dirname "$REPORT")"
RUN_LOG="$(mktemp -t apollo-release-doctor.XXXXXX)"
trap 'rm -f "$RUN_LOG"' EXIT
exec > >(tee -a "$REPORT" "$RUN_LOG") 2>&1

stage_failure() {
  local rc="$1"
  local stage="unknown"
  if grep -q '\[gate-3\]' "$RUN_LOG"; then
    stage="post-deploy-health"
  elif grep -q '\[deploy\]' "$RUN_LOG"; then
    stage="root-deploy"
  elif grep -q '\[gate-2\]' "$RUN_LOG"; then
    stage="live-baseline"
  elif grep -q '═══ 2/4 TEST\|parallel workspace tests failed\|test result: FAILED' "$RUN_LOG"; then
    stage="tests-or-clippy"
  elif grep -q '═══ 1/4 BUILD\|build failed\|error: could not compile' "$RUN_LOG"; then
    stage="build"
  fi
  echo "APOLLO_DOCTOR_RESULT=failed"
  echo "APOLLO_DOCTOR_STAGE=$stage"
  echo "APOLLO_DOCTOR_EXIT=$rc"
  echo "APOLLO_DOCTOR_REPORT=$REPORT"
}

echo "Apollo release doctor"
echo "repo=$REPO_ROOT"
echo "branch=$(git branch --show-current 2>/dev/null || printf unknown)"
echo "build_profile=$APOLLO_BUILD_PROFILE"
echo "mode=$MODE"
echo "report=$REPORT"
echo "started_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)"

if [ "$MODE" = deploy ]; then
  args=()
  [ "$AUTO_REVERT" = 1 ] && args+=(--auto-revert)
  status=0
  "$REPO_ROOT/scripts/apollo-deploy-gate.sh" "${args[@]}" || status=$?
  if [ "$status" -ne 0 ]; then
    stage_failure "$status"
    exit "$status"
  fi
  echo "APOLLO_DOCTOR_RESULT=deployed-and-verified"
  echo "APOLLO_DOCTOR_STAGE=post-deploy-health-pass"
  echo "APOLLO_DOCTOR_REPORT=$REPORT"
  exit 0
fi

echo "[verify] running full pipeline without deploy"
status=0
"$REPO_ROOT/scripts/pipeline.sh" --skip-deploy || status=$?
if [ "$status" -ne 0 ]; then
  stage_failure "$status"
  exit "$status"
fi

if ! apollo_verify_build_manifest; then
  echo "[verify] build manifest mismatch or missing"
  echo "APOLLO_DOCTOR_RESULT=failed"
  echo "APOLLO_DOCTOR_STAGE=build-manifest"
  echo "APOLLO_DOCTOR_EXIT=1"
  echo "APOLLO_DOCTOR_REPORT=$REPORT"
  exit 1
fi

artifacts=(
  "$APOLLO_RELEASE_DIR/apollo-optimizerd"
  "$APOLLO_RELEASE_DIR/apollo-optimizerctl"
  "$APOLLO_RELEASE_DIR/apollo-context-agent"
  "$APOLLO_RELEASE_DIR/apollo-web-bridge"
  "$REPO_ROOT/models/apollo-temporal-v1.mlmodel"
  "$REPO_ROOT/scripts/com.eduardocortez.apollo-context-agent.plist"
)
for artifact in "${artifacts[@]}"; do
  if [ ! -s "$artifact" ]; then
    echo "[verify] missing or empty release artifact: $artifact"
    echo "APOLLO_DOCTOR_RESULT=failed"
    echo "APOLLO_DOCTOR_STAGE=artifact-check"
    echo "APOLLO_DOCTOR_EXIT=1"
    echo "APOLLO_DOCTOR_REPORT=$REPORT"
    exit 1
  fi
  printf '[verify] artifact ok: %s (%s bytes)\n' "$artifact" "$(wc -c < "$artifact" | tr -d ' ')"
done

if ! git diff --check; then
  echo "APOLLO_DOCTOR_RESULT=failed"
  echo "APOLLO_DOCTOR_STAGE=diff-check"
  echo "APOLLO_DOCTOR_EXIT=1"
  echo "APOLLO_DOCTOR_REPORT=$REPORT"
  exit 1
fi

echo "APOLLO_DOCTOR_RESULT=verified-no-deploy"
echo "APOLLO_DOCTOR_STAGE=build-tests-artifacts-diff-pass"
echo "APOLLO_DOCTOR_REPORT=$REPORT"

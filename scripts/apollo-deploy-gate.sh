#!/usr/bin/env bash
# apollo-deploy-gate.sh — Disciplined daemon deploy with adversarial-test guard.
#
# Per NotebookLM verdict (2026-05-16): a "pre-deploy gate" without
# mechanical verification falls into the same tautology trap as the
# F1-F7 shadow-mode (commit 1198c73). This script enforces three gates
# before allowing the launchctl bootstrap:
#
#   GATE 1 — TEST EVIDENCE: the HEAD commit (or staged diff) must
#            add/modify at least one #[test] item. The "Disobedience
#            Rule" from CLAUDE.md says: write the failing test FIRST.
#            We cannot mechanically prove it failed, but we can refuse
#            to deploy if there is literally no test diff at all.
#
#   GATE 2 — PRE-SNAPSHOT: capture runtime_metrics.json + cycle count
#            before swapping the binary. Used for post-deploy diff.
#
#   GATE 3 — POST-SNAPSHOT (starting 90s after restart): verify cycle
#            progress in the new daemon epoch, with zero failures/errors.
#            Compare AIS only after maturity; before that, report pass-warming.
#            On actual failure, print the exact scoped rollback command.
#            Rollback runs only when --auto-revert was explicitly requested.
#
# Usage:
#   ./scripts/apollo-deploy-gate.sh                      # full guarded deploy
#   ./scripts/apollo-deploy-gate.sh --skip-test-check    # explicit override
#                                                       # (logged loudly)
#   ./scripts/apollo-deploy-gate.sh --dry-run            # gates only, no deploy
#   ./scripts/apollo-deploy-gate.sh --auto-revert         # deploy; rollback on failure
# SECURITY: deployment crosses a root trust boundary. Do not configure a
# NOPASSWD sudoers rule for the helper: arbitrary root daemon installation is
# equivalent to root code execution. The commands below intentionally use
# normal `sudo`, which may prompt for authentication.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
source scripts/hardware-build-profile.sh
source scripts/lib/apollo-deploy-health.sh
BINARY_SRC="$APOLLO_RELEASE_DIR/apollo-optimizerd"
BINARY_CTL_SRC="$APOLLO_RELEASE_DIR/apollo-optimizerctl"
CONTEXT_AGENT_SRC="$APOLLO_RELEASE_DIR/apollo-context-agent"
WEB_BRIDGE_SRC="$APOLLO_RELEASE_DIR/apollo-web-bridge"
COREML_MODEL_SRC="$REPO_ROOT/models/apollo-temporal-v1.mlmodel"
CONTEXT_PLIST_SRC="$REPO_ROOT/scripts/com.eduardocortez.apollo-context-agent.plist"
INSTALLED_CTL="/usr/local/bin/apollo-optimizerctl"
DEPLOYER="/usr/local/sbin/apollo-deploy"

AIS_ABSOLUTE_FLOOR=75.0
AIS_MAX_REGRESSION=3.0
AIS_BELOW_FLOOR_TOLERANCE=0.5
# JSON floating-point scores can straddle an exact decimal boundary by a few
# thousandths. Keep the policy at three points and permit only 0.01 numeric
# comparison slack; failures, last_error, and cycle progress remain exact.
AIS_COMPARISON_EPSILON=0.01
AIS_MATURE_CYCLES=3000
SKIP_TEST_CHECK=0
DRY_RUN=0
AUTO_REVERT=0
EXPECTED_HEAD=""
EXPECTED_DAEMON_SHA=""
EXPECTED_CTL_SHA=""
EXPECTED_AGENT_SHA=""
EXPECTED_WEB_BRIDGE_SHA=""
EXPECTED_MODEL_SHA=""
EXPECTED_PLIST_SHA=""
while [ $# -gt 0 ]; do
  case "$1" in
    --skip-test-check) SKIP_TEST_CHECK=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    # Deploy without a readable baseline. gate-3 then checks only the
    # absolute AIS floor, not regression against the previous build.
    --no-baseline) ACCEPT_NO_BASELINE=1; shift ;;
    --auto-revert) AUTO_REVERT=1; shift ;;
    --expected-head) EXPECTED_HEAD="${2:?--expected-head needs a SHA}"; shift 2 ;;
    --expected-daemon-sha) EXPECTED_DAEMON_SHA="${2:?--expected-daemon-sha needs a SHA-256}"; shift 2 ;;
    --expected-ctl-sha) EXPECTED_CTL_SHA="${2:?--expected-ctl-sha needs a SHA-256}"; shift 2 ;;
    --expected-agent-sha) EXPECTED_AGENT_SHA="${2:?--expected-agent-sha needs a SHA-256}"; shift 2 ;;
    --expected-web-bridge-sha) EXPECTED_WEB_BRIDGE_SHA="${2:?--expected-web-bridge-sha needs a SHA-256}"; shift 2 ;;
    --expected-model-sha) EXPECTED_MODEL_SHA="${2:?--expected-model-sha needs a SHA-256}"; shift 2 ;;
    --expected-plist-sha) EXPECTED_PLIST_SHA="${2:?--expected-plist-sha needs a SHA-256}"; shift 2 ;;
    -h|--help)
      grep -E '^#( |$)' "$0" | sed 's/^# \{0,1\}//'
      exit 0 ;;
    *) echo "unknown flag: $1" >&2; exit 2 ;;
  esac
done

red()   { printf "\033[31m%s\033[0m\n" "$*"; }
green() { printf "\033[32m%s\033[0m\n" "$*"; }
yellow(){ printf "\033[33m%s\033[0m\n" "$*"; }

sha256_file() {
  /usr/bin/shasum -a 256 "$1" | /usr/bin/awk '{print $1}'
}

valid_hex_length() {
  local value="$1" length="$2"
  [ "${#value}" -eq "$length" ] || return 1
  case "$value" in *[!0-9a-fA-F]*) return 1 ;; esac
  return 0
}

extract_backup_path() {
  printf '%s\n' "$1" | awk '
    /^APOLLO_BACKUP_PATH=\/var\/lib\/apollo\/backups\/deploy-/ {
      sub(/^APOLLO_BACKUP_PATH=/, ""); path=$0
    }
    /^backup_path=\/var\/lib\/apollo\/backups\/deploy-/ {
      sub(/^backup_path=/, ""); path=$0
    }
    /^Apollo deployed; backup: \/var\/lib\/apollo\/backups\/deploy-/ {
      sub(/^Apollo deployed; backup: /, ""); path=$0
    }
    /^deploy failed; rollback: .* rollback \/var\/lib\/apollo\/backups\/deploy-/ {
      path=$NF
    }
    END { if (path != "") print path }
  '
}

backup_path_valid() {
  case "$1" in
    /var/lib/apollo/backups/deploy-*) ;;
    *) return 1 ;;
  esac
  local leaf="${1#/var/lib/apollo/backups/deploy-}"
  [ -n "$leaf" ] || return 1
  case "$leaf" in
    *..*|*/*|*[!A-Za-z0-9_-]*) return 1 ;;
  esac
  return 0
}

emit_rollback_record() {
  printf 'APOLLO_BACKUP_PATH=%s\n' "$BACKUP_PATH"
  printf 'APOLLO_ROLLBACK_COMMAND=sudo %s rollback %s\n' "$DEPLOYER" "$BACKUP_PATH"
}

handle_failure_rollback() {
  local reason="$1"
  if [ -z "${BACKUP_PATH:-}" ] || ! backup_path_valid "$BACKUP_PATH"; then
    red "[rollback] unavailable: no valid scoped backup path was captured."
    printf 'APOLLO_ROLLBACK_STATUS=unavailable\n'
    return 0
  fi

  emit_rollback_record
  if [ "$AUTO_REVERT" != "1" ]; then
    yellow "[rollback] paused after $reason; --auto-revert was not requested."
    yellow "[rollback] exact command: sudo $DEPLOYER rollback $BACKUP_PATH"
    printf 'APOLLO_ROLLBACK_STATUS=not-requested\n'
    return 0
  fi

  yellow "[rollback] $reason; executing the explicitly approved scoped rollback."
  local rollback_output rollback_status
  set +e
  rollback_output=$(sudo "$DEPLOYER" rollback "$BACKUP_PATH" 2>&1)
  rollback_status=$?
  set -e
  printf '%s\n' "$rollback_output"
  if [ "$rollback_status" -eq 0 ]; then
    green "[rollback] completed and verified by $DEPLOYER."
    printf 'APOLLO_ROLLBACK_STATUS=succeeded\n'
    return 0
  fi

  red "[rollback] FAILED with status $rollback_status."
  printf 'APOLLO_ROLLBACK_STATUS=failed\n'
  return 1
}

# Capture one metrics snapshot. Returns non-zero when it could not.
#
# This used to write `{}` for every failure and return success, so a snapshot
# that could not be taken was indistinguishable from a daemon reporting
# nothing. That is not a cosmetic difference: `{}` yields ais_score 0, and a
# pre-AIS of 0 sends the health verdict down its "no baseline" branch, where
# the regression check is never applied at all. A deploy that dropped AIS ten
# points would pass, because there was nothing left to say it had dropped.
capture_runtime_metrics() {
  local output_path="$1"
  local raw
  if ! raw=$(sudo "$INSTALLED_CTL" status 2>/dev/null); then
    echo '{}' > "$output_path"
    return 1
  fi
  if ! printf '%s' "$raw" \
      | python3 -c 'import json,sys
d = json.load(sys.stdin)
m = d.get("metrics")
if not isinstance(m, dict) or not m:
    raise SystemExit(1)
json.dump(m, sys.stdout)' \
      > "$output_path" 2>/dev/null; then
    echo '{}' > "$output_path"
    return 1
  fi
  return 0
}

# The gate invokes the installed helper; it does not install or update it.
reviewed_deployer_sha() {
  local installed_sha reviewed_sha
  [ -f "$DEPLOYER" ] && [ -x "$DEPLOYER" ] || return 1
  installed_sha=$(sha256_file "$DEPLOYER") || return 1
  reviewed_sha=$(sha256_file "$REPO_ROOT/scripts/apollo-deploy") || return 1
  valid_hex_length "$installed_sha" 64 && [ "$installed_sha" = "$reviewed_sha" ] || return 1
  printf '%s\n' "$installed_sha"
}

reject_deployer() {
  red "[gate-0] installed root helper differs from reviewed repository helper or could not be verified."
  red "[gate-0] stop: explicitly review/install the scoped helper first (requires authorization)."
  exit 3
}

require_pinned_deployer() {
  local current_sha
  current_sha=$(reviewed_deployer_sha) || reject_deployer
  [ "$current_sha" = "$VERIFIED_DEPLOYER_SHA" ] || reject_deployer
}

if [ "$DRY_RUN" != "1" ]; then
  VERIFIED_DEPLOYER_SHA=$(reviewed_deployer_sha) || reject_deployer
fi

# ── Gate 1: test evidence ────────────────────────────────────────────
if [ "$SKIP_TEST_CHECK" = "1" ]; then
  yellow "[gate-1] --skip-test-check set — bypassing test-diff requirement."
  yellow "[gate-1] this is logged; if you regress, it's on you."
else
  cd "$REPO_ROOT"
  # Look at staged + last-commit diff. Any line starting with '+' that
  # contains a #[test] attribute or an fn test_* signature counts.
  TEST_DIFF=$(git diff --unified=0 HEAD -- '*.rs' 2>/dev/null \
              | grep -E '^\+.*(#\[test\]|fn test_|#\[tokio::test\])' \
              || true)
  if [ -z "$TEST_DIFF" ]; then
    # Fall back to scanning the last commit alone (in case nothing is staged).
    TEST_DIFF=$(git show --unified=0 HEAD -- '*.rs' 2>/dev/null \
                | grep -E '^\+.*(#\[test\]|fn test_|#\[tokio::test\])' \
                || true)
  fi
  if [ -z "$TEST_DIFF" ]; then
    # Merge commits have no diff under `git show HEAD`. Walk the last 3
    # parent commits to surface tests added by the merged branches.
    TEST_DIFF=$(git log -3 --unified=0 -p --no-merges -- '*.rs' 2>/dev/null \
                | grep -E '^\+.*(#\[test\]|fn test_|#\[tokio::test\])' \
                | head -5 || true)
  fi
  if [ -z "$TEST_DIFF" ]; then
    red "[gate-1] FAILED: no #[test] added/modified in HEAD or staged diff."
    red "[gate-1] The Disobedience Rule (CLAUDE.md) requires a failing test"
    red "[gate-1] before the fix. Re-run with --skip-test-check to override,"
    red "[gate-1] but understand: F1-F7 shipped 7 commits without one, and"
    red "[gate-1] NotebookLM called it 'shadow-mode theater'."
    exit 1
  fi
  green "[gate-1] ok — test diff present:"
  echo "$TEST_DIFF" | head -3
fi

# A diff is evidence of intent, not evidence that the code works. Run the
# actual full workspace gate before touching the installed daemon.
"$REPO_ROOT/scripts/pipeline.sh" --skip-deploy
apollo_verify_build_manifest

# A build can take minutes; do not trust a different helper afterward.
if [ "$DRY_RUN" != "1" ]; then
  require_pinned_deployer
fi

# --risky pins the verified source and release artifacts across the pipeline.
# Direct legacy invocations may omit this tuple, but a partial tuple fails.
EXPECTED_COUNT=0
[ -n "$EXPECTED_HEAD" ] && EXPECTED_COUNT=$((EXPECTED_COUNT + 1))
[ -n "$EXPECTED_DAEMON_SHA" ] && EXPECTED_COUNT=$((EXPECTED_COUNT + 1))
[ -n "$EXPECTED_CTL_SHA" ] && EXPECTED_COUNT=$((EXPECTED_COUNT + 1))
[ -n "$EXPECTED_AGENT_SHA" ] && EXPECTED_COUNT=$((EXPECTED_COUNT + 1))
[ -n "$EXPECTED_WEB_BRIDGE_SHA" ] && EXPECTED_COUNT=$((EXPECTED_COUNT + 1))
[ -n "$EXPECTED_MODEL_SHA" ] && EXPECTED_COUNT=$((EXPECTED_COUNT + 1))
[ -n "$EXPECTED_PLIST_SHA" ] && EXPECTED_COUNT=$((EXPECTED_COUNT + 1))
if [ "$EXPECTED_COUNT" -ne 0 ] && [ "$EXPECTED_COUNT" -ne 7 ]; then
  red "[gate-1] incomplete immutable-candidate tuple."
  exit 2
fi
if [ "$EXPECTED_COUNT" -eq 7 ]; then
  valid_hex_length "$EXPECTED_HEAD" 40 || valid_hex_length "$EXPECTED_HEAD" 64 \
    || { red "[gate-1] invalid expected HEAD SHA."; exit 2; }
  valid_hex_length "$EXPECTED_DAEMON_SHA" 64 \
    || { red "[gate-1] invalid daemon SHA-256."; exit 2; }
  valid_hex_length "$EXPECTED_CTL_SHA" 64 \
    || { red "[gate-1] invalid ctl SHA-256."; exit 2; }
  valid_hex_length "$EXPECTED_AGENT_SHA" 64 \
    || { red "[gate-1] invalid context-agent SHA-256."; exit 2; }
  valid_hex_length "$EXPECTED_WEB_BRIDGE_SHA" 64 \
    || { red "[gate-1] invalid web bridge SHA-256."; exit 2; }
  valid_hex_length "$EXPECTED_MODEL_SHA" 64 \
    || { red "[gate-1] invalid Core ML model SHA-256."; exit 2; }
  valid_hex_length "$EXPECTED_PLIST_SHA" 64 \
    || { red "[gate-1] invalid context plist SHA-256."; exit 2; }
  CURRENT_HEAD=$(git -C "$REPO_ROOT" rev-parse --verify HEAD^{commit} 2>/dev/null) \
    || { red "[gate-1] cannot resolve HEAD."; exit 1; }
  [ "$CURRENT_HEAD" = "$(printf '%s' "$EXPECTED_HEAD" | tr '[:upper:]' '[:lower:]')" ] \
    || { red "[gate-1] HEAD changed after verification."; exit 1; }
  [ -z "$(git -C "$REPO_ROOT" status --porcelain 2>/dev/null)" ] \
    || { red "[gate-1] worktree changed after verification."; exit 1; }
  [ -x "$BINARY_SRC" ] && [ "$(sha256_file "$BINARY_SRC")" = "$EXPECTED_DAEMON_SHA" ] \
    || { red "[gate-1] daemon candidate changed after verification."; exit 1; }
  [ -x "$BINARY_CTL_SRC" ] && [ "$(sha256_file "$BINARY_CTL_SRC")" = "$EXPECTED_CTL_SHA" ] \
    || { red "[gate-1] ctl candidate changed after verification."; exit 1; }
  [ -x "$CONTEXT_AGENT_SRC" ] && [ "$(sha256_file "$CONTEXT_AGENT_SRC")" = "$EXPECTED_AGENT_SHA" ] \
    || { red "[gate-1] context-agent candidate changed after verification."; exit 1; }
  [ -x "$WEB_BRIDGE_SRC" ] && [ "$(sha256_file "$WEB_BRIDGE_SRC")" = "$EXPECTED_WEB_BRIDGE_SHA" ] \
    || { red "[gate-1] web bridge candidate changed after verification."; exit 1; }
  [ -f "$COREML_MODEL_SRC" ] && [ "$(sha256_file "$COREML_MODEL_SRC")" = "$EXPECTED_MODEL_SHA" ] \
    || { red "[gate-1] Core ML model candidate changed after verification."; exit 1; }
  [ -f "$CONTEXT_PLIST_SRC" ] && [ "$(sha256_file "$CONTEXT_PLIST_SRC")" = "$EXPECTED_PLIST_SHA" ] \
    || { red "[gate-1] context plist candidate changed after verification."; exit 1; }
  green "[gate-1] immutable HEAD and all six candidate hashes match the verification record."
fi

# ── Gate 2: pre-snapshot ─────────────────────────────────────────────
PRE_SNAP="/tmp/apollo_pre_snap_$$.json"
PRE_SNAP_OK=1
capture_runtime_metrics "$PRE_SNAP" || PRE_SNAP_OK=0
if [ "$PRE_SNAP_OK" = "0" ]; then
  # An unread baseline is not a baseline of zero. Carrying on would hand the
  # health verdict pre_ais=0, which is its "first deploy, nothing to compare"
  # branch - so the regression check would be skipped silently and a deploy
  # that lost ten points of AIS would pass unremarked.
  yellow "[gate-2] no pre-snapshot: the daemon did not answer."
  yellow "[gate-2] Continuing WITHOUT a baseline means gate-3 cannot detect an"
  yellow "[gate-2] AIS regression, only an absolute floor breach. Re-run once"
  yellow "[gate-2] the daemon is reachable, or pass --no-baseline to accept that."
  if [ "${ACCEPT_NO_BASELINE:-0}" != "1" ]; then
    red "[gate-2] FAILED: refusing to deploy against a baseline that was never read."
    exit 2
  fi
  yellow "[gate-2] --no-baseline given; proceeding with the absolute floor only."
fi
PRE_AIS=$(python3 -c "import json; print(json.load(open('$PRE_SNAP')).get('ais_score', 0))")
PRE_CYCLES=$(python3 -c "import json; print(json.load(open('$PRE_SNAP')).get('cycles', 0))")
PRE_FAILS=$(python3 -c "import json; print(json.load(open('$PRE_SNAP')).get('failures', 0))")
green "[gate-2] pre-snap: AIS=$PRE_AIS cycles=$PRE_CYCLES failures=$PRE_FAILS"

if [ "$DRY_RUN" = "1" ]; then
  yellow "[dry-run] not deploying. Gates 1+2 ok."
  exit 0
fi

# ── Deploy through the scoped, audited root helper ───────────────────
if [ ! -x "$BINARY_SRC" ] || [ ! -x "$BINARY_CTL_SRC" ] \
    || [ ! -x "$CONTEXT_AGENT_SRC" ] || [ ! -x "$WEB_BRIDGE_SRC" ] \
    || [ ! -f "$COREML_MODEL_SRC" ] \
    || [ ! -f "$CONTEXT_PLIST_SRC" ]; then
  red "[deploy] release fabric artifacts missing after pipeline."
  exit 3
fi
if [ ! -x "$DEPLOYER" ]; then
  red "[deploy] scoped deployer missing: $DEPLOYER"
  exit 3
fi
cp -f "$BINARY_SRC" /private/tmp/apollo-optimizerd-candidate
cp -f "$BINARY_CTL_SRC" /private/tmp/apollo-optimizerctl-candidate
cp -f "$CONTEXT_AGENT_SRC" /private/tmp/apollo-context-agent-candidate
cp -f "$WEB_BRIDGE_SRC" /private/tmp/apollo-web-bridge-candidate
cp -f "$COREML_MODEL_SRC" /private/tmp/apollo-temporal-v1.mlmodel-candidate
cp -f "$CONTEXT_PLIST_SRC" /private/tmp/com.eduardocortez.apollo-context-agent.plist-candidate
chmod 755 /private/tmp/apollo-optimizerd-candidate /private/tmp/apollo-optimizerctl-candidate \
  /private/tmp/apollo-context-agent-candidate /private/tmp/apollo-web-bridge-candidate
codesign --force --sign - /private/tmp/apollo-optimizerd-candidate
codesign --force --sign - /private/tmp/apollo-optimizerctl-candidate
codesign --force --sign - /private/tmp/apollo-context-agent-candidate
codesign --force --sign - /private/tmp/apollo-web-bridge-candidate
require_pinned_deployer
set +e
DEPLOY_OUTPUT=$(sudo "$DEPLOYER" deploy \
  "$(sha256_file /private/tmp/apollo-optimizerd-candidate)" \
  "$(sha256_file /private/tmp/apollo-optimizerctl-candidate)" \
  "$(sha256_file /private/tmp/apollo-context-agent-candidate)" \
  "$(sha256_file /private/tmp/apollo-web-bridge-candidate)" \
  "$(sha256_file /private/tmp/apollo-temporal-v1.mlmodel-candidate)" \
  "$(sha256_file /private/tmp/com.eduardocortez.apollo-context-agent.plist-candidate)" 2>&1)
DEPLOY_STATUS=$?
set -e
printf '%s\n' "$DEPLOY_OUTPUT"
BACKUP_PATH=$(extract_backup_path "$DEPLOY_OUTPUT")

if [ -n "$BACKUP_PATH" ] && ! backup_path_valid "$BACKUP_PATH"; then
  red "[deploy] deployer returned an invalid backup path."
  printf 'APOLLO_ROLLBACK_STATUS=unavailable\n'
  exit 3
fi

if [ "$DEPLOY_STATUS" -ne 0 ]; then
  red "[deploy] scoped deployer failed with status $DEPLOY_STATUS."
  if ! handle_failure_rollback "deployer failure"; then
    exit 5
  fi
  exit "$DEPLOY_STATUS"
fi

if [ -z "$BACKUP_PATH" ]; then
  red "[deploy] deployer succeeded without a machine-readable backup path."
  printf 'APOLLO_ROLLBACK_STATUS=unavailable\n'
  exit 3
fi
emit_rollback_record
printf 'APOLLO_ROLLBACK_STATUS=armed\n'
if ! "$REPO_ROOT/scripts/install-webflow-extension.sh"; then
  yellow "[deploy] browser native-host manifests were not installed; universal NetworkFlow remains active."
fi

# ── Gate 3: post-snapshot 90s window ─────────────────────────────────
yellow "[gate-3] sleeping 90s for daemon to stabilize before health check..."
sleep 90
POST_SNAP="/tmp/apollo_post_snap_$$.json"
FIRST_POST_SNAP="/tmp/apollo_first_post_snap_$$.json"
capture_runtime_metrics "$FIRST_POST_SNAP" || true
cp "$FIRST_POST_SNAP" "$POST_SNAP"
PROGRESS_VERDICT=$(apollo_deploy_progress_verdict "$PRE_SNAP" "$FIRST_POST_SNAP" "$POST_SNAP")
WAITED=0
while [ "$PROGRESS_VERDICT" = "wait-progress" ] && [ "$WAITED" -lt 90 ]; do
  yellow "[gate-3] verifying same-epoch cycle progress — waiting 30s (waited ${WAITED}s)..."
  sleep 30
  WAITED=$((WAITED + 30))
  capture_runtime_metrics "$POST_SNAP" || true
  PROGRESS_VERDICT=$(apollo_deploy_progress_verdict "$PRE_SNAP" "$FIRST_POST_SNAP" "$POST_SNAP")
done
if [ "$PROGRESS_VERDICT" = "wait-progress" ]; then
  PROGRESS_VERDICT=fail-no-progress
fi
POST_AIS=$(python3 -c "import json; print(json.load(open('$POST_SNAP')).get('ais_score', 0))")
POST_FAILS=$(python3 -c "import json; print(json.load(open('$POST_SNAP')).get('failures', 0))")
POST_ERR=$(python3 -c "import json; print(json.load(open('$POST_SNAP')).get('last_error', None))")
POST_CYCLES=$(python3 -c "import json; print(json.load(open('$POST_SNAP')).get('cycles', 0))")
AIS_MATURE=0
[ "$POST_CYCLES" -ge "$AIS_MATURE_CYCLES" ] && AIS_MATURE=1

echo "[gate-3] post-snap: AIS=$POST_AIS cycles=$POST_CYCLES failures=$POST_FAILS last_error=$POST_ERR"

# Verdict. Export policy constants so the pure helper and this gate cannot
# drift apart.
export APOLLO_AIS_ABSOLUTE_FLOOR="$AIS_ABSOLUTE_FLOOR"
export APOLLO_AIS_MAX_REGRESSION="$AIS_MAX_REGRESSION"
export APOLLO_AIS_BELOW_FLOOR_TOLERANCE="$AIS_BELOW_FLOOR_TOLERANCE"
export APOLLO_AIS_COMPARISON_EPSILON="$AIS_COMPARISON_EPSILON"
HEALTH_VERDICT="$PROGRESS_VERDICT"
if [ "$PROGRESS_VERDICT" = "progress" ]; then
  HEALTH_VERDICT=$(apollo_deploy_health_verdict \
    "$PRE_AIS" "$POST_AIS" "$POST_CYCLES" "$POST_FAILS" "$POST_ERR" "$AIS_MATURE")
fi

if [ "$HEALTH_VERDICT" = "pass" ] || [ "$HEALTH_VERDICT" = "pass-warming" ]; then
  green "[gate-3] PASS — health=$HEALTH_VERDICT failures=0 error=None cycles progressing AIS=$POST_AIS"
  green "[deploy] success."
  exit 0
fi

red "[gate-3] FAILED post-deploy sanity:"
red "         verdict=$HEALTH_VERDICT AIS=$POST_AIS mature=$AIS_MATURE"
red "         failures=$POST_FAILS (must be 0)"
red "         last_error=$POST_ERR (must be None)"
red "         cycles=$POST_CYCLES (must be > 0)"
yellow "[suggest] rollback options (review BEFORE running):"
yellow "  1. git revert HEAD && rerun this script"
yellow "  2. restore the backup created by $DEPLOYER"
yellow "[suggest] capture the diff for post-mortem before rollback:"
yellow "  cp $PRE_SNAP /tmp/incident_pre.json"
yellow "  cp $POST_SNAP /tmp/incident_post.json"
if ! handle_failure_rollback "post-deploy health failure"; then
  exit 5
fi
exit 4

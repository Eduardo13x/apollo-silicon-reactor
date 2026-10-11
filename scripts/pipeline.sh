#!/bin/bash
# ══════════════════════════════════════════════════════════════════════════════
# Apollo Pipeline — Build → Test → Deploy → Verify
# ══════════════════════════════════════════════════════════════════════════════
# Usage: ./scripts/pipeline.sh [--skip-test] [--skip-deploy]
#
# SECURITY: the deploy step crosses into root. Do not grant this helper a
# NOPASSWD sudoers rule; arbitrary root daemon installation is root code
# execution. Normal `sudo` is intentional and may prompt for authentication.
#
# Exit codes:
#   0 = all green
#   1 = build failed
#   2 = tests failed
#   3 = deploy failed
#   4 = daemon not cycling
set -euo pipefail

SKIP_TEST=false
SKIP_DEPLOY=false
for arg in "$@"; do
    case "$arg" in
        --skip-test) SKIP_TEST=true ;;
        --skip-deploy) SKIP_DEPLOY=true ;;
        *) echo "unknown flag: $arg" >&2; exit 2 ;;
    esac
done

cd "$(dirname "$0")/.."
source scripts/hardware-build-profile.sh

CARGO_BIN="$(command -v cargo || true)"
if [ -z "$CARGO_BIN" ]; then
    fail_path="${HOME}/.cargo/bin/cargo"
    if [ -x "$fail_path" ]; then
        CARGO_BIN="$fail_path"
    else
        echo "cargo not found in PATH or $fail_path" >&2
        exit 1
    fi
fi
# Direct test binaries are not launched by Cargo, so they do not inherit
# CARGO or a toolchain directory on PATH. Isolated RSI compiles need both.
export CARGO="$CARGO_BIN"
cargo_dir="$(dirname "$CARGO_BIN")"
case ":${PATH}:" in
    *":${cargo_dir}:"*) ;;
    *) export PATH="${cargo_dir}:${PATH}" ;;
esac

# Capture a deterministic report without Bash process substitution. Hardened
# macOS runners may deny /dev/fd even though `>(tee ...)` parsed successfully.
REPORT="/tmp/apollo-pipeline-report.txt"
exec 3>&1
report_and_exit() {
    status=$?
    trap - EXIT
    apollo_release_build_lock
    cat "$REPORT" >&3
    exit "$status"
}
trap report_and_exit EXIT
exec >"$REPORT" 2>&1
chmod 644 "$REPORT"
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

ok()   { echo -e "  ${GREEN}✓${NC} $1"; }
fail() { echo -e "  ${RED}✗${NC} $1"; }
warn() { echo -e "  ${YELLOW}⚠${NC} $1"; }

TOTAL_START=$(date +%s)

# ── 1. BUILD ─────────────────────────────────────────────────────────────────
echo "═══ 1/4 BUILD ═══"
BUILD_STATUS=0
BUILD_OUT=$(./scripts/build-release.sh 2>&1) || BUILD_STATUS=$?
if [ "$BUILD_STATUS" -eq 0 ]; then
    apollo_verify_build_manifest
    printf '%s\n' "$BUILD_OUT" | tail -3
    ok "cargo build --workspace --bins --release ($APOLLO_BUILD_PROFILE)"
else
    printf '%s\n' "$BUILD_OUT" | tail -80
    fail "build failed"
    exit 1
fi

# ── 2. TEST ──────────────────────────────────────────────────────────────────
echo ""
echo "═══ 2/4 TEST ═══"
if $SKIP_TEST; then
    warn "skipped (--skip-test)"
else
    # Hold the shared build lane through compilation and artifact preparation.
    # build-release.sh has already released its own lock at this point.
    apollo_acquire_build_lock
    TEST_CARGO_CONFIG_ARGS=()
    if [ "$APOLLO_UNAME" = Darwin ]; then
        TEST_RUNNER_CONFIG="$(python3 -c 'import json, sys; print("target." + json.dumps("cfg(target_os = \"macos\")") + ".runner=" + json.dumps(["/bin/bash", sys.argv[1]]))' "$APOLLO_SOURCE_ROOT/scripts/run-test-executable.sh")"
        TEST_CARGO_CONFIG_ARGS=(--config "$TEST_RUNNER_CONFIG")
    fi
    # Clippy
    CLIPPY_STATUS=0
    CLIPPY_OUT=$("$CARGO_BIN" clippy --workspace --all-targets --message-format=short ${APOLLO_CARGO_FEATURE_ARGS[@]+"${APOLLO_CARGO_FEATURE_ARGS[@]}"} 2>&1) \
      || CLIPPY_STATUS=$?
    CLIPPY_WARNS=$(printf '%s\n' "$CLIPPY_OUT" | grep -c 'warning:' || true)
    if grep -q 'target-cpu=native' .cargo/config.toml; then
        fail "portable builds must not use target-cpu=native"
        exit 2
    fi
    if [ "$CLIPPY_STATUS" -ne 0 ]; then
        printf '%s\n' "$CLIPPY_OUT" | tail -40
        fail "clippy failed (exit=$CLIPPY_STATUS)"
        exit 2
    elif [ "$CLIPPY_WARNS" -eq 0 ]; then
        ok "clippy clean"
    else
        warn "clippy: $CLIPPY_WARNS warnings (technical debt, command succeeded)"
    fi

    # Daemon E2E stays in its own step: those tests share one Unix socket.
    # Bound compilation/test overlap on memory-constrained hosts. The recorded
    # acceleration test SIGKILLs were Code Signature Invalid, not evidence of
    # Jetsam; both paths use the signature-aware runner below.
    PHYS_BYTES="$(sysctl -n hw.memsize)"
    TEST_LOG="$(mktemp)"
    for script_test in apollo-check-test.py test-artifact-selection-test.py; do
        if ! python3 "$APOLLO_SOURCE_ROOT/tests/scripts/$script_test" >>"$TEST_LOG" 2>&1; then
            tail -80 "$TEST_LOG"
            fail "pipeline contract failed: $script_test"
            exit 2
        fi
    done
    # adaptive-multicore is a feature of apollo-optimizer only. Passing it
    # to `cargo test -p apollo-engine` makes Cargo exit 101 before any test.
    # Compile with --no-run before preparing and executing the test artifact.
    run_one_test() {
        local pkg="$1"
        shift
        local status=0
        local feature_args=()
        local doctest=0
        local arg jsonf exef py_status exe
        if [ "$pkg" = "apollo-optimizer" ]; then
            feature_args=(${APOLLO_CARGO_FEATURE_ARGS[@]+"${APOLLO_CARGO_FEATURE_ARGS[@]}"})
        fi
        for arg in "$@"; do
            if [ "$arg" = "--doc" ]; then
                doctest=1
            fi
        done
        if [ "$doctest" -eq 1 ]; then
            "$CARGO_BIN" test ${TEST_CARGO_CONFIG_ARGS[@]+"${TEST_CARGO_CONFIG_ARGS[@]}"} -j1 -p "$pkg" "$@" ${feature_args[@]+"${feature_args[@]}"} -- --skip e2e_ --test-threads=1 >>"$TEST_LOG" 2>&1 || status=$?
            if [ "$status" -ne 0 ]; then
                tail -50 "$TEST_LOG"
                fail "cargo test -p $pkg $* (exit=$status)"
                exit 2
            fi
            return 0
        fi
        jsonf="$(mktemp)"
        "$CARGO_BIN" test ${TEST_CARGO_CONFIG_ARGS[@]+"${TEST_CARGO_CONFIG_ARGS[@]}"} -j1 -p "$pkg" "$@" ${feature_args[@]+"${feature_args[@]}"} --no-run --message-format=json >"$jsonf" 2>>"$TEST_LOG" || status=$?
        if [ "$status" -ne 0 ]; then
            cat "$jsonf" >>"$TEST_LOG"
            tail -50 "$TEST_LOG"
            rm -f "$jsonf"
            fail "cargo test -p $pkg $* --no-run (exit=$status)"
            exit 2
        fi
        exef="$(mktemp)"
        py_status=0
        python3 "$APOLLO_SOURCE_ROOT/scripts/list-test-executables.py" "$jsonf" >"$exef" || py_status=$?
        rm -f "$jsonf"
        if [ "$py_status" -ne 0 ]; then
            rm -f "$exef"
            fail "no test executable for cargo test -p $pkg $*"
            exit 2
        fi
        while IFS= read -r exe; do
            [ -n "$exe" ] || continue
            status=0
            /bin/bash "$APOLLO_SOURCE_ROOT/scripts/run-test-executable.sh" "$exe" --skip e2e_ --test-threads=1 >>"$TEST_LOG" 2>&1 || status=$?
            if [ "$status" -ne 0 ]; then
                tail -50 "$TEST_LOG"
                rm -f "$exef"
                fail "run $exe (exit=$status)"
                exit 2
            fi
        done <"$exef"
        rm -f "$exef"
    }
    if [ "$PHYS_BYTES" -le 17179869184 ]; then
        run_one_test apollo-engine --lib
        run_one_test apollo-engine --doc
        for test_src in "$APOLLO_SOURCE_ROOT"/crates/apollo-engine/tests/*.rs; do
            run_one_test apollo-engine --test "$(basename "$test_src" .rs)"
        done
        # Prepare and execute each binary independently in the bounded lane.
        if [ -f "$APOLLO_SOURCE_ROOT/src/main.rs" ]; then
            run_one_test apollo-optimizer --bin apollo-optimizer
        fi
        for bin_src in "$APOLLO_SOURCE_ROOT"/src/bin/*.rs "$APOLLO_SOURCE_ROOT"/src/bin/*/main.rs; do
            [ -f "$bin_src" ] || continue
            case "$bin_src" in
                */main.rs) bin_name="$(basename "$(dirname "$bin_src")")" ;;
                *) bin_name="$(basename "$bin_src" .rs)" ;;
            esac
            run_one_test apollo-optimizer --bin "$bin_name"
        done
        run_one_test apollo-optimizer --doc
        for test_src in "$APOLLO_SOURCE_ROOT"/tests/*.rs; do
            test_name="$(basename "$test_src" .rs)"
            case "$test_name" in
                e2e_*) continue ;;
            esac
            run_one_test apollo-optimizer --test "$test_name"
        done
        TEST_OUT="$(cat "$TEST_LOG")"
    else
        TEST_STATUS=0
        TEST_OUT=$("$CARGO_BIN" test ${TEST_CARGO_CONFIG_ARGS[@]+"${TEST_CARGO_CONFIG_ARGS[@]}"} --workspace --quiet ${APOLLO_CARGO_FEATURE_ARGS[@]+"${APOLLO_CARGO_FEATURE_ARGS[@]}"} -- --skip e2e_ 2>&1) \
          || TEST_STATUS=$?
        if [ "$TEST_STATUS" -ne 0 ]; then
            printf '%s\n' "$TEST_OUT" | tail -80
            fail "parallel workspace tests failed (exit=$TEST_STATUS)"
            exit 2
        fi
    fi

    E2E_STATUS=0
    E2E_OUT=$("$CARGO_BIN" test ${TEST_CARGO_CONFIG_ARGS[@]+"${TEST_CARGO_CONFIG_ARGS[@]}"} --test e2e_dry_run --quiet ${APOLLO_CARGO_FEATURE_ARGS[@]+"${APOLLO_CARGO_FEATURE_ARGS[@]}"} -- --test-threads=1 2>&1) \
      || E2E_STATUS=$?
    if [ "$E2E_STATUS" -ne 0 ]; then
        printf '%s\n' "$E2E_OUT" | tail -80
        fail "serial daemon E2E tests failed (exit=$E2E_STATUS)"
        exit 2
    fi

    TEST_PASS=$(printf '%s\n%s\n' "$TEST_OUT" "$E2E_OUT" \
      | awk '/test result: ok/ { for (i=1; i<=NF; i++) if ($i == "passed;") total += $(i-1) } END { print total+0 }')
    ok "workspace tests: $TEST_PASS passed (parallel core + serial daemon E2E)"
    apollo_release_build_lock
fi

# ── 3. DEPLOY ────────────────────────────────────────────────────────────────
echo ""
echo "═══ 3/4 DEPLOY ═══"
RESTART_BASELINE=0
if $SKIP_DEPLOY; then
    warn "skipped (--skip-deploy)"
else
    DEPLOYER="/usr/local/sbin/apollo-deploy"
    sudo install -o root -g wheel -m 0755 "$APOLLO_SOURCE_ROOT/scripts/apollo-deploy" "$DEPLOYER"
    [ "$(apollo_sha256_file "$DEPLOYER")" = \
        "$(apollo_sha256_file "$APOLLO_SOURCE_ROOT/scripts/apollo-deploy")" ] \
        || { fail "scoped deployer install verification failed"; exit 3; }
    RESTART_BASELINE=$(grep -c 'predictive-agent: loaded' /var/log/apollo-optimizer.err.log 2>/dev/null || true)
    RESTART_BASELINE=${RESTART_BASELINE:-0}
    apollo_verify_build_manifest
    cp -f "$APOLLO_RELEASE_DIR/apollo-optimizerd" /private/tmp/apollo-optimizerd-candidate
    cp -f "$APOLLO_RELEASE_DIR/apollo-optimizerctl" /private/tmp/apollo-optimizerctl-candidate
    cp -f "$APOLLO_RELEASE_DIR/apollo-context-agent" /private/tmp/apollo-context-agent-candidate
    cp -f "$APOLLO_RELEASE_DIR/apollo-web-bridge" /private/tmp/apollo-web-bridge-candidate
    cp -f "$APOLLO_SOURCE_ROOT/models/apollo-temporal-v1.mlmodel" /private/tmp/apollo-temporal-v1.mlmodel-candidate
    cp -f "$APOLLO_SOURCE_ROOT/scripts/com.eduardocortez.apollo-context-agent.plist" \
        /private/tmp/com.eduardocortez.apollo-context-agent.plist-candidate
    chmod 755 /private/tmp/apollo-optimizerd-candidate /private/tmp/apollo-optimizerctl-candidate \
        /private/tmp/apollo-context-agent-candidate /private/tmp/apollo-web-bridge-candidate
    codesign --force --sign - /private/tmp/apollo-optimizerd-candidate
    codesign --force --sign - /private/tmp/apollo-optimizerctl-candidate
    codesign --force --sign - /private/tmp/apollo-context-agent-candidate
    codesign --force --sign - /private/tmp/apollo-web-bridge-candidate
    sudo "$DEPLOYER" deploy \
        "$(apollo_sha256_file /private/tmp/apollo-optimizerd-candidate)" \
        "$(apollo_sha256_file /private/tmp/apollo-optimizerctl-candidate)" \
        "$(apollo_sha256_file /private/tmp/apollo-context-agent-candidate)" \
        "$(apollo_sha256_file /private/tmp/apollo-web-bridge-candidate)" \
        "$(apollo_sha256_file /private/tmp/apollo-temporal-v1.mlmodel-candidate)" \
        "$(apollo_sha256_file /private/tmp/com.eduardocortez.apollo-context-agent.plist-candidate)"
    "$APOLLO_SOURCE_ROOT/scripts/install-webflow-extension.sh"
    ok "scoped deploy completed with backup + launchd verification"
fi

# ── 4. VERIFY ────────────────────────────────────────────────────────────────
echo ""
echo "═══ 4/4 VERIFY ═══"
if $SKIP_DEPLOY; then
    warn "skipped (no deploy)"
else
    echo "  waiting 15s for daemon..."
    sleep 15

    # Check process
    DAEMON_PID=$(pgrep -x apollo-optimizerd 2>/dev/null | head -1)
    if [ -n "$DAEMON_PID" ]; then
        DAEMON_USER=$(ps -o user= -p "$DAEMON_PID" 2>/dev/null)
        ok "process alive: PID=$DAEMON_PID user=$DAEMON_USER"
    else
        fail "daemon not running"
        echo ""
        echo "── STDERR ──"
        tail -20 /var/log/apollo-optimizer.err.log 2>/dev/null
        echo ""
        echo "── STDOUT ──"
        tail -10 /var/log/apollo-optimizer.out.log 2>/dev/null
        exit 4
    fi

    # Check cycling
    STATUS=$(/usr/local/bin/apollo-optimizerctl status 2>/dev/null || echo '{}')
    CYCLES=$(echo "$STATUS" | grep -oE '"cycles": [0-9]+' | grep -oE '[0-9]+' || echo 0)
    LAST_CYCLE=$(echo "$STATUS" | grep -oE '"last_cycle_at": "[^"]+"' | cut -d'"' -f4 || echo "unknown")
    PRESSURE=$(echo "$STATUS" | grep -oE '"memory_pressure": [0-9.]+' | grep -oE '[0-9.]+' || echo "?")
    URGENCY=$(echo "$STATUS" | grep -oE '"si_urgency": [0-9.]+' | grep -oE '[0-9.]+' || echo "?")

    if [ "$CYCLES" -gt 0 ]; then
        ok "cycling: $CYCLES cycles"
        ok "last_cycle: $LAST_CYCLE"
        ok "pressure: $PRESSURE | urgency: $URGENCY"
    else
        warn "cycles=$CYCLES — may still be starting up"
        echo ""
        echo "── STDERR ──"
        tail -20 /var/log/apollo-optimizer.err.log 2>/dev/null
        echo ""
        echo "── STDOUT ──"
        tail -10 /var/log/apollo-optimizer.out.log 2>/dev/null
    fi

    # Check for crash loop
    ERR_LINES=$(wc -l < /var/log/apollo-optimizer.err.log 2>/dev/null || echo 0)
    RESTART_TOTAL=$(grep -c 'predictive-agent: loaded' /var/log/apollo-optimizer.err.log 2>/dev/null || true)
    RESTART_TOTAL=${RESTART_TOTAL:-0}
    RESTART_COUNT=$((RESTART_TOTAL - RESTART_BASELINE))
    [ "$RESTART_COUNT" -lt 0 ] && RESTART_COUNT="$RESTART_TOTAL"
    if [ "$RESTART_COUNT" -gt 3 ]; then
        fail "crash loop detected: $RESTART_COUNT starts since deploy"
        echo ""
        echo "── STDERR (last 20) ──"
        tail -20 /var/log/apollo-optimizer.err.log 2>/dev/null
        exit 4
    elif [ "$RESTART_COUNT" -gt 1 ]; then
        warn "$RESTART_COUNT starts detected since deploy"
    else
        ok "no crash loop"
    fi
fi

# ── SUMMARY ──────────────────────────────────────────────────────────────────
TOTAL_END=$(date +%s)
ELAPSED=$((TOTAL_END - TOTAL_START))
echo ""
echo "═══ DONE ═══ (${ELAPSED}s)"

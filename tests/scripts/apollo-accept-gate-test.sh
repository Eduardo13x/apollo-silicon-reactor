#!/bin/sh
# Shell contract tests for the acceptance/deploy trust boundary.
set -u

REPO_ROOT=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
ACCEPT_GATE="$REPO_ROOT/scripts/apollo-accept-gate.sh"
DEPLOY_GATE="$REPO_ROOT/scripts/apollo-deploy-gate.sh"
TESTS_RUN=0
TESTS_FAILED=0

fail() {
    echo "# $*" >&2
    return 1
}

assert_contains() {
    needle=$1
    file=$2
    context=$3
    /usr/bin/grep -F -- "$needle" "$file" >/dev/null 2>&1 \
        || fail "$context: missing '$needle' in $file"
}

assert_not_contains() {
    needle=$1
    file=$2
    context=$3
    if /usr/bin/grep -F -- "$needle" "$file" >/dev/null 2>&1; then
        fail "$context: unexpected '$needle' in $file"
    fi
}

run_test() {
    TESTS_RUN=$((TESTS_RUN + 1))
    name=$1
    shift
    if "$@"; then
        echo "ok $TESTS_RUN - $name"
    else
        echo "not ok $TESTS_RUN - $name"
        TESTS_FAILED=$((TESTS_FAILED + 1))
    fi
}

test_acceptance_binds_six_artifact_hashes() {
    assert_contains 'context_agent_sha256' "$ACCEPT_GATE" \
        "evidence context-agent hash"
    assert_contains 'web_bridge_sha256' "$ACCEPT_GATE" \
        "evidence web bridge hash"
    assert_contains 'coreml_model_sha256' "$ACCEPT_GATE" \
        "evidence Core ML hash"
    assert_contains 'context_plist_sha256' "$ACCEPT_GATE" \
        "evidence context plist hash"
    assert_contains '--expected-agent-sha' "$ACCEPT_GATE" \
        "deploy context-agent hash"
    assert_contains '--expected-web-bridge-sha' "$ACCEPT_GATE" \
        "deploy web bridge hash"
    assert_contains '--expected-model-sha' "$ACCEPT_GATE" \
        "deploy Core ML hash"
    assert_contains '--expected-plist-sha' "$ACCEPT_GATE" \
        "deploy context plist hash"
    assert_contains 'all six candidate hashes' "$DEPLOY_GATE" \
        "immutable six-artifact gate"
}

test_deployment_does_not_require_passwordless_sudo() {
    assert_not_contains 'sudo -n' "$ACCEPT_GATE" \
        "acceptance gate passwordless sudo"
    assert_not_contains 'sudo -n' "$DEPLOY_GATE" \
        "deploy gate passwordless sudo"
    assert_not_contains 'sudo -n' "$REPO_ROOT/scripts/pipeline.sh" \
        "pipeline passwordless sudo"
    assert_not_contains 'sudo -n' "$REPO_ROOT/scripts/deploy.sh" \
        "quick deploy passwordless sudo"
    assert_contains 'normal `sudo`' "$ACCEPT_GATE" \
        "acceptance trust-boundary documentation"
}

run_test "acceptance binds all six deployment artifacts" \
    test_acceptance_binds_six_artifact_hashes
run_test "deployment uses normal sudo at the trust boundary" \
    test_deployment_does_not_require_passwordless_sudo

test_deploy_helper_rejects_before_build() (
    mode=$1
    fixture=$(mktemp -d) || exit 1
    trap 'rm -rf "$fixture"' EXIT
    mkdir -p "$fixture/scripts/lib" "$fixture/installed" || exit 1

    # Only the isolated copy uses a fixture instead of the root-owned path.
    sed 's|^DEPLOYER=.*|DEPLOYER="$REPO_ROOT/installed/apollo-deploy"|' \
        "$DEPLOY_GATE" >"$fixture/scripts/apollo-deploy-gate.sh" || exit 1
    printf '%s\n' 'APOLLO_RELEASE_DIR="$REPO_ROOT/release"' 'apollo_verify_build_manifest() { :; }' \
        >"$fixture/scripts/hardware-build-profile.sh" || exit 1
    touch "$fixture/scripts/lib/apollo-deploy-health.sh" || exit 1
    printf '%s\n' '#!/bin/sh' 'echo fixture-pipeline-started' 'exit 42' >"$fixture/scripts/pipeline.sh"
    printf '%s\n' '#!/bin/sh' 'exit 0' >"$fixture/scripts/apollo-deploy"
    chmod +x "$fixture/scripts/pipeline.sh" || exit 1
    installed="$fixture/installed/apollo-deploy"
    set -- --skip-test-check
    expected=3
    case "$mode" in
        match)
            cp "$fixture/scripts/apollo-deploy" "$installed" && chmod +x "$installed" || exit 1
            expected=42 ;;
        mismatch)
            printf '%s\n' '#!/bin/sh' 'exit 1' >"$installed" && chmod +x "$installed" || exit 1 ;;
        changed-during-build)
            cp "$fixture/scripts/apollo-deploy" "$installed" && chmod +x "$installed" || exit 1
            printf '%s\n' '#!/bin/sh' 'echo fixture-pipeline-started' \
                'echo "# modified during build" >> scripts/apollo-deploy' \
                'echo "# modified during build" >> installed/apollo-deploy' >"$fixture/scripts/pipeline.sh" || exit 1 ;;
        missing-source)
            cp "$fixture/scripts/apollo-deploy" "$installed" && chmod +x "$installed" || exit 1
            rm "$fixture/scripts/apollo-deploy" || exit 1 ;;
        non-executable)
            cp "$fixture/scripts/apollo-deploy" "$installed" || exit 1 ;;
        unhashable)
            mkdir "$installed" || exit 1 ;;
        missing) ;;
        dry-run)
            expected=42
            set -- "$@" --dry-run ;;
        *) exit 1 ;;
    esac
    status=0
    /bin/bash "$fixture/scripts/apollo-deploy-gate.sh" "$@" >"$fixture/log" 2>&1 || status=$?
    if [ "$status" -ne "$expected" ]; then
        cat "$fixture/log" >&2
        fail "$mode: exit $status, expected $expected"
        exit 1
    fi
    assert_not_contains 'too many arguments' "$fixture/log" "$mode" || exit 1
    if [ "$expected" -eq 3 ]; then
        assert_contains '[gate-0]' "$fixture/log" "$mode" || exit 1
        if [ "$mode" = changed-during-build ]; then
            assert_contains 'fixture-pipeline-started' "$fixture/log" "$mode" || exit 1
        else
            assert_not_contains 'fixture-pipeline-started' "$fixture/log" "$mode" || exit 1
        fi
    else
        assert_contains 'fixture-pipeline-started' "$fixture/log" "$mode" || exit 1
    fi
)

for mode in match mismatch non-executable unhashable missing missing-source changed-during-build dry-run; do
    run_test "installed helper gate: $mode" test_deploy_helper_rejects_before_build "$mode"
done

echo "1..$TESTS_RUN"
[ "$TESTS_FAILED" -eq 0 ] || exit 1

#!/usr/bin/env bash
# Non-root, deployment-free release-fabric build for a sealed Apollo candidate.
# The operational deploy gate still runs the full workspace pipeline later.
set -euo pipefail

[ "$EUID" -ne 0 ] || { echo "refusing root release builds" >&2; exit 1; }
[ -z "${CARGO_BUILD_TARGET:-}" ] || { echo "refusing overridden Cargo build target" >&2; exit 1; }
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"
# No caller-supplied target may redirect these build artifacts into installed
# locations. The archive-derived checkout is the source; outputs stay here.
APOLLO_REPO_ROOT="$ROOT_DIR"
export APOLLO_REPO_ROOT
source scripts/hardware-build-profile.sh
apollo_acquire_build_lock
trap apollo_release_build_lock EXIT INT TERM
EVIDENCE_ROOT="$CARGO_TARGET_DIR/predeploy-evidence"
SOURCE_SNAPSHOT="$EVIDENCE_ROOT/source.json"
CARGO_EVENTS="$EVIDENCE_ROOT/cargo-artifacts-current.jsonl"
python3 scripts/analysis/native_predeploy_evidence.py verify-source --source "$SOURCE_SNAPSHOT"
STAGED_SOURCE="$(python3 scripts/analysis/native_predeploy_evidence.py stage \
    --source "$SOURCE_SNAPSHOT" --parent "/private/tmp/apollo-sealed-build-$UID")"
python3 scripts/analysis/native_predeploy_evidence.py verify-staged \
    --source "$SOURCE_SNAPSHOT" --stage "$STAGED_SOURCE"
CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}"
export CARGO_BUILD_JOBS

CARGO_BIN="$(command -v cargo 2>/dev/null || true)"
if [ -z "$CARGO_BIN" ] && [ -x "$HOME/.cargo/bin/cargo" ]; then
    CARGO_BIN="$HOME/.cargo/bin/cargo"
fi
[ -n "$CARGO_BIN" ] || { echo "cargo not found" >&2; exit 1; }

echo "Building release fabric only (no daemon execution or installation)"
echo "profile=$APOLLO_BUILD_PROFILE target=$CARGO_TARGET_DIR"
echo "sealed source=$STAGED_SOURCE"
(
    cd "$STAGED_SOURCE"
    source scripts/hardware-build-profile.sh
    [ "$CARGO_TARGET_DIR" = "$APOLLO_REPO_ROOT/target/apollo-$APOLLO_BUILD_PROFILE" ] \
        || { echo "candidate target directory is inconsistent" >&2; exit 1; }
    build_started="$(date +%s)"
    RUSTFLAGS="-C target-cpu=$APOLLO_RUST_TARGET_CPU" \
    "$CARGO_BIN" build --locked --release --message-format=json-render-diagnostics \
        --bin apollo-optimizerd --bin apollo-optimizerctl \
        --bin apollo-context-agent --bin apollo-web-bridge \
        ${APOLLO_CARGO_FEATURE_ARGS[@]+"${APOLLO_CARGO_FEATURE_ARGS[@]}"} \
        > "$CARGO_EVENTS"
    python3 "$ROOT_DIR/scripts/analysis/native_predeploy_evidence.py" verify-cargo \
        --events "$CARGO_EVENTS" --release "$APOLLO_RELEASE_DIR"
    for executable in apollo-optimizerd apollo-optimizerctl apollo-context-agent apollo-web-bridge; do
        built_at="$(/usr/bin/stat -f %m "$APOLLO_RELEASE_DIR/$executable")"
        [ "$built_at" -ge "$build_started" ] || {
            echo "release executable predates this candidate build: $executable" >&2
            exit 1
        }
    done

    # The original schema-4 verifier remains the authority on all six output
    # hashes. Add an attested source/lock identity atomically, never by a
    # partial append to a live manifest.
    apollo_write_build_manifest
    source_digest="$(/usr/bin/shasum -a 256 "$SOURCE_SNAPSHOT" | /usr/bin/awk '{print $1}')"
    archive_digest="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["archive_sha256"])' "$SOURCE_SNAPSHOT")"
    lock_digest="$(/usr/bin/shasum -a 256 Cargo.lock | /usr/bin/awk '{print $1}')"
    cargo_events_digest="$(/usr/bin/shasum -a 256 "$CARGO_EVENTS" | /usr/bin/awk '{print $1}')"
    staged_head="$(git rev-parse HEAD)"
    temporary="$(mktemp "$APOLLO_BUILD_MANIFEST.XXXXXX")"
    cat "$APOLLO_BUILD_MANIFEST" > "$temporary"
    printf 'source_snapshot_sha256=%s\nsource_archive_sha256=%s\ncargo_lock_sha256=%s\nbuild_source_git_sha=%s\nbuild_source_path=%s\nbuild_cargo_events_sha256=%s\nbuild_cargo_events_path=%s\n' \
        "$source_digest" "$archive_digest" "$lock_digest" "$staged_head" "$STAGED_SOURCE" \
        "$cargo_events_digest" "$CARGO_EVENTS" >> "$temporary"
    mv -f "$temporary" "$APOLLO_BUILD_MANIFEST"
    apollo_verify_build_manifest
)

# The existing schema-4 manifest is authoritative for the six release inputs.
# No staging, codesign, sudo, launchctl or process mutation occurs here.
python3 scripts/analysis/native_predeploy_evidence.py verify-source --source "$SOURCE_SNAPSHOT"
python3 scripts/analysis/native_predeploy_evidence.py verify-staged \
    --source "$SOURCE_SNAPSHOT" --stage "$STAGED_SOURCE"
apollo_verify_build_manifest
python3 scripts/analysis/native_predeploy_evidence.py seal
python3 scripts/analysis/native_predeploy_evidence.py verify
echo "Release fabric manifest verified: $APOLLO_BUILD_MANIFEST"

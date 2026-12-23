#!/bin/bash
set -euo pipefail

# Compile Foundation/Core once, then cross the actual Swift -> Rust protocol
# using a disposable HOME and a nonroot broker in the Python E2E harness.
# This script never launches a GUI, installed daemon, capture or root action.
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
APP="$ROOT/apps/apollo-companion"
OUT="$APP/.build"

if [[ ! -x "$ROOT/target/apollo-adaptive-multicore/debug/apollo-companiond" ]]; then
    echo "Missing local debug broker: build with 'source scripts/hardware-build-profile.sh; cargo build -p apollo-optimizer --bin apollo-companiond --locked'" >&2
    exit 2
fi

"$APP/Scripts/test-core.sh"
swiftc -target arm64-apple-macosx13.0 -I "$OUT" -L "$OUT" -lApolloCompanionCore -Xlinker -rpath -Xlinker '@executable_path' -o "$OUT/ApolloRealBrokerSmoke" "$APP/Scripts/RealBrokerSmoke/main.swift"
cd "$ROOT"
python3 -m unittest scripts.analysis.tests.test_companion_broker_e2e -v
echo "SWIFT -> RUST REAL USER-SOCKET E2E PASS"

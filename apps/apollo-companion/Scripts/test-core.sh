#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/.build"
mkdir -p "$OUT"

echo "Apollo Companion: macOS 13 Foundation transport smoke (no daemon/Cargo)"
swiftc -parse-as-library -target arm64-apple-macosx13.0 \
  -emit-module -emit-library -module-name ApolloCompanionCore \
  -emit-module-path "$OUT/ApolloCompanionCore.swiftmodule" \
  -o "$OUT/libApolloCompanionCore.dylib" \
  "$ROOT"/Sources/ApolloCompanionCore/*.swift

swiftc -parse-as-library -target arm64-apple-macosx13.0 \
  -I "$OUT" -L "$OUT" -lApolloCompanionCore \
  -Xlinker -rpath -Xlinker '@executable_path' \
  -o "$OUT/ApolloCompanionSmoke" \
  "$ROOT/Scripts/Smoke/main.swift"

"$OUT/ApolloCompanionSmoke"
echo "CORE SMOKE PASS — direct swiftc build and real local Unix IPC"

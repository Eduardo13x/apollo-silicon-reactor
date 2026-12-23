#!/bin/bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
echo "Apollo Companion XCTest via SwiftPM"
echo "Requires working SwiftPM ManifestAPI and macOS XCTest from full Xcode."
exec swift test --package-path "$ROOT"

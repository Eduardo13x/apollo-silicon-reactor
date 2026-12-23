#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if ! xcodebuild -version >/dev/null 2>&1; then
  echo "BLOCKED: full Xcode is required to compile SwiftUI macros, XCTest and package the macOS app." >&2
  echo "Current developer directory: $(xcode-select -p 2>/dev/null || echo unavailable)" >&2
  echo "Foundation-only smoke: $ROOT/Scripts/test-core.sh" >&2
  exit 2
fi

echo "Compiling standalone macOS 13+ SwiftUI/AppKit app (no daemon or root actions)"
swift build --package-path "$ROOT" -c release --product ApolloCompanionApp
BIN_DIR="$(swift build --package-path "$ROOT" -c release --show-bin-path)"
DEST="$ROOT/.build/dist/ApolloCompanion.app"
mkdir -p "$DEST/Contents/MacOS" "$DEST/Contents/Resources"
cp "$BIN_DIR/ApolloCompanionApp" "$DEST/Contents/MacOS/ApolloCompanionApp"
cp "$ROOT/AppInfo.plist" "$DEST/Contents/Info.plist"
chmod 0755 "$DEST/Contents/MacOS/ApolloCompanionApp"
plutil -lint "$DEST/Contents/Info.plist"
echo "BUILT: $DEST"
echo "Launch only on explicit user request. No launch agent, login item or menubar icon is installed."

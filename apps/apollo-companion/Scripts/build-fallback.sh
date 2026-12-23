#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${APOLLO_COMPANION_BUILD_DIR:-$ROOT/.build}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
APP="$OUT/dist/ApolloCompanionAppKit.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Frameworks"

echo "Compiling real native AppKit Command Center (macOS 13+, no Xcode, no Cargo)"
swiftc -parse-as-library -target arm64-apple-macosx13.0 \
  -emit-module -emit-library -module-name ApolloCompanionCore \
  -emit-module-path "$OUT/ApolloCompanionCore.swiftmodule" \
  -Xlinker -install_name -Xlinker '@rpath/libApolloCompanionCore.dylib' \
  -o "$OUT/libApolloCompanionCore.dylib" \
  "$ROOT"/Sources/ApolloCompanionCore/*.swift

swiftc -parse-as-library -target arm64-apple-macosx13.0 \
  -I "$OUT" -L "$OUT" -lApolloCompanionCore \
  -Xlinker -rpath -Xlinker '@executable_path' \
  -Xlinker -rpath -Xlinker '@executable_path/../Frameworks' \
  -o "$OUT/ApolloCompanionAppKit" \
  "$ROOT/Sources/ApolloCompanionAppKitFallback/main.swift"

# The app must load its bundled copy after relocation, not a build artifact.
if ! otool -L "$OUT/ApolloCompanionAppKit" | awk '
  $1 == "@rpath/libApolloCompanionCore.dylib" { found = 1 }
  END { exit !found }
'; then
  echo "AppKit binary does not reference the relocatable core library" >&2
  exit 1
fi

cp "$OUT/ApolloCompanionAppKit" "$APP/Contents/MacOS/ApolloCompanionAppKit"
cp "$OUT/libApolloCompanionCore.dylib" "$APP/Contents/Frameworks/libApolloCompanionCore.dylib"
cp "$ROOT/AppInfo.plist" "$APP/Contents/Info.plist"
plutil -replace CFBundleExecutable -string ApolloCompanionAppKit "$APP/Contents/Info.plist"
plutil -replace CFBundleIdentifier -string com.apollo.companion.appkit "$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist"
chmod 0755 "$APP/Contents/MacOS/ApolloCompanionAppKit"

# Local ad-hoc signatures, not distribution/deployment or privileged trust.
if command -v codesign >/dev/null 2>&1; then
  # Some synced workspace mounts add Finder metadata/resource-fork xattrs to
  # every copied file; codesign rejects those even for an ad-hoc local bundle.
  if command -v xattr >/dev/null 2>&1; then xattr -cr "$APP"; fi
  signed=false
  for attempt in 1 2 3; do
    if command -v xattr >/dev/null 2>&1; then xattr -cr "$APP"; fi
    if codesign --force --sign - "$APP/Contents/Frameworks/libApolloCompanionCore.dylib" \
       && codesign --force --sign - "$APP"; then
      # File Provider may add FinderInfo again even *after* successful signing.
      if command -v xattr >/dev/null 2>&1; then
        xattr -d com.apple.FinderInfo "$APP" 2>/dev/null || true
      fi
      if codesign --verify --deep --strict "$APP"; then
        signed=true
        break
      fi
    fi
    echo "File Provider metadata raced local signing (attempt $attempt/3)" >&2
  done
  if [[ "$signed" != true ]]; then
    echo "BLOCKED: File Provider reapplied bundle metadata; extract the portable ZIP outside this synced volume." >&2
    exit 2
  fi
fi

if command -v ditto >/dev/null 2>&1; then
  # Deliver a copy without resource-fork metadata; file-provider volumes may
  # reattach FinderInfo to the unpacked .app after signing.
  ditto -c -k --norsrc --keepParent "$APP" "$OUT/dist/ApolloCompanionAppKit.zip"
  echo "PORTABLE APP ARCHIVE: $OUT/dist/ApolloCompanionAppKit.zip"
fi

echo "BUILT: $APP"
echo "The normal-user app does not launch broker, daemon, sensors or background menu."
echo "Safe no-GUI check:"
"$APP/Contents/MacOS/ApolloCompanionAppKit" --self-check
echo "Open explicitly only when needed: open '$APP'"

#!/usr/bin/env bash
# Cargo runner and direct-test entrypoint. Local test artifacts only; never
# install a binary, change system signing policy, or retry a killed test.
set -euo pipefail

[ "$#" -gt 0 ] || { echo 'test executable required' >&2; exit 64; }
exe="$1"
shift
if [ "$(uname -s)" != Darwin ]; then
    exec "$exe" "$@"
fi

[ -n "${CARGO_TARGET_DIR:-}" ] && [ -d "$CARGO_TARGET_DIR" ] \
    || { echo 'test runner requires CARGO_TARGET_DIR' >&2; exit 64; }
[ -f "$exe" ] && [ -x "$exe" ] && [ -O "$exe" ] && [ ! -L "$exe" ] \
    || { echo "test artifact must be an owned regular executable, not a symlink: $exe" >&2; exit 65; }
target_root="$(cd "$CARGO_TARGET_DIR" && pwd -P)"
exe_dir="$(cd "$(dirname "$exe")" && pwd -P)"
case "$exe_dir/" in
    "$target_root/"*) ;;
    *) echo "test artifact is outside CARGO_TARGET_DIR: $exe" >&2; exit 65 ;;
esac
exe="$exe_dir/$(basename "$exe")"

# A code-signing launch failure can coexist with a valid on-disk signature
# after replacement in place. A fresh inode avoids reusing that vnode's
# cached validation. Verify both copies, preserve the linker signature and
# publish atomically. Invalid input requires a rebuild, not blind re-signing.
# https://developer.apple.com/documentation/security/updating-mac-software
if ! /usr/bin/codesign --verify --strict "$exe"; then
    echo "invalid on-disk test signature; rebuild the affected artifact: $exe" >&2
    exit 65
fi
staged="$(mktemp "$exe.stage.XXXXXX")"
trap 'if [ -n "$staged" ]; then rm -f "$staged"; fi' EXIT
/bin/cp -p "$exe" "$staged"
/usr/bin/codesign --verify --strict "$staged"
/bin/mv -f "$staged" "$exe"
staged=''
trap - EXIT
exec "$exe" "$@"

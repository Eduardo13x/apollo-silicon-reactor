#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
runner="$repo_root/scripts/run-test-executable.sh"
if [ "$(uname -s)" != Darwin ]; then
    echo 'SKIP: native signature regression requires macOS' >&2
    exit 77
fi
tmp_dir="$(mktemp -d /private/tmp/apollo-test-runner.XXXXXX)"
trap 'rm -rf "$tmp_dir"' EXIT
export CARGO_TARGET_DIR="$tmp_dir/target with spaces"
mkdir -p "$CARGO_TARGET_DIR/debug/deps" "$tmp_dir/work dir"
export APOLLO_RUNNER_MARKER="$tmp_dir/invocations"
cat > "$tmp_dir/fixture.c" <<'C'
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
int main(int argc, char **argv) {
    FILE *log = fopen(getenv("APOLLO_RUNNER_MARKER"), "a");
    if (!log) return 90;
    fprintf(log, "run\n");
    fclose(log);
    char cwd[4096];
    if (!getcwd(cwd, sizeof(cwd))) return 91;
    printf("cwd=%s\narg=%s\n", cwd, argc > 2 ? argv[2] : "");
    return argc > 1 ? atoi(argv[1]) : 0;
}
C
/usr/bin/clang "$tmp_dir/fixture.c" -o "$tmp_dir/template"
/usr/bin/codesign --verify --strict "$tmp_dir/template"
passed=0
ok() { passed=$((passed + 1)); printf 'ok %s - %s\n' "$passed" "$1"; }
fail() { echo "FAIL: $*" >&2; exit 1; }
reset_fixture() {
    exe="$CARGO_TARGET_DIR/debug/deps/fixture test"
    rm -f "$exe" "$APOLLO_RUNNER_MARKER"
    /bin/cp -p "$tmp_dir/template" "$exe"
}
run_status() {
    status=0
    (cd "$tmp_dir/work dir"; /bin/bash "$runner" "$@") >"$tmp_dir/output" 2>"$tmp_dir/error" || status=$?
}

reset_fixture
before_inode="$(stat -f %i "$exe")"
run_status "$exe" 0 'argument with spaces'
[ "$status" = 0 ] || fail "valid test did not run: $(cat "$tmp_dir/error")"
[ "$(stat -f %i "$exe")" != "$before_inode" ] || fail 'test artifact must use a fresh inode'
/usr/bin/codesign --verify --strict "$exe"
grep -Fx "cwd=$tmp_dir/work dir" "$tmp_dir/output" >/dev/null || fail 'cwd changed'
grep -Fx 'arg=argument with spaces' "$tmp_dir/output" >/dev/null || fail 'argv changed'
[ "$(wc -l < "$APOLLO_RUNNER_MARKER" | tr -d ' ')" = 1 ] || fail 'test did not execute once'
ok 'fresh inode, valid signature, cwd and spaced argv preserved'

for expected in 42 137; do
    reset_fixture
    run_status "$exe" "$expected"
    [ "$status" = "$expected" ] || fail "exit $expected was masked"
    [ "$(wc -l < "$APOLLO_RUNNER_MARKER" | tr -d ' ')" = 1 ] || fail "exit $expected retried"
    ok "exit $expected is preserved without retry"
done

reset_fixture
/usr/bin/codesign --remove-signature "$exe"
before_inode="$(stat -f %i "$exe")"
before_hash="$(shasum -a 256 "$exe")"
run_status "$exe" 0
[ "$status" != 0 ] && [ ! -e "$APOLLO_RUNNER_MARKER" ] || fail 'unsigned artifact executed'
[ "$(stat -f %i "$exe")" = "$before_inode" ] || fail 'invalid source was replaced'
[ "$(shasum -a 256 "$exe")" = "$before_hash" ] || fail 'invalid source was modified'
ok 'invalid signature fails closed without modifying the original'

reset_fixture
run_status "$tmp_dir/template" 0
[ "$status" != 0 ] && [ ! -e "$APOLLO_RUNNER_MARKER" ] || fail 'outside-target executable ran'
ok 'outside-target artifact refused'

ln -s "$exe" "$CARGO_TARGET_DIR/debug/deps/linked-test"
run_status "$CARGO_TARGET_DIR/debug/deps/linked-test" 0
[ "$status" != 0 ] && [ ! -e "$APOLLO_RUNNER_MARKER" ] || fail 'symlink executed'
ok 'symlink artifact refused'

run_status "$CARGO_TARGET_DIR/debug/deps/missing" 0
[ "$status" != 0 ] && [ ! -e "$APOLLO_RUNNER_MARKER" ] || fail 'missing executable accepted'
ok 'missing executable refused'

status=0
(unset CARGO_TARGET_DIR; /bin/bash "$runner" "$exe" 0) >"$tmp_dir/output" 2>"$tmp_dir/error" || status=$?
[ "$status" != 0 ] && [ ! -e "$APOLLO_RUNNER_MARKER" ] || fail 'missing target configuration accepted'
ok 'target directory must be explicit'

echo "1..$passed"

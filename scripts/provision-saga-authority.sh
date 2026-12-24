#!/bin/bash
# Prepare or, only with explicit operator authorization, install the independent
# Saga anchor authority. Default is dry-run. This script never starts a local
# substitute authority inside apollo-optimizerd.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APPLY=0
if [[ "${1:-}" == "--apply" ]]; then
  APPLY=1
elif [[ "${1:-}" != "" && "${1:-}" != "--dry-run" ]]; then
  echo "usage: $0 [--dry-run|--apply]" >&2
  exit 2
fi

AUTHORITY_DIR="/var/lib/apollo/saga-authority"
KEY_FILE="/var/lib/apollo/saga-authority.key"
JOURNAL_DIR="/var/lib/apollo/saga-journal"
SOCKET="/var/run/apollo-saga-authority.sock"
AUTHORITY_PLIST_SRC="$ROOT_DIR/scripts/com.eduardocortez.apollo-saga-authority.plist"
AUTHORITY_PLIST_DST="/Library/LaunchDaemons/com.eduardocortez.apollo-saga-authority.plist"
DAEMON_PLIST_DST="/Library/LaunchDaemons/com.eduardocortez.systemoptimizerd.plist"
DAEMON_BIN="/usr/local/libexec/apollo-optimizerd"
DAEMON_LABEL="com.eduardocortez.systemoptimizerd"
AUTHORITY_LABEL="com.eduardocortez.apollo-saga-authority"
RSI_STATE="/var/lib/apollo/rsi_state.json"

echo "Saga authority provision plan"
echo "  authority dir: $AUTHORITY_DIR (root, mode 700)"
echo "  key file:      $KEY_FILE (root, mode 600, 32 bytes)"
echo "  journal dir:   $JOURNAL_DIR (root, mode 700)"
echo "  socket:        $SOCKET"
echo "  client uid:    0"
echo "  authority:     $AUTHORITY_LABEL before $DAEMON_LABEL"
echo "  learning head: provision-learning for the live RSI generation"
echo "  daemon env:    APOLLO_SAGA_AUTHORITY_SOCKET, APOLLO_SAGA_AUTHORITY_KEY_FILE,"
echo "                 APOLLO_SAGA_AUTHORITY_UID=0, APOLLO_SAGA_JOURNAL_DIR"

if [[ "$APPLY" -eq 0 ]]; then
  echo "dry-run: no files, keys, plists, or processes were changed"
  exit 0
fi

if [[ "${APOLLO_AUTHORIZE_SAGA_PROVISION:-}" != "yes" ]]; then
  echo "refusing --apply without APOLLO_AUTHORIZE_SAGA_PROVISION=yes" >&2
  exit 1
fi

if [[ "$(id -u)" -ne 0 ]]; then
  echo "authorized apply must run as root" >&2
  exit 1
fi

wait_unloaded() {
  local label="$1"
  local attempt=1
  while launchctl print "system/$label" >/dev/null 2>&1; do
    if [[ "$attempt" -ge 15 ]]; then
      echo "service $label did not leave launchd" >&2
      return 1
    fi
    attempt=$((attempt + 1))
    sleep 1
  done
}

bootstrap_retry() {
  local plist="$1"
  local attempt=1
  while ! launchctl bootstrap system "$plist"; do
    if [[ "$attempt" -ge 15 ]]; then
      echo "bootstrap failed for $plist" >&2
      return 1
    fi
    attempt=$((attempt + 1))
    sleep 2
  done
}

reload_service() {
  local label="$1"
  local plist="$2"
  launchctl bootout "system/$label" 2>/dev/null || true
  wait_unloaded "$label"
  bootstrap_retry "$plist"
  launchctl kickstart -k "system/$label"
}

live_generation() {
  python3 - "$RSI_STATE" <<'PY'
import json
import sys
from pathlib import Path

path = Path(sys.argv[1])
if not path.exists():
    print(0)
    raise SystemExit(0)
data = json.loads(path.read_text())
active = data.get("active", 0)
if isinstance(active, list) and len(active) == 1:
    active = active[0]
print(int(active))
PY
}

install -d -o root -g wheel -m 0700 "$AUTHORITY_DIR" "$JOURNAL_DIR"
if [[ ! -f "$KEY_FILE" ]]; then
  umask 077
  dd if=/dev/urandom of="$KEY_FILE" bs=32 count=1 status=none
  chown root:wheel "$KEY_FILE"
  chmod 600 "$KEY_FILE"
fi

install -o root -g wheel -m 0644 "$AUTHORITY_PLIST_SRC" "$AUTHORITY_PLIST_DST"
reload_service "$AUTHORITY_LABEL" "$AUTHORITY_PLIST_DST"

for _ in 1 2 3 4 5 6 7 8 9 10; do
  if [[ -S "$SOCKET" ]]; then
    break
  fi
  sleep 0.2
done
if [[ ! -S "$SOCKET" ]]; then
  echo "authority socket did not appear; daemon was not restarted" >&2
  exit 1
fi

if [[ ! -f "$JOURNAL_DIR/global-learning.head" ]]; then
  GENERATION="$(live_generation)"
  if ! "$DAEMON_BIN" provision-learning \
      --directory "$JOURNAL_DIR" \
      --key-file "$KEY_FILE" \
      --generation "$GENERATION"; then
    echo "learning head was not provisioned; daemon was not restarted" >&2
    exit 1
  fi
fi

python3 - "$DAEMON_PLIST_DST" "$SOCKET" "$KEY_FILE" "$JOURNAL_DIR" <<'PY'
import plistlib
import sys

path, socket, key_file, journal = sys.argv[1:]
with open(path, "rb") as handle:
    plist = plistlib.load(handle)
env = dict(plist.get("EnvironmentVariables") or {})
env["APOLLO_SAGA_AUTHORITY_SOCKET"] = socket
env["APOLLO_SAGA_AUTHORITY_KEY_FILE"] = key_file
env["APOLLO_SAGA_AUTHORITY_UID"] = "0"
env["APOLLO_SAGA_JOURNAL_DIR"] = journal
plist["EnvironmentVariables"] = env
with open(path, "wb") as handle:
    plistlib.dump(plist, handle)
PY

reload_service "$DAEMON_LABEL" "$DAEMON_PLIST_DST"
echo "authorized provision applied; verify launchctl print and daemon authority logs"

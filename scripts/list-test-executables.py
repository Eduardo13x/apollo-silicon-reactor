#!/usr/bin/env python3
"""List unique test harnesses from Cargo --message-format=json output."""
import json, sys
seen = []
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    line = line.strip()
    if not line.startswith("{"):
        continue
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    if msg.get("reason") != "compiler-artifact":
        continue
    if msg.get("profile", {}).get("test") is not True:
        continue
    exe = msg.get("executable")
    if exe and exe not in seen:
        seen.append(exe)
if not seen:
    sys.exit(2)
print("\n".join(seen))

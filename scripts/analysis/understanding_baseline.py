#!/usr/bin/env python3
"""Read-only, explicit-input machine understanding coverage baseline.

Absence is UNKNOWN; a compiled sensor alone is never a verified observation.
No system scanning, home indexing, daemon access or filesystem discovery occurs.
"""

import argparse
import json
from pathlib import Path

SCHEMA = 1
DOMAINS = (
    "hardware", "process", "service", "session", "device", "workload",
    "scheduling", "memory", "storage", "network", "media", "energy",
    "visual", "apollo",
)


def build_baseline(metrics: dict, inventory: dict) -> dict:
    if not isinstance(metrics, dict) or not isinstance(inventory, dict):
        raise ValueError("baseline inputs must be JSON objects")
    source_epoch = inventory.get("daemon_epoch")
    metrics_epoch = metrics.get("daemon_epoch")
    if source_epoch is not None and metrics_epoch is not None and source_epoch != metrics_epoch:
        raise ValueError("mixed daemon epochs")
    sources = inventory.get("sources", [])
    if not isinstance(sources, list) or len(sources) > 128:
        raise ValueError("invalid source inventory")
    result = {domain: {"declared": 0, "verified": 0, "direct": 0, "unknown": 0,
                       "permission_denied": 0} for domain in DOMAINS}
    seen = set()
    for source in sources:
        if not isinstance(source, dict):
            raise ValueError("invalid source")
        domain, name = source.get("domain"), source.get("name")
        if domain not in result or not isinstance(name, str) or not name or len(name) > 64:
            raise ValueError("invalid source descriptor")
        if (domain, name) in seen:
            raise ValueError("duplicate source descriptor")
        seen.add((domain, name))
        cell = result[domain]
        cell["declared"] += 1
        if source.get("permission") == "denied":
            cell["permission_denied"] += 1
        elif (source.get("producer_connected") is True
              and source.get("consumer_connected") is True
              and source.get("fresh_heartbeat") is True
              and source.get("unit_verified") is True
              and source.get("identity_verified") is True):
            cell["verified"] += 1
            if source.get("quality") == "direct":
                cell["direct"] += 1
        else:
            cell["unknown"] += 1
    perf = {}
    for field in ("daemon_cycle_p95_ms", "daemon_rss_bytes", "daemon_cpu_percent"):
        value = metrics.get(field)
        perf[field] = (value if isinstance(value, (int, float))
                       and not isinstance(value, bool) and value >= 0
                       and value == value and value != float("inf")
                       else None)
    return {"schema_version": SCHEMA, "daemon_epoch": source_epoch or metrics_epoch,
            "build_identity": inventory.get("build_identity"),
            "observed_timestamp": metrics.get("observed_timestamp"),
            "domains": result, "self_cost": perf,
            "note": "Coverage of declared verifiable sources only, not all machine activity."}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--metrics", required=True, type=Path)
    parser.add_argument("--inventory", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    for path in (args.metrics, args.inventory):
        if path.stat().st_size > 1024 * 1024:
            raise ValueError("baseline input too large")
    result = build_baseline(json.loads(args.metrics.read_text()),
                            json.loads(args.inventory.read_text()))
    args.output.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")


if __name__ == "__main__":
    main()

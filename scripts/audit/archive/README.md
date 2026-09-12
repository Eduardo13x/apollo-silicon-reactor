# Archived campaign tools

These are not maintained and were not migrated to `apollo_audit`. They were
written to verify one campaign each, they did that, and the campaign closed.
They are kept because they record *how* a claim was checked at the time, which
is worth more than the code itself.

| Script | Campaign |
| --- | --- |
| `b-observe.py` | Micro-canary MarkovPrewarm, observation phase |
| `canary-dormant-check.py` | Phase 1 — dormant wiring receives opportunities and emits nothing |
| `pre-b-baseline.py` | Pre-B baseline, lifecycle fix verification |
| `qos-canary-watch.py` | InteractionQoS campaign, stages 5–8 |
| `verify-memory-campaign.py` | Post-deploy verification, memory-rate-evidence campaign |

They still carry the silent-failure patterns the rest of this directory had
removed: bare excepts, reads that return empty on permission errors. Do not
copy from them, and do not trust a run of one without reading what it does
first. If one turns out to be needed again, migrate it to `apollo_audit` and
move it up a directory rather than reviving it in place.

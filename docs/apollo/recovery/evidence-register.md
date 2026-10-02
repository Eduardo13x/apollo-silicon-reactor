# Apollo recovery — evidence register (C00+)

Living log. Prefer preliminary until N≥500 production events or equivalent stress. User is gatekeeper.

| Date | Commit / SHA | Claim | Command / artifact | Result | Status |
|------|--------------|-------|--------------------|--------|--------|
| 2026-10-01 | pre-C00 WIP `d971d627` + dirty tree | Host is Apple Silicon Darwin 25.6; build profile `adaptive-multicore` | `uname -m`; `source scripts/hardware-build-profile.sh`; echo `$CARGO_TARGET_DIR` | arm64; target `…/target/apollo-adaptive-multicore`; FEATURES `adaptive-multicore` | preliminary |
| 2026-10-01 | same | Release daemon binary exists under profile target | `ls -la $APOLLO_RELEASE_DIR/apollo-optimizerd` | 14M binary dated 2026-09-26 | preliminary (not rebuilt in C00) |
| 2026-10-01 | same | Writers + Boost/ecore authority mapped read-only | drafts `_c00-writers-draft.md`, `_c00-boost-ecore-draft.md` → `repository-map.md` | Maps written; no Rust production edits in C00 | preliminary |
| 2026-10-01 | C00 `4a4a292` | Native contract suite baseline | `source scripts/hardware-build-profile.sh && cargo test -p apollo-engine --test cognitive_core_unique_producer --test continuity_guardian_contract -- --test-threads=1` | `cognitive_core_unique_producer`: 18 passed; `continuity_guardian_contract`: 20 passed; exit 0 (~276s incl. compile). Raw: terminal 404554 / `/tmp/apollo-c00-suite.txt` | preliminary |
| 2026-10-01 | C01 `35ebfcb` | Recovery contracts validators + schemas | `cargo test -p apollo-engine --test recovery_contracts_v1 -- --test-threads=1` | 5 passed (4 named + round-trip); exit 0 (~199s incl. compile) | preliminary |
| 2026-10-01 | C02 pending | apollo-check wrapper + fixtures | `cargo test -p apollo-engine --test apollo_check_wrapper_contract`; `./tools/apollo-check "unit contracts"` | wrapper 4 passed; apollo-check ok for unit contracts | preliminary |
| — | — | Production journal/metrics post any deploy | `runtime_metrics.json` + `journal.jsonl` fresh window | not run in C00 (no deploy) | deferred |

## Metric semantics (inventory)

| Field | Meaning |
|-------|---------|
| `actions_pushed_boost_total` | Typed Boost emissions into accumulator |
| `cognitive_admitted_total` | Adaptive actions admitted to dispatch after cooldown/budget (session cumulative) |
| `boosts_applied` | Execute confirmed boost mutations (+ dry_run) |
| `world_model_utility_vetoes_total` | Utility Veto count; **does not apply to Boost** under current `utility_veto_eligible` |
| `chromium_ecore_demotions_total` | Confirmed Background demotions |
| `chromium_renderers_ecore` | Gauge: size of demoted set |

## Open discrepancies (carry into C01+)

1. Multiple live writers bypass CognitiveCore materialize (Chromium, memory budget, enrichment, sysctl governor, leases path).  
2. `main` passes `core_qos_proposed: false` → new InteractionQoS acquires blocked.  
3. Dashboard LastF for e-core often `other unk` due to BlockReason Debug strings.  
4. Uncommitted prior session work (muscle/Continuity/media) may differ from installed binary — deploy only with user go-ahead.
| 2026-10-01 | C03 pending | recovery telemetry identity/freshness | `./tools/apollo-check "unit telemetry"` | 8 passed; apollo-check ok | preliminary |
| 2026-10-01 | C04 pending | scoped metrics reconcile | `./tools/apollo-check "replay metrics"` | 5 passed | preliminary |
| 2026-10-01 | C05 pending | overhead profile m4-16g-balanced-v1 | `./tools/apollo-check "bench overhead"` | 4 passed; live energy sampling deferred | preliminary |
| 2026-10-01 | C06–C08 | capabilities/errors/actuators | apollo-check unit capabilities/errors + integration actuators | 4+5+5 passed | preliminary |

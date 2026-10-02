# Apollo recovery — repository map (C00)

**Repo:** `apollo-silicon-reactor`  
**Baseline HEAD at inventory:** `d971d6276717f5bcfa00e05edde6dd6ae4f7f567` (branch `cursor/gold-distill-daemon-worker`; working tree also holds uncommitted actuation/continuity work)  
**Plan:** `docs/superpowers/plans/2026-10-01-apollo-robust-architecture.md`  
**Date:** 2026-10-01

Supporting drafts (raw agent notes): `_c00-writers-draft.md`, `_c00-boost-ecore-draft.md`.

---

## Stack (native host)

| Item | Value |
|------|-------|
| Host | Apple Silicon, Darwin 25.6.0 / macOS 26.x |
| Build profile | `scripts/hardware-build-profile.sh` → `adaptive-multicore`, `CARGO_TARGET_DIR=…/target/apollo-adaptive-multicore` |
| Release bin (existing) | `…/target/apollo-adaptive-multicore/release/apollo-optimizerd` (~14M, observed 2026-09-26) |
| launchd label | `com.eduardocortez.systemoptimizerd` |
| Binary install path | `/usr/local/libexec/apollo-optimizerd` |
| State (root) | `/var/lib/apollo/` |
| Socket (root) | `/var/run/apollo-optimizer.sock` |
| Kill switch | `/var/run/apollo.disable` |

---

## Entry points

| Binary | Path | Role |
|--------|------|------|
| `apollo-optimizer` | `src/main.rs` | One-shot CLI |
| `apollo-optimizerd` | `src/bin/apollo-optimizerd/main.rs` + tick modules | Root daemon |
| `apollo-optimizerctl` | `src/bin/apollo-optimizerctl/` | Client + TUI dashboard |
| Engine lib | `crates/apollo-engine/` | Decision, safety, execute, cognitive |

Daemon ticks of note: `daemon_dispatch_tick`, `daemon_chromium_tick`, `daemon_markov_tick`, `daemon_cycle_tail`, `daemon_memory_budget`, `sysctl_governor` (via main), `metrics_reporter`.

---

## Persistence (root)

See writers draft §13. Primary files: `runtime_metrics.json`, `journal.jsonl`, `learned_state.json`, `frozen_state.json`, `governor_state.json`, `wake_state.json`, plus satellite JSON/JSONL under `/var/lib/apollo/`.

---

## Authority path (adaptive RootAction)

```text
CognitiveCore decide / Unified plan
  → materialize / materialize_unified_report
  → ActionAccumulator (actions_pushed_*)
  → cooldown + safety prefilter + budget → cognitive_admitted_total
  → run_dispatch_tick (filter pipeline, utility gate, reflex, broker)
  → execute_actions → journal + boosts_applied / throttles / freezes
```

**Contract intent:** `CognitiveCore` is the unique producer of adaptive intent (boost/freeze/throttle/thread QoS).  
**Inventory fact:** multiple live writers bypass Core materialize (Chromium e-core, memory budget, sysctl governor, enrichment, leases, ledger reconcile). Catalogued in writers draft §14 — C01+ must converge or quarantine these.

---

## BoostProcess path (summary)

1. Legacy: `decide_tick` → frame `boost` Proposed → `materialize` → `RootAction::BoostProcess`  
2. Unified: `UnifiedIntent::ProcessBoost` Apply → `materialize_unified_report`  
3. Accumulators / learned-policy / enrichment may also emit Boost  
4. Admit: cooldown + `enforce_limits_with_budget_report` → `cognitive_admitted_total`  
5. Utility: `utility_veto_eligible` **excludes** Boost/ThreadQoS → Admit without WM veto  
6. Execute: identity + `acceleration_permitted` + Mach Foreground + nice −10 → `boosts_applied`

Dashboard: **Exec** = actuation mutations; **Roots B** = `boosts_applied`; **Types boost** = family receipts; **Cdown/adm** = cognitive cooldown/admit counters.

---

## chromium_ecore path (summary)

`ChromiumManager::update` → `DemoteToEcores` → `daemon_chromium_tick` → Continuity SoftReversible → `MachPolicyEffector` Background → `confirm_ecore_demotion` → `chromium_ecore_demotions_total`.  
Gauge `chromium_renderers_ecore` = current demoted set size (dashboard `e-core=`).  
Failed receipts often classify as LastF `chromium_ecore other unk` (BlockReason Debug strings).

---

## OS writers inventory (heads)

| Mechanism | Primary live writer | Via `execute_actions`? | Bypass Core? |
|-----------|---------------------|------------------------|--------------|
| Nice / Boost | `execute_actions` Boost | Yes | Partial (learned-policy, etc.) |
| Mach QoS | execute + mediator + leases | Partial | Yes (Chromium, leases, reconcile) |
| Jetsam | execute + memory budget + chromium | Partial | Yes |
| SIGSTOP/CONT | execute + chromium thaw + prewarm | Partial | Yes |
| sysctl | governor emit → execute | Yes | Governor not Core |
| Spotlight | execute arm | Legacy emission off | — |
| Chromium e-core | `daemon_chromium_tick` | No | Yes |
| InteractionQoS lease | `daemon_cycle_tail` | No | Gate `core_qos_proposed` (main passes `false`) |
| Cache prewarm | `cache_warmer` / markov | No | Kernel path needs Core Proposed |

Full tables: `docs/apollo/recovery/_c00-writers-draft.md`.

---

## Test / verify runners (native)

```bash
source scripts/hardware-build-profile.sh
cargo test -p apollo-engine --test cognitive_core_unique_producer --test continuity_guardian_contract -- --test-threads=1
```

Release build (not re-run in C00 if binary already present):

```bash
source scripts/hardware-build-profile.sh
cargo build --workspace --bins --release "${APOLLO_CARGO_FEATURE_ARGS[@]}"
```

Fixture: `tests/apollo/fixtures/dashboard-original.txt` (dashboard layout baseline for later UI commits).

---

## Out of scope this campaign (unless user reopens)

RSI, Gold Distill daemon worker, MutationAuthority redesign, QW≠32, deploy without explicit go-ahead.

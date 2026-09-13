# Self-Improvement Foundry Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a bounded, shadow-only Foundry that turns observed weakness signals into replayed, typed improvement candidates without changing Apollo policy, deployment, actuators, evidence authority, or AIS.

**Architecture:** `SelfImprovementFoundry` is an engine module with a compact versioned persisted state and a pure deterministic replay evaluator. The daemon supplies normalized measurements and requests replay through its low-priority scheduler. No Foundry output is connected to an actuator or learned-parameter writer.

**Tech Stack:** Rust, serde JSON persistence, existing Apollo engine metrics, existing daemon `ValueScheduler`, Cargo tests.

**Spec:** `docs/superpowers/specs/2026-09-13-self-improvement-foundry-design.md`

## Global Constraints

- Shadow-only: candidates cannot mutate `LearnedState`, `EvidencePromotionStore`, policies, settings, source code, or deployment state.
- Accept only `OptionalCadence`, `ComputeRouting`, `ExplorationRate`, and `ReasoningBudget`; reject safety thresholds, gates, and actuator settings.
- Output is Bronze/advisory and never affects AIS or authority.
- Use fixed-size queues, bounded strings, schema-versioned atomic `0600` persistence, and no sensor access from the engine module.
- Optional work runs only through `ValueScheduler`; pressure, sleep, stale revisions, or Continuity cancel it.

---

### Task 1: Define closed contracts and the pure evaluator

**Files:**
- Create: `crates/apollo-engine/src/engine/self_improvement_foundry.rs`
- Modify: `crates/apollo-engine/src/engine/mod.rs`
- Test: `crates/apollo-engine/tests/self_improvement_foundry_contract.rs`

**Interfaces:**
- Produces `FoundryObservation`, `ImprovementFamily`, `ImprovementCandidate`, `ReplayEpisode`, `ReplayVerdict`, `FoundryStatus`, and `SelfImprovementFoundry`.
- `observe(&mut self, FoundryObservation) -> FoundryStatus` changes only bounded Foundry state.
- `evaluate_replay(&self, &ImprovementCandidate, &[ReplayEpisode]) -> ReplayVerdict` is deterministic.

- [ ] Write failing tests rejecting unsafe parameters, no-op candidates, non-finite inputs, and authority escalation.
- [ ] Run `source scripts/hardware-build-profile.sh; cargo test -p apollo-engine --test self_improvement_foundry_contract` and confirm it fails because the module is absent.
- [ ] Implement the closed enums, value bounds, deterministic IDs, a 64-hypothesis/32-candidate/128-episode cap, and lexicographic replay scoring: safety first, then user-facing latency, then optional-work cost; ties reject.
- [ ] Re-run the focused test and `cargo fmt --all -- --check`.
- [ ] Commit with `feat(foundry): add bounded shadow improvement evaluator`.

### Task 2: Persist bounded advisory state and restore work safely

**Files:**
- Modify: `crates/apollo-engine/src/engine/self_improvement_foundry.rs`
- Test: `crates/apollo-engine/tests/self_improvement_foundry_contract.rs`

**Interfaces:**
- Produces `load`, `persist_atomic`, and `next_candidate`.
- Persisted DTO contains schema version and only normalized counters, candidate classes, and replay summaries.

- [ ] Add a failing round-trip test that proves old/malformed/oversized state is rejected and the serialized state has no process title, route, URL, PID, raw content, or actuator identity.
- [ ] Run the focused test and confirm persistence is missing.
- [ ] Implement atomic `0600` persistence, schema validation, restart recovery of pending candidates, and stale replay input rejection by cycle/capability revision.
- [ ] Re-run focused tests.
- [ ] Commit with `feat(foundry): persist bounded shadow candidates`.

### Task 3: Wire normalized signals through the optional-work budget

**Files:**
- Create: `src/bin/apollo-optimizerd/self_improvement_foundry_tick.rs`
- Modify: `src/bin/apollo-optimizerd/main.rs`
- Modify: `src/bin/apollo-optimizerd/value_scheduler_tick.rs`
- Test: `src/bin/apollo-optimizerd/self_improvement_foundry_tick.rs`

**Interfaces:**
- `SelfImprovementFoundryTickInput` receives only cycle, capability revision, Continuity budget, closed-loop outcomes, and optional-work measurements.
- `SelfImprovementFoundryTickRuntime::tick(...) -> FoundryStatus` requests replay only when `ValueScheduler` admits optional work.

- [ ] Write tests covering protected Continuity cancellation, pressure/staleness cancellation, and preservation of the advisory candidate after cancellation.
- [ ] Run `source scripts/hardware-build-profile.sh; cargo test --bin apollo-optimizerd self_improvement_foundry_tick` and confirm it fails before implementation.
- [ ] Implement the adapter. It must retain rather than execute candidates when blocked and must not call any actuator, policy, `LearnedState`, evidence store, AIS, or deploy API.
- [ ] Re-run focused daemon tests.
- [ ] Commit with `feat(foundry): schedule shadow replay through value budget`.

### Task 4: Add compatible metrics, dashboard status, and adversarial checks

**Files:**
- Modify: `crates/apollo-engine/src/engine/types.rs`
- Modify: `src/bin/apollo-optimizerctl/dashboard.rs`
- Modify: `src/bin/apollo-optimizerd/main.rs`
- Test: `crates/apollo-engine/tests/self_improvement_foundry_contract.rs`

**Interfaces:**
- `RuntimeMetrics::foundry` is `#[serde(default)]` for old status payloads.
- Dashboard displays `OFF`, `idle`, `sampling`, `evaluating`, `candidate`, `validated`, or a precise blocker, and labels all output advisory/shadow.

- [ ] Write tests for old runtime payload compatibility, status bounds, and no use of active/applied/trusted/Gold/AIS terminology.
- [ ] Implement concise dashboard rendering and persist Foundry state only via the daemon’s existing persistence cadence.
- [ ] Run exactly one final lane: `source scripts/hardware-build-profile.sh; cargo fmt --all -- --check && cargo test -p apollo-engine --test self_improvement_foundry_contract && cargo test --bin apollo-optimizerd self_improvement_foundry_tick && cargo check --workspace --bins --release && git diff --check`.
- [ ] Commit with `feat(foundry): report advisory shadow learning status`.

## Self-Review

- Tasks 1–2 cover bounded, private deterministic candidates and replay; Task 3 supplies fresh cancellable budgeted wiring; Task 4 delivers status and adversarial verification.
- Candidate application, source edits, deployment, policy mutation, direct GPU work, and AIS/evidence promotion are deliberately excluded by the approved spec.
- Every interface used in later tasks is defined in Tasks 1 or 3; no placeholders remain.

# Memory Rate Evidence — Implementation Plan

**Spec:** `docs/superpowers/specs/2026-08-23-memory-rate-evidence-design.md`

## Verification Discipline

- One Cargo process at a time against the shared target.
- Build only through `scripts/hardware-build-profile.sh`. A bare
  `cargo build --release` ships a sequential binary that refuses to actuate.
- RED test precedes every production change. Raw runner output shown to the
  operator, never a summary of it.
- Deployment is the operator's action, never the agent's. Each phase ends at a
  verified working tree, not at a running daemon.
- No phase is "closed" on a sample below the size stated in its exit criteria.

## Phase 0 — Capture Harness  *(no policy change)*

Everything downstream is calibration, and calibration without a real episode is
guesswork. This phase produces the evidence.

**Files:** `~/.apollo-audit/` (outside the repo), read-only against the daemon.

1. Per-cycle recorder over the existing `apollo-optimizerctl metrics` socket —
   no root, no new daemon surface.
2. Record: `memory_pressure` raw/effective, memory regime, every VM rate,
   every relief-gate skip counter, `fluidity_score`, swap, compressor
   footprint, and the top RSS movers.
3. Operator runs it across one Android-emulator + build session.

**Exit:** one captured episode with the stutter present, on disk, timestamped.

## Phase 1 — Threshold Bound And Unit Correctness  *(F1, F2)*

**Files:** `crates/apollo-engine/src/engine/overflow_guard.rs`

RED tests are already in the tree and failing:
`adaptive_tightening_survives_the_floor_on_a_16gib_host`,
`ram_buckets_land_on_real_apple_silicon_capacities`.

1. Floors become `BASE - MAX_NEGATIVE_OFFSET` so the clamp that
   `applied_offset` already applies is the real bound, and the floor stops
   silently voiding it.
2. `query_ram_gb` converts with `2^30`, matching what `hw.memsize` reports.
3. Add a test that a *positive* offset is still honoured unchanged, so this is
   a repair and not a re-tuning.
4. Confirm no existing test encoded the broken behaviour as intent.

**Exit:** both RED tests green; full `overflow_guard` and `predictive_agent`
suites green; raw output shown.

## Phase 2 — Rate Evidence  *(C1)*

**Files:** `crates/apollo-engine/src/engine/memory_regime.rs`,
`crates/apollo-engine/src/collector.rs`, daemon wiring.

1. RED tests: refault normalization at 4/16/64 KiB pages; equal saturation
   across 8/16 GiB for equal fault *rate*; missing denominator yields
   `Unknown`; duplicate collector generation recomputes nothing.
2. `MemoryCapabilities` gains the observed fault-throughput denominator.
3. `NormalizedMemoryState` gains `refault_fraction_per_second` and
   `vm_work_saturation`.
4. Derive from fields the collector already reads. No new kernel call.

**Exit:** focused `memory_regime` + `collector` suites green; a duplicate-
generation test proving no recompute; no new allocation on the cycle path.

## Phase 3 — Symmetric Escalation  *(C2)*

**Files:** `crates/apollo-engine/src/engine/memory_regime.rs`

1. RED tests: rate alone reaches `Contended`; rate alone reaches `Crisis`;
   level alone still reaches both; a single burst cannot establish either;
   `Unknown` still fails closed; hysteresis and dwell hold on both axes.
2. Policy gains rate-side thresholds and dwell mirroring the level side.
3. `strong_flow` admits sustained VM-work saturation.
4. `normalized_score` gains its rate term.
5. Thresholds are set from the Phase 0 capture, not chosen a priori.

**Exit:** every regime transition covered on both axes; the captured episode
replays into `Contended` or higher.

## Phase 4 — Consumer Migration  *(C3)*

**Files:** driven by the inventory — maintenance purge, warn-limits,
page-reclaim, memory-budget, plus anything the inventory adds.

1. RED matrix: each gate fires on compressor-only evidence, and still fires on
   swap evidence, and still refuses under build-mode, media, anti-thrash,
   post-wake and kill-switch conditions.
2. Replace absolute byte comparisons with `MemoryRegimeEvidence`.
3. Assert the protected-process set is byte-identical before and after.

**Exit:** no relief gate reads an absolute swap-byte constant; protected set
unchanged; focused suites green.

## Phase 5 — Capability-Routed Relief  *(C4)*

**Files:** `crates/apollo-engine/src/engine/jetsam_control.rs`,
`execute_actions.rs`, `platform.rs`, `daemon_paging_hints.rs`

1. RED tests: each mechanism present/absent; none available → named block;
   applied only on confirmed effect; protected and Chromium PIDs still
   refused at the chokepoint.
2. `MemoryReliefLever` selects among mechanisms the host actually offers.
3. `SetMemorystatus` routes through it.
4. The producer stops discarding actions at `daemon_paging_hints.rs:59`;
   refusal moves to the chokepoint where it is counted and named.

**Exit:** on this host the lever resolves to a working mechanism; a dry-run
proves the selection without actuating.

## Phase 6 — Stutter Observability  *(C5)*

**Files:** `crates/apollo-engine/src/engine/fluidity.rs`, source module per
the signal inventory.

1. RED tests: the term rises on the captured episode and stays flat on an
   idle capture; an unavailable source degrades to today's score exactly.
2. Additive, bounded, fail-closed.

**Exit:** the captured episode produces a visible fluidity degradation where
today it reads 0.995.

## Phase 7 — Adversarial Pass And Gate

Per `CLAUDE.md`: NotebookLM is not a gatekeeper, and neither is a green suite.

1. Re-read the complete diff adversarially: for each modified file, what
   variants does this miss, what lifecycle event invalidates this state, what
   call site bypasses this guard.
2. Full suite + `cargo clippy --all-targets` + `cargo fmt --all -- --check`.
3. Release build through the hardware profile; confirm
   `parallel_expected_profile == parallel_compiled_profile`.
4. Hand the operator the deploy command. **The operator deploys.**
5. Post-deploy: re-verify against live `runtime_metrics.json` with a
   fresh-only timestamp filter, compared to the Phase 0 baseline.

**Exit:** preliminary until the operator reproduces the emulator load and the
episode shows Apollo acting. Not "closed" before that.

## Stop Conditions

Halt and report rather than proceed, on any of:

- a change that would remove or weaken a safety guard;
- any new privilege, entitlement or allowlist entry;
- the protected-process set changing size;
- Brave/Chromium protection altered in any way;
- a threshold chosen to make a gate pass rather than to match evidence;
- a metric renamed or reweighted in a way that makes a dashboard look better
  without changing behaviour.

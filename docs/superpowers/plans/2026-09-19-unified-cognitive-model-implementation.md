# Apollo Unified Cognitive Model Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make one typed, adaptive Cognitive Core the sole producer of every adaptive Apollo intent, align all learning on attributable outcomes, and promote complete rollbackable generations through RSI/DREAM.

**Architecture:** Existing engines become bounded teachers and deterministic oracles that feed one shared `UnifiedState`; one policy/planner emits typed `UnifiedIntent` decisions. The Decision Ledger and medallions remain external truth, while Continuity, identity, permissions, budgets, actuator validation and rollback remain independent enforcement boundaries.

**Tech Stack:** Rust 2021, serde, existing Apollo engine modules, bounded daemon workers, atomic state persistence, Cargo integration tests, Graphify architectural queries.

**Spec:** `docs/superpowers/specs/2026-09-19-unified-cognitive-model-design.md`

## Global Constraints

- Preserve the current dirty tree; do not reset, revert or rewrite unrelated work.
- Only the unified model may produce adaptive intent after a capability is promoted.
- Missing or uncertain evidence is neutral; stale or identity-mismatched evidence is rejected.
- Decision Ledger and medallions remain external empirical truth.
- Continuity, protected-process rules, permissions, TTL, budgets and rollback cannot be learned away.
- RSI candidates cannot modify objectives, safety gates or the closed actuator catalog.
- No arbitrary code generation, kext, private kernel API or LLM dependency in the control loop.
- One Cargo lane only; no concurrent Cargo commands.
- Critical-path incremental work must stay below 1 ms; p95 must remain below 75 ms and within 10% of baseline.
- Incremental model RSS is capped at 32 MiB and persisted generation state at 16 MiB.
- M1, M4 and future Apple Silicon use the same contracts with capability-derived local calibration.
- Deployment is a separate phase requiring explicit user approval and production evidence.

## Review Focus

- Late producers that still construct `RootAction` must become typed nominations; mechanical restore actions must remain executable without cognitive approval.
- A reused PID, changed process start time or changed world/capability/session identity must invalidate a nomination and any asynchronous result.
- Correlated World Model, JEPA, NARS and causal signals derived from the same episode must contribute once, not multiply confidence.
- Restored or imported generations must reject corrupt, oversized, non-finite and hardware-authority-bearing state while retaining portable Bronze history.
- RSI promotion, crash recovery and rollback must never assemble an unrecorded mixture of head versions.

---

## File Structure

### New engine modules

- `crates/apollo-engine/src/engine/cognitive_contract.rs`: identity, provenance, typed nominations, unified intents, decisions and bounded support.
- `crates/apollo-engine/src/engine/unified_cognitive_state.rs`: deterministic feature projection from `WorldStateSnapshot`, typed latent regions and freshness.
- `crates/apollo-engine/src/engine/unified_cognitive_heads.rs`: shared head parameters, factors, calibration, bounded policy and planner.
- `crates/apollo-engine/src/engine/unified_cognitive_learning.rs`: one attributed learning episode, evidence deduplication and aligned head updates.
- `crates/apollo-engine/src/engine/cognitive_generation.rs`: versioned complete checkpoint, manifest, atomic promotion/load/rollback and portability checks.
- `crates/apollo-engine/src/engine/cognitive_runtime.rs`: production facade combining state encoding, teachers, planning, Shadow/Canary/Active mode and generation ownership.

### Existing modules modified

- `crates/apollo-engine/src/engine/action_accumulator.rs`: retain `EmitContext` and return typed accumulated entries rather than losing source context.
- `crates/apollo-engine/src/engine/cognitive_model.rs`: compatibility facade over `CognitiveRuntime`; remove rubber-stamp teacher commits.
- `crates/apollo-engine/src/engine/cognitive_targeting.rs`: expose bounded target features as teacher factors, not final actions.
- `crates/apollo-engine/src/engine/decide_actions.rs`: build one unified request and materialize only unified decisions.
- `crates/apollo-engine/src/engine/rsi.rs`: candidate artifacts carry a complete cognitive-generation digest and activation target.
- `crates/apollo-engine/src/engine/dream_replay.rs`: rank whole-generation mutations against aligned replay episodes.
- `crates/apollo-engine/src/engine/decision_ledger.rs`: emit the canonical cognitive learning episode identity and outcomes.
- `crates/apollo-engine/src/engine/telemetry_medallion.rs`: publish bounded correlated evidence summaries and Gold credit.
- `crates/apollo-engine/src/engine/learned_state.rs`: reference the active cognitive generation without duplicating its model payload.
- `crates/apollo-engine/src/engine/mod.rs`: export new modules.
- `src/bin/apollo-optimizerd/main.rs`: feed typed late nominations into the runtime and remove `commit_teacher_targets`.
- `src/bin/apollo-optimizerd/daemon_cognitive_tick.rs`: convert specialist voting into teacher factors.
- `src/bin/apollo-optimizerd/daemon_markov_tick.rs`: submit temporal/prewarm teacher signals and consume unified prewarm intent.
- `src/bin/apollo-optimizerd/survival_evolution_tick.rs`: submit scar/recovery factors and consume coordinated preparation intent.
- `src/bin/apollo-optimizerd/jepa_tick.rs`: publish representation residuals through the shared-state contract.
- `src/bin/apollo-optimizerd/metrics_reporter.rs`: honest nomination/decision/gate/effect/generation metrics.
- `src/bin/apollo-optimizerctl/dashboard.rs`: display generation and per-head absorption state without implying independent authority.

### Tests

- `crates/apollo-engine/tests/cognitive_contract.rs`
- `crates/apollo-engine/tests/unified_cognitive_state.rs`
- `crates/apollo-engine/tests/unified_cognitive_heads.rs`
- `crates/apollo-engine/tests/unified_cognitive_learning.rs`
- `crates/apollo-engine/tests/cognitive_generation.rs`
- `crates/apollo-engine/tests/cognitive_runtime_integration.rs`
- `crates/apollo-engine/tests/cognitive_core_unique_producer.rs`
- `crates/apollo-engine/tests/rsi_pipeline_contract.rs`
- `tests/unified_cognitive_daemon_contract.rs`

---

### Task 1: Preserve Typed Nomination Provenance

**Files:**
- Create: `crates/apollo-engine/src/engine/cognitive_contract.rs`
- Modify: `crates/apollo-engine/src/engine/mod.rs`
- Modify: `crates/apollo-engine/src/engine/action_accumulator.rs`
- Test: `crates/apollo-engine/tests/cognitive_contract.rs`
- Test: `crates/apollo-engine/src/engine/action_accumulator.rs`

**Interfaces:**
- Consumes: `WorldIdentity`, `GenerationId`, `EvidenceTier`, `RootAction`, `ActionPhase`, `EmitContext`.
- Produces: `CognitiveIdentity`, `NominationSource`, `EvidenceOrigin`, `UnifiedIntent`, `ActionNomination`, `AccumulatedAction`, `ActionBatch`.

- [ ] **Step 1: Add failing contract tests for valid identity, exact semantic equality and bounded support**

```rust
#[test]
fn changed_throttle_intensity_is_not_the_same_intent() {
    let soft = UnifiedIntent::from_root_action(throttle(false)).unwrap();
    let hard = UnifiedIntent::from_root_action(throttle(true)).unwrap();
    assert_ne!(soft.semantic_key(), hard.semantic_key());
}

#[test]
fn support_deduplicates_one_correlation_group() {
    let mut support = BoundedSupportSet::new();
    assert!(support.insert(origin(1, ExpertId::WorldModel)));
    assert!(!support.insert(origin(1, ExpertId::Jepa)));
    assert_eq!(support.len(), 1);
}
```

- [ ] **Step 2: Run the focused tests and verify missing-contract failures**

Run: `cargo test -p apollo-engine --test cognitive_contract --quiet`

Expected: FAIL because `cognitive_contract` and its types do not exist.

- [ ] **Step 3: Implement bounded typed contracts**

```rust
pub struct CognitiveIdentity {
    pub world: WorldIdentity,
    pub generation: GenerationId,
}

pub struct EvidenceOrigin {
    pub episode: u64,
    pub signal_family: SignalFamily,
    pub producer: ExpertId,
    pub correlation_group: u64,
}

pub struct ActionNomination {
    pub identity: CognitiveIdentity,
    pub source: NominationSource,
    pub origin: EvidenceOrigin,
    pub intent: UnifiedIntent,
    pub expected: ExpectedOutcome,
    pub uncertainty: BoundedProbability,
    pub tier: EvidenceTier,
}

pub enum AccumulatedAction {
    Adaptive(ActionNomination),
    Mechanical { action: RootAction, context: EmitContext },
}
```

`UnifiedIntent` must represent all current `RootAction` variants plus typed
`Prewarm`, `IoPolicy`, `NetworkPolicy`, `MemoryPolicy`, `EnergyPolicy` and
`Coordinated` intents. `BoundedSupportSet` holds at most 32 unique correlation
groups and rejects zero identities and non-finite values.

- [ ] **Step 4: Make `ActionAccumulator` retain context and finalize as `ActionBatch`**

Keep `view()` as a compatibility projection over actions during Task 1. Add:

```rust
pub fn nominate(&mut self, nomination: ActionNomination, metrics: &LockFreeMetrics);
pub fn push_mechanical(&mut self, action: RootAction, ctx: EmitContext, metrics: &LockFreeMetrics);
pub fn finalize_typed(self) -> ActionBatch;
```

Existing `finalize()` remains temporarily available under `#[deprecated]` and
must preserve order until daemon migration in Task 4.

- [ ] **Step 5: Test all current action variants, shape rejects, ordering and capacity**

Run: `cargo test -p apollo-engine action_accumulator --quiet`

Expected: PASS, including nine `RootAction` variants, adaptive/mechanical split,
32-support bound, duplicate origin removal and insertion order.

- [ ] **Step 6: Commit the complete provenance contract**

```bash
git add crates/apollo-engine/src/engine/cognitive_contract.rs crates/apollo-engine/src/engine/action_accumulator.rs crates/apollo-engine/src/engine/mod.rs crates/apollo-engine/tests/cognitive_contract.rs
git commit -m "feat(cognition): preserve typed action nomination provenance"
```

---

### Task 2: Build the Shared Unified State

**Files:**
- Create: `crates/apollo-engine/src/engine/unified_cognitive_state.rs`
- Modify: `crates/apollo-engine/src/engine/world_state.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_model.rs`
- Modify: `crates/apollo-engine/src/engine/mod.rs`
- Test: `crates/apollo-engine/tests/unified_cognitive_state.rs`

**Interfaces:**
- Consumes: `WorldStateSnapshot`, `CapabilityGraph`, existing bounded `FeatureStore`, JEPA latent and typed context observations.
- Produces: `UnifiedState::encode(&WorldStateSnapshot, &CapabilityGraph, UnifiedStateInputs) -> Result<UnifiedState, StateError>`.

- [ ] **Step 1: Add failing tests for identity, freshness, NaN, missing capabilities and schema changes**

```rust
#[test]
fn state_rejects_a_snapshot_from_another_capability_revision() {
    let err = UnifiedState::encode(&snapshot(7), &capabilities(8), inputs()).unwrap_err();
    assert_eq!(err, StateError::CapabilityRevisionMismatch);
}

#[test]
fn unavailable_sensor_is_typed_not_zero_filled() {
    let state = UnifiedState::encode(&snapshot(7), &capabilities(7), stale_inputs()).unwrap();
    assert_eq!(state.freshness.memory, SignalFreshness::Unavailable);
}
```

- [ ] **Step 2: Run and verify the tests fail**

Run: `cargo test -p apollo-engine --test unified_cognitive_state --quiet`

- [ ] **Step 3: Implement fixed-schema typed latent regions**

```rust
pub struct UnifiedState {
    pub identity: CognitiveIdentity,
    pub feature_schema: u16,
    pub workload: WorkloadLatent,
    pub memory: MemoryLatent,
    pub scheduling: SchedulingLatent,
    pub visual: VisualLatent,
    pub io_network: IoNetworkLatent,
    pub media: MediaLatent,
    pub energy_thermal: EnergyThermalLatent,
    pub survival: SurvivalLatent,
    pub temporal_causal: TemporalCausalLatent,
    pub learned: BoundedLatent,
    pub uncertainty: UncertaintyVector,
    pub freshness: FreshnessVector,
}
```

Every region has fixed maximum dimensions, finite-value validation and an
availability bit. `learned` accepts a JEPA projection only when its schema and
all components are valid. Missing data increases uncertainty and never becomes
synthetic certainty.

- [ ] **Step 4: Replace `SharedZ` construction with a compatibility projection from `UnifiedState`**

`SharedZ` remains as a deprecated view for existing tests, but production must
construct it using `SharedZ::from_unified(&UnifiedState)` so the daemon has one
state encoding source.

- [ ] **Step 5: Run state and existing world-state tests**

Run: `cargo test -p apollo-engine --test unified_cognitive_state world_state --quiet`

Expected: PASS for M1/M4 capability revisions, stale sensors, sleep/session
changes, non-finite features and bounded latent dimensions.

- [ ] **Step 6: Commit the shared-state implementation**

```bash
git add crates/apollo-engine/src/engine/unified_cognitive_state.rs crates/apollo-engine/src/engine/world_state.rs crates/apollo-engine/src/engine/cognitive_model.rs crates/apollo-engine/src/engine/mod.rs crates/apollo-engine/tests/unified_cognitive_state.rs
git commit -m "feat(cognition): encode one typed shared world state"
```

---

### Task 3: Implement Aligned Heads and One Planner

**Files:**
- Create: `crates/apollo-engine/src/engine/unified_cognitive_heads.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_model.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_targeting.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_router.rs`
- Modify: `crates/apollo-engine/src/engine/mod.rs`
- Test: `crates/apollo-engine/tests/unified_cognitive_heads.rs`
- Test: `crates/apollo-engine/tests/cognitive_core_unique_producer.rs`

**Interfaces:**
- Consumes: `UnifiedState`, `TeacherSignal<T>`, `ActionNomination`, current deterministic targeting rules.
- Produces: `HeadFactors`, `UnifiedPlan`, `UnifiedDecision`, `HeadStatus`.

- [ ] **Step 1: Add failing tests for correlated evidence, uncertainty, abstention and deterministic ordering**

```rust
#[test]
fn correlated_teachers_cannot_outvote_one_independent_negative() {
    let factors = factors_with_same_origin([ExpertId::WorldModel, ExpertId::Jepa]);
    let decision = heads().plan(&state(), factors, nominations());
    assert!(decision.support.unique_correlation_groups() <= 2);
}

#[test]
fn no_teacher_evidence_does_not_block_a_safe_native_nomination() {
    let decision = heads().plan(&state(), HeadFactors::empty(), vec![safe_boost()]);
    assert!(matches!(decision.intent, UnifiedIntent::ProcessBoost(_)));
}
```

- [ ] **Step 2: Run and verify focused failures**

Run: `cargo test -p apollo-engine --test unified_cognitive_heads --quiet`

- [ ] **Step 3: Implement shared heads and bounded policy/planner**

```rust
pub struct UnifiedHeads {
    pub representation: RepresentationHead,
    pub dynamics: DynamicsHead,
    pub temporal: TemporalHead,
    pub belief: BeliefHead,
    pub causal: CausalHead,
    pub value: ValueHead,
    pub planner: PlannerHead,
    pub survival: SurvivalHead,
    pub meta: MetaHead,
    pub action: ActionHead,
}

pub fn plan(
    &self,
    state: &UnifiedState,
    factors: HeadFactors,
    nominations: Vec<ActionNomination>,
) -> UnifiedPlan;
```

The planner uses fixed top-K selection and bounded horizon. It deduplicates by
typed semantic key, applies one meta-calibrated uncertainty value and emits at
most two soft actions or one disruptive action per cycle. `CognitiveRouter`
becomes a compatibility teacher adapter; it no longer names an authority.

- [ ] **Step 4: Move targeting output into teacher factors and native nominations**

`cognitive_targeting::rank` returns bounded `TargetingFactors` plus nominations.
It must not produce `RootAction`. Preserve current rules as deterministic native
features while the learned heads remain in Shadow.

- [ ] **Step 5: Run heads, targeting and unique-producer tests**

Run: `cargo test -p apollo-engine --test unified_cognitive_heads --test cognitive_core_unique_producer --quiet`

Expected: PASS for no evidence, contradictory evidence, correlated support,
top-K ordering, fixed action budgets and exact semantic identity.

- [ ] **Step 6: Commit the unified planner**

```bash
git add crates/apollo-engine/src/engine/unified_cognitive_heads.rs crates/apollo-engine/src/engine/cognitive_model.rs crates/apollo-engine/src/engine/cognitive_targeting.rs crates/apollo-engine/src/engine/cognitive_router.rs crates/apollo-engine/src/engine/mod.rs crates/apollo-engine/tests/unified_cognitive_heads.rs crates/apollo-engine/tests/cognitive_core_unique_producer.rs
git commit -m "feat(cognition): add aligned heads and one bounded planner"
```

---

### Task 4: Route Every Adaptive Action Through the Core

**Files:**
- Modify: `crates/apollo-engine/src/engine/action_accumulator.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_model.rs`
- Modify: `crates/apollo-engine/src/engine/decide_actions.rs`
- Modify: `src/bin/apollo-optimizerd/main.rs`
- Modify: `src/bin/apollo-optimizerd/daemon_agent_actions.rs`
- Modify: `src/bin/apollo-optimizerd/daemon_paging_hints.rs`
- Modify: `src/bin/apollo-optimizerd/daemon_stale_apps.rs`
- Modify: `src/bin/apollo-optimizerd/daemon_skill_tick.rs`
- Modify: `src/bin/apollo-optimizerd/daemon_dispatch_tick.rs`
- Modify: `src/bin/apollo-optimizerd/daemon_markov_tick.rs`
- Modify: `src/bin/apollo-optimizerd/survival_evolution_tick.rs`
- Test: `crates/apollo-engine/tests/cognitive_runtime_integration.rs`
- Test: `tests/unified_cognitive_daemon_contract.rs`

**Interfaces:**
- Consumes: `ActionBatch`, shared state, teacher factors and current mechanical recovery actions.
- Produces: one `CognitiveRuntime::decide(CognitiveRequest) -> CognitiveCycleOutput` call and a materialized adaptive action list.

- [ ] **Step 1: Add source-scanning and runtime tests that expose every direct producer**

```rust
#[test]
fn production_has_no_late_teacher_commit_or_direct_adaptive_root_action() {
    let main = production_source("src/bin/apollo-optimizerd/main.rs");
    assert!(!main.contains("commit_teacher_targets"));
    assert!(!main.contains("RootAction::ThrottleProcess {"));
    assert!(!main.contains("RootAction::FreezeProcess {"));
}
```

The scan allows constructors only in `cognitive_model.rs`, deterministic restore
code and tests. Add runtime cases for all current `ActionPhase` values.

- [ ] **Step 2: Run and verify the bypass tests fail**

Run: `cargo test --test unified_cognitive_daemon_contract --quiet`

- [ ] **Step 3: Replace late `RootAction` producers with `ActionNomination`**

Each producer supplies its `NominationSource`, world/generation identity,
evidence origin, expected outcome, uncertainty and evidence tier. Mechanical
unfreeze, explicit rollback and restore remain `AccumulatedAction::Mechanical`.

- [ ] **Step 4: Replace the rubber-stamp block in `main.rs`**

```rust
let batch = acc.finalize_typed();
let cognitive = cognitive_runtime.decide(CognitiveRequest {
    state: Arc::clone(&world_state),
    factors,
    nominations: batch.adaptive,
});
let mut actions = cognitive.materialize();
actions.extend(batch.mechanical.into_iter().map(|entry| entry.action));
```

Delete `commit_teacher_targets`. `filter_to_frame` becomes an internal exact
decision-to-action assertion, not a way to retroactively approve actions.

- [ ] **Step 5: Include prewarm, sysctl and non-`RootAction` governors**

- Markov emits `UnifiedIntent::Prewarm` nomination; only admitted intent calls
  the existing cache/prewarm actuator.
- Sysctl governor emits `UnifiedIntent::KernelTuning`; restore remains mechanical.
- QoS, nice, I/O, network, memory, energy and coordinated policies use their
  corresponding intent variants.
- Freeze, throttle, purge and memorystatus remain externally gated.

- [ ] **Step 6: Run daemon producer and engine integration tests**

Run: `cargo test -p apollo-engine --test cognitive_runtime_integration --quiet`

Run: `cargo test --test unified_cognitive_daemon_contract --quiet`

Expected: every adaptive family has one typed producer, every `ActionPhase` has
provenance, and restore actions still execute when cognition abstains.

- [ ] **Step 7: Commit the complete production ownership migration**

```bash
git add crates/apollo-engine/src/engine/action_accumulator.rs crates/apollo-engine/src/engine/cognitive_model.rs crates/apollo-engine/src/engine/decide_actions.rs src/bin/apollo-optimizerd/main.rs src/bin/apollo-optimizerd/daemon_agent_actions.rs src/bin/apollo-optimizerd/daemon_paging_hints.rs src/bin/apollo-optimizerd/daemon_stale_apps.rs src/bin/apollo-optimizerd/daemon_skill_tick.rs src/bin/apollo-optimizerd/daemon_dispatch_tick.rs src/bin/apollo-optimizerd/daemon_markov_tick.rs src/bin/apollo-optimizerd/survival_evolution_tick.rs crates/apollo-engine/tests/cognitive_runtime_integration.rs tests/unified_cognitive_daemon_contract.rs
git commit -m "feat(cognition): make the core sole adaptive intent producer"
```

---

### Task 5: Align Learning on One Attributed Episode

**Files:**
- Create: `crates/apollo-engine/src/engine/unified_cognitive_learning.rs`
- Modify: `crates/apollo-engine/src/engine/decision_ledger.rs`
- Modify: `crates/apollo-engine/src/engine/telemetry_medallion.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_bus.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_memory.rs`
- Modify: `crates/apollo-engine/src/engine/learned_state.rs`
- Modify: `crates/apollo-engine/src/engine/mod.rs`
- Test: `crates/apollo-engine/tests/unified_cognitive_learning.rs`

**Interfaces:**
- Consumes: closed `ResolvedDecisionEpisode`, cognitive decision identity, gate result, actuator receipt and horizon outcomes.
- Produces: `LearningEpisode`, deduplicated `EvidenceBundle`, aligned `HeadUpdate`, Gold-eligible credit.

- [ ] **Step 1: Add failing tests for no-op, blocked, reverted, correlated and imported outcomes**

```rust
#[test]
fn blocked_action_trains_gate_context_not_actuator_effect() {
    let update = learner().close(blocked_episode()).unwrap();
    assert!(update.gate_context.is_some());
    assert!(update.actuator_effect.is_none());
}

#[test]
fn imported_gold_is_demoted_to_bronze_until_local_revalidation() {
    let episode = LearningEpisode::try_from(imported_episode()).unwrap();
    assert_eq!(episode.tier, EvidenceTier::Bronze);
}
```

- [ ] **Step 2: Run and verify focused failures**

Run: `cargo test -p apollo-engine --test unified_cognitive_learning --quiet`

- [ ] **Step 3: Implement the canonical learning episode**

```rust
pub struct LearningEpisode {
    pub identity: CognitiveIdentity,
    pub decision_id: DecisionId,
    pub state_digest: StateDigest,
    pub proposed: UnifiedIntent,
    pub admitted: Option<UnifiedIntent>,
    pub gate: GateOutcome,
    pub receipt: Option<ActuatorReceiptSummary>,
    pub outcomes: BoundedOutcomeHorizons,
    pub evidence: BoundedSupportSet,
    pub tier: EvidenceTier,
    pub attribution: AttributionQuality,
}
```

One conversion function in `decision_ledger.rs` owns the join. It rejects
missing identities, conflicting decisions, oversized support and non-finite
outcomes. The reward bus consumes a projection of this episode instead of
accepting unrelated subsystem rewards as independent truth.

- [ ] **Step 4: Update all heads from the same episode**

`UnifiedLearner::apply` returns one transactional `HeadUpdateSet`. A failed
validation applies nothing. Negative Gold decreases authority; Silver adjusts
calibration; Bronze can train representation but cannot increase action
authority. Persist bounded replay digests, not raw private context.

- [ ] **Step 5: Wire medallion/AIS credit to attributable Gold only**

The medallion retains external authority. Add explicit counters for Bronze,
Silver, Gold, correlated evidence removed, negative Gold, and episodes rejected
by identity/attribution. Existing metrics remain serialized for compatibility.

- [ ] **Step 6: Run learning, ledger and medallion suites**

Run: `cargo test -p apollo-engine --test unified_cognitive_learning decision_ledger telemetry_medallion --quiet`

Expected: PASS for duplicate outcomes, imported state, no-op, veto, failure,
rollback, negative Gold and complete successful outcomes.

- [ ] **Step 7: Commit aligned learning**

```bash
git add crates/apollo-engine/src/engine/unified_cognitive_learning.rs crates/apollo-engine/src/engine/decision_ledger.rs crates/apollo-engine/src/engine/telemetry_medallion.rs crates/apollo-engine/src/engine/cognitive_bus.rs crates/apollo-engine/src/engine/cognitive_memory.rs crates/apollo-engine/src/engine/learned_state.rs crates/apollo-engine/src/engine/mod.rs crates/apollo-engine/tests/unified_cognitive_learning.rs
git commit -m "feat(learning): train every cognitive head from one closed episode"
```

---

### Task 6: Promote Complete RSI/DREAM Cognitive Generations

**Files:**
- Create: `crates/apollo-engine/src/engine/cognitive_generation.rs`
- Modify: `crates/apollo-engine/src/engine/rsi.rs`
- Modify: `crates/apollo-engine/src/engine/dream_replay.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_model.rs`
- Modify: `crates/apollo-engine/src/engine/mod.rs`
- Test: `crates/apollo-engine/tests/cognitive_generation.rs`
- Test: `crates/apollo-engine/tests/rsi_pipeline_contract.rs`
- Test: `crates/apollo-engine/tests/rsi_adversarial.rs`

**Interfaces:**
- Consumes: current `UnifiedHeads`, calibration, feature schema, evidence digest and existing RSI candidate lifecycle.
- Produces: `CognitiveGeneration`, `CognitiveGenerationManifest`, `GenerationStore`, whole-generation RSI candidate artifact.

- [ ] **Step 1: Add failing tests for atomic load, corrupt files, mixed heads and rollback**

```rust
#[test]
fn manifest_rejects_a_head_from_another_generation() {
    let err = store().activate(mixed_bundle()).unwrap_err();
    assert_eq!(err, GenerationError::MixedGeneration);
}

#[test]
fn crash_between_bundle_write_and_manifest_swap_keeps_parent_active() {
    let restored = reopen(interrupted_store());
    assert_eq!(restored.active_generation(), GenerationId(4));
}
```

- [ ] **Step 2: Run and verify generation tests fail**

Run: `cargo test -p apollo-engine --test cognitive_generation --quiet`

- [ ] **Step 3: Implement bounded versioned generation bundles**

```rust
pub struct CognitiveGeneration {
    pub id: GenerationId,
    pub parent: Option<GenerationId>,
    pub feature_schema: u16,
    pub contract_schema: u16,
    pub heads: UnifiedHeads,
    pub evidence_digest: EvidenceDigest,
    pub capability_scope: CapabilityScope,
    pub mutation: Option<MutationProvenance>,
}
```

`GenerationStore` writes a temporary directory, fsyncs bounded files, verifies
hashes and atomically swaps `active-manifest.json`. It rejects payloads above
16 MiB, non-finite parameters, schema mismatch, missing parent, excessive depth
and hardware-specific authority in portable sections.

- [ ] **Step 4: Extend RSI candidates to carry complete generation identity**

Keep existing lifecycle gates. `MutationAuthority::consider` verifies the
candidate bundle digest and atomically asks `GenerationStore` to activate it;
only then does `RsiRuntime.active_generation` advance. A restored runtime checks
that both stores agree and otherwise selects the last valid parent.

- [ ] **Step 5: Make DREAM rank bounded whole-generation mutations**

DREAM may choose among fixed mutation families for representation, calibration,
value, planner and action thresholds. It receives `LearningEpisode` replay
digests, Survival scars and residuals. It cannot change schemas, objectives,
gates, actuator variants or size bounds.

- [ ] **Step 6: Run RSI/DREAM/generation tests**

Run: `cargo test -p apollo-engine --test cognitive_generation --test rsi_pipeline_contract --test rsi_adversarial --quiet`

Expected: complete gate traversal, no mixed generation, crash-safe promotion,
parent rollback, scarred candidate rejection and stale-result rejection.

- [ ] **Step 7: Commit whole-generation evolution**

```bash
git add crates/apollo-engine/src/engine/cognitive_generation.rs crates/apollo-engine/src/engine/rsi.rs crates/apollo-engine/src/engine/dream_replay.rs crates/apollo-engine/src/engine/cognitive_model.rs crates/apollo-engine/src/engine/mod.rs crates/apollo-engine/tests/cognitive_generation.rs crates/apollo-engine/tests/rsi_pipeline_contract.rs crates/apollo-engine/tests/rsi_adversarial.rs
git commit -m "feat(rsi): promote complete rollbackable cognitive generations"
```

---

### Task 7: Production Runtime, Metrics and Compatibility

**Files:**
- Create: `crates/apollo-engine/src/engine/cognitive_runtime.rs`
- Modify: `crates/apollo-engine/src/engine/protocol.rs`
- Modify: `crates/apollo-engine/src/engine/types.rs`
- Modify: `crates/apollo-engine/src/engine/lse_counters.rs`
- Modify: `crates/apollo-engine/src/engine/mod.rs`
- Modify: `src/bin/apollo-optimizerd/daemon_init.rs`
- Modify: `src/bin/apollo-optimizerd/main.rs`
- Modify: `src/bin/apollo-optimizerd/metrics_reporter.rs`
- Modify: `src/bin/apollo-optimizerctl/dashboard.rs`
- Test: `crates/apollo-engine/tests/cognitive_runtime_integration.rs`
- Test: `tests/unified_cognitive_daemon_contract.rs`

**Interfaces:**
- Consumes: generation store, `UnifiedState`, teacher adapters, nominations, Continuity budget and capability graph.
- Produces: stable `CognitiveRuntimeStatus`, backward-compatible `RuntimeMetrics`, exact lifecycle and action counters.

- [ ] **Step 1: Add failing restart, mode and metric truth tests**

```rust
#[test]
fn proposed_means_model_created_not_teacher_copied() {
    let status = runtime().decide(request_with_only_rejected_nomination()).status;
    assert_eq!(status.decisions_proposed, 0);
    assert_eq!(status.nominations_rejected, 1);
}

#[test]
fn materialized_executed_and_effect_are_distinct() {
    let metrics = run_noop_actuator_case();
    assert_eq!(metrics.materialized, 1);
    assert_eq!(metrics.executed, 1);
    assert_eq!(metrics.effects, 0);
}
```

- [ ] **Step 2: Run and verify runtime tests fail**

Run: `cargo test -p apollo-engine --test cognitive_runtime_integration --quiet`

- [ ] **Step 3: Implement the bounded runtime facade**

```rust
pub struct CognitiveRuntime {
    generation: Arc<CognitiveGeneration>,
    rollout: CognitiveRollout,
    learner: UnifiedLearner,
    pending: LatestWins<CognitiveWork>,
}

pub fn decide(&mut self, request: CognitiveRequest) -> CognitiveCycleOutput;
pub fn observe(&mut self, episode: LearningEpisode) -> Result<(), LearningError>;
pub fn activate(&mut self, generation: CognitiveGeneration) -> Result<(), GenerationError>;
pub fn rollback(&mut self, reason: RollbackReason) -> Result<GenerationId, GenerationError>;
```

Shadow computes without changing actions. Canary applies only eligible soft
intents in the sampled treatment arm. Active owns adaptive intent. Optional
training, replay and persistence stop when Continuity disallows speculation.

- [ ] **Step 4: Initialize and restore the runtime safely**

Startup selects the last valid generation or G0 deterministic defaults. Wake,
session/capability change and kill switch cancel pending work. Restore never
blocks unfreeze/rollback. Old status fields retain their serialized names and
derive from the new counters.

- [ ] **Step 5: Publish honest metrics and dashboard state**

Expose generation/parent, rollout, head absorption modes, nominations by source,
decisions, governance vetoes, materialized actions, executor no-ops, effects,
rollbacks, correlated evidence removed, learning tiers, RSI candidate blocker,
CPU/RSS and backend. Do not label GPU/ANE as effective without evidence.

- [ ] **Step 6: Run runtime, protocol and dashboard tests**

Run: `cargo test -p apollo-engine --test cognitive_runtime_integration protocol lse_counters --quiet`

Run: `cargo test --test unified_cognitive_daemon_contract --quiet`

- [ ] **Step 7: Commit runtime and observability**

```bash
git add crates/apollo-engine/src/engine/cognitive_runtime.rs crates/apollo-engine/src/engine/protocol.rs crates/apollo-engine/src/engine/types.rs crates/apollo-engine/src/engine/lse_counters.rs crates/apollo-engine/src/engine/mod.rs src/bin/apollo-optimizerd/daemon_init.rs src/bin/apollo-optimizerd/main.rs src/bin/apollo-optimizerd/metrics_reporter.rs src/bin/apollo-optimizerctl/dashboard.rs crates/apollo-engine/tests/cognitive_runtime_integration.rs tests/unified_cognitive_daemon_contract.rs
git commit -m "feat(cognition): run and observe one versioned cognitive model"
```

---

### Task 8: Absorb and Retire Specialist Authority

**Files:**
- Modify: `src/bin/apollo-optimizerd/daemon_cognitive_tick.rs`
- Modify: `src/bin/apollo-optimizerd/daemon_markov_tick.rs`
- Modify: `src/bin/apollo-optimizerd/jepa_tick.rs`
- Modify: `src/bin/apollo-optimizerd/survival_evolution_tick.rs`
- Modify: `crates/apollo-engine/src/engine/world_model.rs`
- Modify: `crates/apollo-engine/src/engine/nars_belief.rs`
- Modify: `crates/apollo-engine/src/engine/mpc_horizon.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_router.rs`
- Modify: `crates/apollo-engine/src/engine/cognitive_model.rs`
- Test: `crates/apollo-engine/tests/cognitive_core_unique_producer.rs`
- Test: `crates/apollo-engine/tests/cognitive_runtime_integration.rs`
- Test: `tests/unified_cognitive_daemon_contract.rs`

**Interfaces:**
- Consumes: per-head parity status and existing specialist outputs.
- Produces: `AbsorptionState::{Teacher, Shadow, Canary, Absorbed, Retired}` and zero direct specialist authority.

- [ ] **Step 1: Add parity fixtures for each specialist capability**

Each fixture contains deterministic inputs and expected bounds for JEPA
representation, World Model dynamics, Markov timing/destination, NARS
contradiction, causal constraints, MPC planning and Survival recovery. Tests
require calibrated abstention when the oracle is unavailable.

- [ ] **Step 2: Run and verify fixtures expose unabsorbed heads**

Run: `cargo test -p apollo-engine --test cognitive_runtime_integration absorption --quiet`

- [ ] **Step 3: Move specialists to teacher/oracle adapters**

Each adapter emits `TeacherSignal<T>` with a typed domain and correlation origin.
It cannot emit a nomination unless it is the deterministic native fallback
explicitly owned by G0. Once a head is `Absorbed`, its specialist inference is
removed from the hot path and retained only in bounded offline parity fixtures.

- [ ] **Step 4: Enforce the retirement gate**

Promotion requires 500 eligible Shadow cases, 15 healthy minutes, 500 Canary
cases where opportunities exist, 99% deadlines, safety invariants, p95/RSS/CPU
budgets, attributable utility parity and successful parent rollback. Rare
disruptive heads never synthesize crises to fill the counter.

- [ ] **Step 5: Prove no bypass remains with Graphify and source tests**

Run:

```bash
graphify query "Show every production path that constructs an adaptive RootAction or reaches an actuator without CognitiveRuntime UnifiedDecision. Exclude deterministic unfreeze rollback and restore." --budget 6000
```

Run: `cargo test -p apollo-engine --test cognitive_core_unique_producer --test cognitive_runtime_integration --quiet`

Run: `cargo test --test unified_cognitive_daemon_contract --quiet`

Expected: no adaptive bypass; recovery exceptions are explicit and tested.

- [ ] **Step 6: Commit specialist retirement and conformance oracles**

```bash
git add src/bin/apollo-optimizerd/daemon_cognitive_tick.rs src/bin/apollo-optimizerd/daemon_markov_tick.rs src/bin/apollo-optimizerd/jepa_tick.rs src/bin/apollo-optimizerd/survival_evolution_tick.rs crates/apollo-engine/src/engine/world_model.rs crates/apollo-engine/src/engine/nars_belief.rs crates/apollo-engine/src/engine/mpc_horizon.rs crates/apollo-engine/src/engine/cognitive_router.rs crates/apollo-engine/src/engine/cognitive_model.rs crates/apollo-engine/tests/cognitive_core_unique_producer.rs crates/apollo-engine/tests/cognitive_runtime_integration.rs tests/unified_cognitive_daemon_contract.rs
git commit -m "refactor(cognition): retire duplicate specialist authority"
```

---

### Task 9: Integrated Adversarial Verification

**Files:**
- Create: `.superpowers/sdd/unified-cognitive-model/progress.md`
- Modify: `docs/superpowers/specs/2026-09-19-unified-cognitive-model-design.md` only if a mechanically demonstrated correctness gap requires a contract amendment.
- Modify: `docs/superpowers/plans/2026-09-19-unified-cognitive-model-implementation.md` checkbox state only.

**Interfaces:**
- Consumes: all completed task artifacts.
- Produces: one reproducible portable release candidate and raw verification evidence; no deployment.

- [ ] **Step 1: Update the task ledger before integration**

Record active branch, dirty-tree preservation, task commits, affected files,
last focused verification and remaining gate in
`.superpowers/sdd/unified-cognitive-model/progress.md`.

- [ ] **Step 2: Perform one batched adversarial review against the scenario matrix**

Inspect every intent variant, startup/restart/sleep/session/capability change,
kill switch, worker timeout, stale result, corrupted generation, imported state,
capacity/eviction, protected target, non-root mode and rollback. Batch demonstrated
findings into one fix pass.

- [ ] **Step 3: Run affected-crate tests and formatting checks**

Run: `cargo test -p apollo-engine --quiet`

Run: `cargo test --test unified_cognitive_daemon_contract --quiet`

Run: `cargo fmt --all -- --check`

Run: `git diff --check`

- [ ] **Step 4: Run the single permitted integration pipeline**

Run:

```bash
source scripts/hardware-build-profile.sh
./scripts/pipeline.sh --skip-deploy
```

Expected: workspace tests, Clippy and portable release build succeed under the
hardware profile; manifest reports `adaptive-multicore` on Apple Silicon and
the artifact remains M1-compatible.

- [ ] **Step 5: Capture performance and architecture evidence**

Run bounded synthetic M1 8 GB and M4 16 GB scenarios. Record p50/p95, incremental
cycle time, idle CPU, RSS, stutter, refaults, media underruns, action counts,
no-ops, rollbacks and generation state. Results below 500 cases are explicitly
preliminary.

- [ ] **Step 6: Commit verification artifacts and documentation**

```bash
git add .superpowers/sdd/unified-cognitive-model/progress.md docs/superpowers/specs/2026-09-19-unified-cognitive-model-design.md docs/superpowers/plans/2026-09-19-unified-cognitive-model-implementation.md
git commit -m "docs(cognition): record unified model verification evidence"
```

---

### Task 10: Guarded Deployment and Production Observation

**Files:**
- No source edits unless production evidence demonstrates a P0/P1 correctness defect.
- Production state: `/var/lib/apollo/cognitive/`, `/var/lib/apollo/runtime_metrics.json`, `/var/lib/apollo/journal.jsonl`.

**Interfaces:**
- Consumes: verified portable release artifact and explicit deployment approval.
- Produces: deployed Shadow runtime, then evidence-driven Canary/Active transitions.

- [ ] **Step 1: Show the exact deploy command and obtain explicit approval**

Command to present, not run before approval:

```bash
./scripts/apollo-deploy-gate.sh
```

- [ ] **Step 2: Deploy once through the guarded hardware-profile path**

Do not use bare `cargo build --release`. Preserve the pre-deploy generation and
daemon binaries in the deploy backup produced by the gate.

- [ ] **Step 3: Verify launchd, binary profile and fresh runtime state**

Capture raw `launchctl print`, binary/build manifest, daemon socket status,
active generation, rollout mode and fresh timestamps. A fresh AIS value alone
is not a rollback signal.

- [ ] **Step 4: Observe at least 1,000 cycles before promotion claims**

Compare p50/p95, CPU, RSS, stutter, refaults, media underruns, nominations,
decisions, effects, no-ops, vetoes, learning tiers and rollbacks against the
baseline. Keep protections active even if adaptive rollout returns to Shadow.

- [ ] **Step 5: Record the production verdict without inflating evidence**

Report raw counts and remaining uncertainty. Do not mark a capability absorbed
or production-closed with fewer than its specified cases or without attributable
outcomes.

# Apollo Unified Cognitive Model

**Status:** Proposed canonical architecture
**Date:** 2026-09-19
**Scope:** Cognitive authority, aligned learning, action intent, RSI and DREAM

## 1. Purpose

Apollo will converge from a federation of long-lived specialist models into one
typed, adaptive cognitive model. This model will absorb the useful capabilities
of World Models, JEPA, NARS, Markov, MPC, causal learning, Survival Evolution,
CompanionGraph and the current policy learners into one shared representation,
one decision contract and one versioned cognitive generation.

The target is not a larger voting committee. The target is one model that:

- represents the current machine and user context;
- predicts likely transitions and outcomes;
- reasons about uncertainty, contradictions and causality;
- plans bounded action sequences;
- selects safe prewarm, process, memory, I/O, network, energy and kernel-tuning
  intents;
- learns from attributable real outcomes;
- evolves through the existing RSI and DREAM pipeline without changing its own
  objective or bypassing external safety.

Specialists remain temporary teachers and deterministic oracles during
migration. A specialist is retired from production authority only after its
capability has been absorbed and the unified model demonstrates parity or
better behavior under equivalent evidence and gates.

## 2. Relationship to Existing Designs

This design preserves the safety, privacy, evidence and deployment invariants
defined by the existing Cognitive OS, Unified Learning, Continuity Guardian,
Survival Evolution, Self-Improvement Foundry and DREAM RSI designs.

It supersedes only the assumption that the specialist engines remain permanent
independent cognitive authorities. In the target architecture:

- the Decision Ledger and medallions remain external sources of empirical
  truth;
- Continuity Guardian, process protection, identity validation, permissions,
  budgets, rollback and actuator validation remain external control boundaries;
- RSI and DREAM remain bounded generation-improvement mechanisms;
- the unified cognitive model becomes the only producer of adaptive action
  intent;
- GPU, Metal, Core ML and ANE remain compute backends, never semantic
  authorities.

## 3. Non-Goals

- No kernel extension, private kernel API or arbitrary privileged code.
- No arbitrary code generation or self-modifying executable path.
- No LLM dependency in the control loop.
- No removal of deterministic safety gates, rollback or manual overrides.
- No immediate deletion of current experts or learned state.
- No claim that hardware utilization, model size or AIS alone represents value.
- No persistence of titles, paths, URLs, text, images, audio or reusable PIDs.

## 4. Architectural Invariants

1. **One cognitive authority.** Only the unified model may produce new adaptive
   intents. Specialists may teach, score, validate or shadow, but not independently
   enqueue production actions after their capability is absorbed.
2. **One shared world state.** All heads consume the same immutable,
   revision-bound `WorldStateSnapshot`. No cognitive head samples sensors.
3. **Typed decisions.** Authority is expressed through enums and bounded typed
   payloads, never action-name strings or prefix matching.
4. **Evidence before authority.** Missing or uncertain evidence is neutral.
   Stale, mismatched or correlated evidence cannot be counted as independent
   support.
5. **External safety.** Continuity, identity, protected-process policy,
   permissions, budgets, TTL and rollback are not learnable away.
6. **External objective.** RSI may improve a cognitive generation, but the
   objective, acceptance tests and safety policy live outside the candidate.
7. **Real outcomes close the loop.** Only attributable local outcomes may
   promote durable authority or AIS.
8. **Mechanical recovery wins.** Unfreeze, rollback and release of harmful
   leases retain deterministic priority over model intent.
9. **Bounded cost.** No all-to-all expert voting, unbounded replay, unbounded
   search or synchronous accelerator wait is permitted in the daemon cycle.
10. **Portable cognition.** Hardware-specific capability and calibration are
    scoped by `CapabilityGraph`; imported history cannot silently inherit local
    authority.

## 5. Target Data Flow

```text
Platform events and sensors
          |
          v
WorldStateSnapshot + CapabilityGraph
          |
          v
Unified Cognitive Model
  shared representation
  typed predictive/reasoning/action heads
          |
          v
UnifiedIntent + uncertainty + expected outcome
          |
          v
Continuity + Governance + Identity + Budget arbitration
          |
          v
Existing reversible actuators
          |
          v
Decision Ledger -> Medallions -> attributed outcome
          |                         |
          +------ aligned learning -+
                    |
                    v
             RSI / DREAM candidate
                    |
             shadow -> canary -> promote
```

The hot path performs bounded inference and emits intents. Consolidation,
counterfactual replay, distillation, DREAM search and candidate training run
off-cycle through `ValueScheduler` and latest-wins queues.

## 6. Unified Model Structure

### 6.1 Shared Representation

`UnifiedState` is the single typed representation of the current system. It is
derived from `WorldStateSnapshot`, recent bounded history and capability-scoped
memory.

```rust
pub struct UnifiedState {
    pub identity: CognitiveIdentity,
    pub snapshot_revision: u64,
    pub capability_revision: u64,
    pub feature_schema: FeatureSchemaVersion,
    pub latent: BoundedLatent,
    pub uncertainty: UncertaintyVector,
    pub freshness: FreshnessVector,
    pub regime: SystemRegime,
}
```

`BoundedLatent` is not a free-form vector with implicit semantics. Its regions
are versioned and typed so a generation cannot reinterpret old state silently:

- workload and interaction;
- process and application classes;
- memory, swap and refault behavior;
- CPU scheduling and responsiveness;
- GPU/display/visual activity;
- storage, network and WebFlow;
- media/audio continuity;
- energy and thermal behavior;
- hazard, recovery and survival context;
- temporal and causal context.

JEPA-style representation learning may improve this state, but a deterministic
feature oracle remains available for compatibility checks and rollback.

### 6.2 Internal Typed Heads

The unified model contains heads sharing the same state and generation:

| Head | Capability absorbed | Output |
| --- | --- | --- |
| Representation | JEPA, perceptual and context encoders | shared latent and residual |
| Dynamics | World Models, Kalman and hardware predictor | next-state distributions |
| Temporal | Markov and usage timing | destination, horizon and recurrence |
| Belief | NARS and contradiction tracking | confidence and contradiction bounds |
| Causal | causal graph and medallion summaries | effect constraints and attribution priors |
| Value | policy/RL and utility scoring | bounded multi-objective value |
| Planner | MPC and coordinated planning | short typed strategy |
| Survival | scars and recovery simulations | hazard and recovery preparation |
| Meta | calibration and trust | per-head reliability and abstention |
| Action | current accelerators and governors | typed `UnifiedIntent` candidates |

Heads are not independent voters. They provide typed factors to one policy and
planner. Correlated factors share an `EvidenceOrigin` and cannot multiply their
weight merely because several old engines derived them from the same event.

### 6.3 Action Heads

The action head covers the complete existing adaptive surface:

```rust
pub enum UnifiedIntent {
    Prewarm(PrewarmIntent),
    ProcessBoost(ProcessBoostIntent),
    ProcessThrottle(ProcessThrottleIntent),
    ProcessFreeze(ProcessFreezeIntent),
    ThreadQos(ThreadQosIntent),
    IoPolicy(IoPolicyIntent),
    NetworkPolicy(NetworkPolicyIntent),
    MemoryPolicy(MemoryPolicyIntent),
    KernelTuning(KernelTuningIntent),
    EnergyPolicy(EnergyPolicyIntent),
    Coordinated(CoordinatedIntent),
    Abstain(AbstentionReason),
}
```

Every variant has a closed schema with target class, timing, intensity, TTL,
preconditions, expected outcome and uncertainty. Dynamic sysctl changes are
included as `KernelTuningIntent`; stable boot-time defaults may remain static
configuration but cannot oscillate outside the unified decision path.

Freeze, throttle, purge, memorystatus and global sysctl operations keep their
existing stronger external gates. The model may propose them; it cannot grant
itself authority to execute them.

## 7. Core Contracts

```rust
pub struct CognitiveIdentity {
    pub epoch: u64,
    pub generation: CognitiveGenerationId,
    pub capability_revision: u64,
    pub session_revision: u64,
}

pub enum ExpertId {
    WorldModel,
    Jepa,
    Nars,
    Markov,
    Mpc,
    Causal,
    Survival,
    Companion,
    LearnedPolicy,
    DeterministicOracle,
}

pub struct EvidenceOrigin {
    pub episode: EpisodeId,
    pub signal_family: SignalFamily,
    pub producer: ExpertId,
    pub correlation_group: CorrelationGroupId,
}

pub struct TeacherSignal<T> {
    pub schema: TeacherSchemaVersion,
    pub origin: EvidenceOrigin,
    pub identity: CognitiveIdentity,
    pub payload: T,
    pub confidence: BoundedProbability,
    pub freshness: Duration,
    pub evidence_tier: EvidenceTier,
}

pub struct UnifiedDecision {
    pub identity: CognitiveIdentity,
    pub decision_id: DecisionId,
    pub intent: UnifiedIntent,
    pub expected: ExpectedOutcome,
    pub uncertainty: UncertaintyVector,
    pub support: BoundedSupportSet,
    pub rationale: TypedRationale,
    pub expires_at: MonotonicInstant,
}
```

All collections and payloads have explicit maximum sizes. Deserialization
rejects unknown required fields, invalid enum values, NaN, infinity, stale
identities and incompatible schema revisions.

## 8. Provenance and Decision Ownership

The current `ActionAccumulator` records phase counters but ultimately reduces
actions to `Vec<RootAction>`. That loses the typed nomination context needed by
a real single authority. The migration must replace this reduction with an
envelope:

```rust
pub struct ActionNomination {
    pub source: NominationSource,
    pub source_identity: CognitiveIdentity,
    pub origin: EvidenceOrigin,
    pub intent: UnifiedIntent,
    pub expected: ExpectedOutcome,
    pub uncertainty: UncertaintyVector,
}
```

During migration, experts submit nominations. The unified model may absorb,
transform or reject them. A nomination is not an approved action.

The production invariant is:

```text
expert observation/teacher signal
  -> typed nomination
  -> unified cognitive decision
  -> external governance permit
  -> actuator receipt
```

No late action may be committed as a teacher target merely because it was
already appended to an accumulator. Teacher signals are admitted only after
identity, provenance, semantic equivalence and outcome eligibility checks.

## 9. Evidence, Medallions and Credit

The Decision Ledger and medallion pipeline are not absorbed as mutable model
memory. They remain the external record against which the model is judged.

The model consumes bounded, typed summaries:

- Bronze: observation, simulation or imported history; no authority.
- Silver: comparable local evidence or falsification; calibration only.
- Gold: attributable, closed local outcome satisfying causal and safety gates.

Rules:

- duplicate and correlated observations contribute once;
- a no-op cannot become a positive treatment;
- blocked or stale actions teach gate/context behavior, not actuator effect;
- negative outcomes remain available and lower confidence;
- imported M1/M4 history starts as Bronze until revalidated locally;
- only Gold may increase durable action authority or AIS;
- retirement and degradation remain possible after promotion.

AIS will reflect calibrated coverage, attributable utility, causal closure,
safe abstention and retained performance. It will not reward model size,
simulation count, GPU/ANE use or raw number of proposals.

## 10. Aligned Learning

### 10.1 Online Learning

Each closed episode produces one `LearningEpisode` joining:

- the exact `UnifiedState` identity;
- the proposed and admitted intent;
- gate transformations or vetoes;
- actuator receipt;
- outcomes at the configured horizons;
- evidence tier and attribution quality;
- continuity and user-impact metrics.

All heads update from this shared episode. Head-specific labels are projections
of the same truth, not separately reconstructed histories.

### 10.2 Specialist Distillation

During migration, each expert acts as a teacher only for its declared domain.
Its output is accepted as `TeacherSignal<T>`, never as direct authority.

Distillation uses three checks:

1. semantic compatibility with the typed head;
2. agreement with deterministic or empirical oracles where available;
3. no degradation on held-out replay and live shadow evidence.

Family-wide hard vetoes cannot be learned from sparse distillation evidence.
Distilled priors are advisory until local Gold establishes authority.

### 10.3 Shared Generation

A `CognitiveGeneration` contains:

- feature schema and shared representation;
- all typed head parameters;
- calibration and abstention thresholds;
- planner and value parameters;
- capability compatibility declaration;
- training evidence digest;
- immutable parent generation and mutation provenance.

Promotion and rollback operate on the complete generation. Per-head canaries are
allowed during migration, but production never assembles an unrecorded mixture
of incompatible head versions.

## 11. RSI and DREAM

RSI improves a bounded `CognitiveGenerationCandidate`; it never edits the live
generation in place.

```text
Gold/Silver learning episodes
  -> residual and failure analysis
  -> Foundry candidate family
  -> DREAM search-order and counterfactual replay
  -> bounded candidate generation
  -> deterministic oracle checks
  -> historical replay
  -> live shadow
  -> MicroCanary
  -> MutationAuthority
  -> generation promotion or rejection
```

DREAM is integrated across the whole model:

- dynamics supplies counterfactual transitions;
- JEPA supplies representation residuals;
- causal constrains invalid explanations;
- NARS exposes contradictions;
- MPC tests short action sequences;
- Survival supplies rare crisis episodes;
- medallions provide external outcome truth;
- Meta selects uncertain or high-value replay regions.

DREAM may choose search order and candidate emphasis. It cannot fabricate Gold,
change the objective, bypass Continuity, expand the actuator catalog or promote
a generation.

The external objective is lexicographic:

1. safety and recoverability;
2. user continuity and media/interaction quality;
3. avoidance of memory, thermal and I/O crises;
4. attributable latency and throughput improvement;
5. energy and internal compute cost;
6. calibrated knowledge coverage.

## 12. Capability Absorption Map

| Existing capability | Unified destination | External component retained |
| --- | --- | --- |
| JEPA | representation and residual head | deterministic feature oracle |
| World Models | dynamics and counterfactual head | evidence store and replay fixtures |
| Markov | temporal transition and prewarm head | cache-only micro-canary protocol |
| NARS | belief, contradiction and confidence head | conformance oracle during migration |
| MPC | bounded planner head | deterministic planner oracle |
| Causal | causal constraint and attribution head | causal ledger summaries |
| Survival Evolution | hazard/recovery head and rare replay | bounded scar archive |
| CompanionGraph/Janelia | structural priors and teacher features | import provenance and schema validator |
| Learned Policy/RL | value and policy heads | outcome evaluator |
| ReflexBroker | low-latency action head | deterministic fallback and TTL machinery |
| Sysctl/prewarm/governors | typed action heads | privileged actuator adapters |
| Medallions | calibrated evidence summaries | authoritative external record |
| RSI/Foundry/DREAM | whole-generation evolution | external MutationAuthority |
| Metal/Core ML/ANE | execution backend selection | CPU oracle and backend health |

An item is considered absorbed only when production no longer needs its old
engine to create decisions and the unified head passes its parity gate.

## 13. Migration Strategy

### Stage 0: Preserve and Baseline

- Track the current cognitive core files in version control.
- Freeze schemas and collect baseline decisions, outcomes and resource cost.
- Add tests for every current action family and direct producer.
- Keep current runtime behavior unchanged.

### Stage 1: Close Provenance

- Replace lossy late `RootAction` collection with typed nominations.
- Preserve source, identity, evidence origin and expected outcome end to end.
- Reject unclaimed, mismatched and stale nominations.
- Stop unconditional teacher-target commits.

### Stage 2: Establish Shared State

- Introduce the versioned `UnifiedState` representation.
- Adapt each expert to consume the shared state and emit typed teacher signals.
- Run the unified heads in Shadow against deterministic and specialist oracles.

### Stage 3: Absorb Capabilities

Absorb one domain at a time in dependency order:

1. representation and calibration;
2. dynamics and temporal prediction;
3. belief and causal constraints;
4. value and bounded planning;
5. prewarm and soft reversible actions;
6. memory, network, I/O and energy policies;
7. throttle, freeze, purge and kernel tuning proposals;
8. survival and coordinated strategies.

Each capability advances independently through Shadow and Canary, but promoted
heads are packaged into a coherent generation.

### Stage 4: Unify Planning and Policy

- Make the unified planner the only source of adaptive intent.
- Move specialists to teacher/oracle mode.
- Verify that no specialist or maintenance path directly creates a production
  action outside deterministic recovery.

### Stage 5: Retire Specialist Authority

- Retire a specialist only after parity, resource and safety acceptance.
- Keep compact conformance fixtures and an optional offline oracle.
- Remove duplicated hot-path inference and persistence after rollback coverage
  is proven.

## 14. Per-Capability Parity Gate

A capability can be absorbed only after all conditions hold:

- at least 500 eligible shadow cases and 15 minutes of healthy operation;
- at least 500 canary cases where opportunities exist;
- zero protected-target or identity violations;
- zero unhandled rollback failures;
- at least 99% deadline completion;
- semantic agreement within the domain-specific oracle tolerance;
- no more than 10% p95 regression and total p95 below 75 ms;
- no sustained increase in stutter, refaults, media underruns or energy;
- equal or better attributable utility than the specialist baseline;
- calibrated abstention when evidence is unavailable;
- successful rollback to the parent generation.

Rare disruptive capabilities use replay plus naturally occurring eligible cases;
Apollo never creates a crisis to fill a counter.

## 15. Persistence and Portability

Persist the model as a versioned generation bundle:

```text
/var/lib/apollo/cognitive/
  active-manifest.json
  generations/<generation-id>/
    manifest.json
    shared-state.bin
    heads.bin
    calibration.bin
    evidence-digest.json
```

Requirements:

- atomic manifest swap and parent-generation rollback;
- owner-only write permissions;
- checksums and bounded file sizes;
- no direct deserialization into unbounded allocations;
- explicit feature, contract and capability schema versions;
- hardware calibration separated from portable knowledge;
- old expert state imported as Bronze teacher history;
- M1, M4 and future chips share the model contract while local backend and
  actuation calibration remain capability-scoped.

The initial total generation budget is 16 MiB on disk and 32 MiB incremental
RSS. Promotion requires evidence that these budgets do not harm continuity.

## 16. Performance and Complexity

The runtime must remain bounded and subquadratic in active candidates.

- Representation update: `O(F)` for bounded feature count.
- Head inference: `O(H * D)` with fixed head count and bounded latent width.
- Candidate selection: `O(C log K)` with fixed top-K, never all-pairs voting.
- Planner: bounded beam width and horizon inherited from MPC/Survival limits.
- Evidence deduplication: indexed by origin and correlation group.
- Accelerator work: asynchronous, latest-wins, capability-cancelable.

The daemon cycle never waits for DREAM, training, replay, Metal, Core ML or
persisted writes. A stale result is discarded rather than blocking the current
cycle.

Targets:

- less than 1 ms incremental bounded work in the critical path;
- idle CPU below 1% attributable to optional cognition;
- no more than 32 MiB incremental RSS for the active model;
- p95 below 75 ms and no more than 10% regression from baseline;
- no new Apollo-attributable microstutter or media underrun.

## 17. Dashboard and Diagnostics

Expose honest model state:

- active generation and parent;
- shared-state schema and capability revision;
- per-head mode: teacher, shadow, canary, absorbed or retired;
- per-head calibration, uncertainty and freshness;
- nominations, model decisions, gate vetoes, actuator effects and no-ops;
- contribution by typed head without presenting it as independent authority;
- correlated evidence removed;
- Gold/Silver/Bronze learning episodes;
- RSI/DREAM candidates, rejection reason and promoted generation;
- resource cost by CPU, Metal, Core ML and effective backend;
- exact blocker when an action family abstains.

`CognitiveCore proposed` must mean a decision created by the model, not an
action copied from another producer. `materialized` must mean a semantically
matching typed intent survived governance. `executed` and `effect` remain
separate.

## 18. Test Matrix

### Contract tests

- schema evolution, size bounds, invalid enums, NaN and corrupt checkpoints;
- stale epoch, session, capability and generation identities;
- exact typed matching for all `UnifiedIntent` variants;
- deduplication of correlated teacher evidence;
- no family-wide veto from sparse distilled evidence.

### Learning tests

- one closed episode trains all relevant heads from the same outcome;
- blocked, no-op, failed, reverted and successful actions remain distinct;
- Bronze and simulation never grant production authority;
- negative Gold can degrade or retire a learned behavior;
- imported state cannot inherit local Gold authority.

### Action tests

- prewarm, QoS, nice, I/O, network, memory, energy and boost;
- throttle, freeze, purge, memorystatus and sysctl with external gates;
- coordinated intent deduplication and ordering;
- protected process, recycled PID, stale target and expired TTL;
- rollback and unfreeze priority over new model intent.

### RSI and DREAM tests

- candidates cannot alter objectives, gates or actuator catalog;
- deterministic replay and candidate provenance;
- late or out-of-order results cannot replace a newer generation;
- shadow/canary rejection leaves the active generation unchanged;
- atomic promotion and rollback after restart.

### Scenario tests

- M1 8 GB and M4 16 GB simulated capability graphs;
- coding/build plus browser and swap;
- videoconference plus refault pressure;
- game/render plus thermal and GPU pressure;
- WebFlow plus network/audio activity;
- wake, sleep, session change and disconnected context agent;
- no accelerator, denied permissions and stale sensors;
- survival recurrence and naturally occurring crisis recovery.

### Architectural tests

- Graphify/code query proves one adaptive action producer;
- no specialist directly reaches `RootAction` or an actuator;
- all cognitive inputs originate from `WorldStateSnapshot` or closed learning
  episodes;
- all durable authority changes originate from attributable Gold;
- all live generations have a valid parent and rollback artifact.

## 19. Definition of Done

The architecture is complete when:

1. every adaptive action family, including prewarm and dynamic sysctl, is
   represented by a typed unified intent;
2. the unified model is the sole adaptive decision producer;
3. World Models, JEPA, NARS, Markov, MPC, causal, Survival and policy learning
   have passed capability-specific absorption gates;
4. specialists no longer perform duplicate hot-path inference;
5. all heads learn from the same attributed episode and external evidence
   hierarchy;
6. RSI/DREAM proposes and promotes complete, rollbackable cognitive generations;
7. Continuity, safety, identity, permissions and rollback remain independently
   enforceable;
8. M1, M4 and simulated future hardware pass the same contracts with
   capability-derived budgets;
9. production metrics distinguish proposal, admission, execution, effect and
   learning credit;
10. the deployed generation meets latency, CPU, RSS, continuity and rollback
    acceptance criteria.

## 20. First Implementation Boundary

The first implementation slice will not attempt to train the final model. It
will establish the authority boundary required to build it correctly:

1. make the existing cognitive core files tracked and reproducible;
2. introduce typed `ActionNomination` provenance;
3. stop unconditional late-action teacher commits;
4. require semantic identity between nomination, model decision and
   materialized action;
5. add metrics and tests proving which component actually produced each
   decision;
6. preserve current behavior behind Shadow until parity is measured.

This boundary fixes the current rubber-stamp behavior without prematurely
removing any specialist. It creates the trustworthy training surface on which
the shared representation, aligned heads and whole-generation RSI can be built.

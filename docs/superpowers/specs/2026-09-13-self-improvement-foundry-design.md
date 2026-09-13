# Apollo Self-Improvement Foundry: Shadow Design

## Purpose

Add the first controlled step toward recursive self-improvement. Apollo will
detect weaknesses in its own operation, express a bounded improvement
hypothesis, replay that hypothesis against existing evidence, and retain an
auditable verdict. This release cannot apply a candidate, change authority,
modify source code, deploy a binary, or award AIS credit.

Success means Apollo can answer: what weakness was detected, which tunable it
would change, why it expects improvement, what historical evidence was replayed,
whether the candidate beat the current configuration, and why it remains
blocked from application.

## Existing Foundations

- `ClosedLoopFunnel` proves hypothesis, experiment, causal-credit, policy-update,
  and later-decision lineage.
- `TelemetryMedallion` and `EvidencePromotionStore` own evidence qualification.
- `DecisionLedger` owns decision identity, outcome, attribution, and replay.
- `LearnableParams::validate` owns parameter clamps.
- `PolicyRollbackGuard` owns recovery from harmful adaptive shifts.
- `ContinuityGuardian`, Hazard, and the mediator remain the only safety and
  mutation authorities.
- Janelia remains a shadow specialist. Its eligibility verdict may inform a
  weakness diagnosis but cannot authorize a Foundry candidate.

The Foundry consumes these contracts and creates no parallel truth source.

## Scope

### Included candidate families

The initial closed catalog contains only optional, reversible tuning domains:

1. `OptionalCadence`: run an optional model less or more often within its
   existing hard bounds.
2. `ComputeRouting`: prefer an already available CPU, Metal, or Core ML backend
   for a job class when measured cost and quality support it.
3. `ExplorationRate`: adjust an existing bounded exploration percentage without
   bypassing opt-in, Continuity, privacy, or canary budgets.
4. `ReasoningBudget`: adjust optional worker or time budgets inside existing
   CapabilityGraph-derived ceilings.

Each family declares a finite parameter ID, current value, proposed value,
minimum/maximum, and unit. Arbitrary strings cannot identify a tunable.

### Explicitly excluded

- Safety, pressure, thermal, purge, freeze, throttle, memorystatus, sysctl,
  protected-process, privacy, Hazard, Continuity, rollback, or authority gates.
- Rust/source generation, compilation, signing, installation, daemon restart,
  root operations, network access, or dynamic library loading.
- New actuator families or direct mutation of `LearnableParams`.
- AIS, Gold, trusted-model, or causal-credit changes.
- Recursive modification of the Foundry, replay evaluator, objective, or gates.

## Architecture

`SelfImprovementObserver` receives one immutable bounded snapshot per evaluation
interval. It converts existing metrics into typed `ImprovementSignal` values.
It does not sample sensors or inspect processes.

`ImprovementHypothesisGenerator` applies a closed rule catalog. A rule may emit
one hypothesis only after its minimum sample count, freshness, and evidence
quality requirements are met. Missing data produces `InsufficientEvidence`,
never an inferred weakness.

`ImprovementCandidateBuilder` resolves a hypothesis to exactly one typed
tunable. It reuses the current parameter validator and rejects non-finite,
out-of-range, no-op, safety-adjacent, or unsupported proposals.

`ImprovementReplayEvaluator` evaluates current and proposed configurations over
the same retained, settled evidence windows. It cannot execute actuators. The
evaluator is deterministic and returns an explicit coverage count, utility
delta, p95 delta, estimated CPU/energy delta, regressions, and uncertainty.

`SelfImprovementFoundry` owns orchestration, deduplication, lifecycle,
persistence, and metrics. It has no reference to the mediator, actuators,
deployment scripts, filesystem paths outside its checkpoint, or root APIs.

## Data Contracts

```text
ImprovementSignal {
  signal_id, observed_revision, kind, sample_count,
  current_value, baseline_value, confidence, evidence_ids
}

ImprovementHypothesis {
  hypothesis_id, signal_id, family, objective,
  expected_direction, minimum_effect, expires_revision
}

ImprovementCandidate {
  candidate_id, hypothesis_id, parameter, current, proposed,
  bounds, evidence_ids, created_revision, expires_revision
}

ImprovementReplayVerdict {
  candidate_id, replay_id, evidence_digest, samples,
  baseline_utility, candidate_utility, p95_delta,
  estimated_cpu_delta, estimated_energy_delta,
  regressions, uncertainty, disposition, reasons
}
```

IDs are stable hashes of versioned canonical numeric fields and existing
evidence IDs. Hash collisions fail closed. Evidence IDs remain the source of
truth; the Foundry does not mint causal evidence.

Lifecycle:

```text
Detected -> Proposed -> ReplayQueued -> Replayed -> Beneficial | Harmful |
Inconclusive | Rejected | Expired
```

There is deliberately no `Applied` state in schema version 1.

## Detection Rules

The first release implements a small catalog rather than a learned generator:

- `OptionalWorkWithoutValue`: sufficient settled windows show repeated work,
  no later decision influence, and measurable optional cost. Candidate reduces
  cadence or budget by one bounded step.
- `BackendDominated`: the same job class has enough comparable results and one
  available backend loses on deadline/quality plus latency or energy. Candidate
  changes only its preference order.
- `ExplorationUnproductive`: enough admitted exploration windows settle without
  causal yield while overhead remains measurable. Candidate reduces the rate by
  one bounded step. Blocked/deferred opportunities are excluded.
- `ReasoningDeadlinePressure`: optional reasoning repeatedly misses deadlines or
  causes stale results while control-loop p95 remains otherwise healthy.
  Candidate reduces optional workers or budget by one step.

No rule increases aggressiveness in version 1. A later design may allow bounded
increases after the replay contract has live evidence.

## Replay and Objective

Replay operates only on settled, local, schema-compatible Decision Ledger and
backend evidence. Control and candidate evaluate identical episode IDs and
context strata. Unmeasured, censored, stale, cross-session, or authority-
ineligible episodes do not enter either arm.

Objective order is lexicographic:

1. No new safety, rollback, continuity, media, or stutter regression.
2. No control-loop p95 increase above 5% or the existing 75 ms ceiling.
3. Preserve decision quality and causal yield.
4. Reduce optional CPU, energy, deadline misses, or stale work.

A candidate is `Beneficial` only with at least 50 comparable episodes, at least
5 distinct workload strata, uncertainty at or below 0.20, no safety regression,
and one measured improvement of at least 10% in optional cost or 5% in latency.
These thresholds are versioned constants with rationale in code. Fewer samples
produce `Inconclusive`, not rejection.

## Bounds and Scheduling

- At most 64 retained signals, 32 hypotheses, 16 candidates, and 32 verdicts.
- At most one pending replay and one worker job.
- Latest compatible candidate wins within the same parameter family; unrelated
  candidates remain FIFO.
- Evaluation runs through `ValueScheduler` at utility QoS, never the control
  thread, and is cancelled by sleep, kill switch, pressure, thermal stress,
  session/capability revision, or Continuity budget withdrawal.
- Maximum replay input is 512 episodes; excess input uses deterministic
  stratified reservoir selection.
- Reception performs only identity, digest, size, range, and deadline checks.
- Target overhead: less than 0.1 ms per observation cycle, less than 8 MiB RSS,
  and no synchronous persistence in the hot path.

## Persistence

Checkpoint: `self_improvement_foundry.json`, atomic mode `0600`, schema versioned,
maximum 1 MiB. Persist hypotheses, candidates, terminal verdicts, dedup IDs, and
source high-water marks. Do not persist raw telemetry or duplicate ledger
episodes.

Restart cancels in-flight work and reconstructs one pending replay from an
unexpired compatible candidate. Clock regression, corrupt input, oversized
state, unknown enum values, or identity mismatch preserve no authority and
reset to an empty Shadow state with a diagnostic counter.

## Observability

Status and dashboard report:

```text
Foundry shadow detected/proposed/replayed beneficial/harmful/inconclusive
candidate family + parameter
coverage/strata/uncertainty
estimated utility/p95/cost delta
blocker and last terminal reason
```

All counters derive from retained lifecycle records or source high-water deltas.
The dashboard labels results `would-improve` and never `improved`. A zero
denominator renders `unknown`.

## Tests

- Each catalog rule emits only after sufficient fresh evidence.
- Missing/stale/censored/deferred data cannot become negative evidence.
- Every excluded safety-adjacent parameter is rejected.
- Non-finite, out-of-range, no-op, expired, duplicate, and hash-collision inputs
  fail closed.
- Baseline and candidate replay use identical episode IDs and context strata.
- Insufficient coverage is inconclusive; harm is harmful; qualified improvement
  is beneficial.
- Sleep, pressure, identity changes, cancellation, late worker results, restart,
  hostile persistence, capacity, eviction, and deduplication preserve bounds.
- The Foundry cannot access mediator or actuator APIs; a compile-time boundary
  test and dependency check enforce this.
- Existing Janelia, causal-credit, World Model, Continuity, AIS, and rollback
  tests remain unchanged and pass.
- Replay benchmark verifies bounded CPU/RSS and no control-loop wait.

## Delivery

Implementation is incremental but kept in one coherent task:

1. Types, validation, lifecycle, persistence, and unit tests.
2. Read-only signal adapters and deterministic replay evaluator.
3. ValueScheduler worker integration and runtime status.
4. Dashboard and end-to-end replay test.
5. Focused tests, affected-crate tests, formatting, diff check, adversarial
   review, and release compilation.

Deployment is excluded from this design. The first deployed version, when
separately approved, remains Shadow and cannot apply any candidate.

## Future RSI Stages

Schema version 1 establishes trustworthy proposal and evaluation. Separate
future designs are required for human-approved configuration Canary, automatic
promotion/rollback, constrained policy-language changes, source-code candidates,
and finally modification of the improver itself. Each stage must retain an
immutable external objective and an authority boundary outside the daemon.

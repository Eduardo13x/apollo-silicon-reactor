# Expandable Experience Dynamics Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans. One production owner and one Cargo lane; read-only audits may run independently.

**Goal:** Implement the full six-part experience-learning objective on Apollo's existing Core.

**Architecture:** Typed source events retain their precision and scope. Bounded
multi-scale memory supplies contextual hypotheses to the existing arbiter, while
real measured outcomes and controlled pairs govern durable policy learning.

**Tech Stack:** Rust workspace, existing macOS native adapters, existing browser
telemetry, public Apple profiling tools and current launchd deployment tooling.

**Spec:** `docs/superpowers/specs/2026-11-07-experience-dynamics-design.md`

## Global Constraints

- Preserve the entire shared dirty tree, learning state, safety and Continuity.
- No new privileged actuators, private API writing, consciousness claims or fake Gold.
- Native and instrumented observations stay distinct; missing data stays absent.
- Explicit bounded state/cardinality, indexed updates and measured complexity.
- Full release/deploy only after integrated verification and explicit approval.

## Review Focus

- Context changes midway through a measurement must not relabel earlier samples.
- Delayed, duplicated, restored or backwards-clock events must not gain freshness.
- Pressure, media, pause, sleep or denied permissions cancel optional preparation.
- New dimensions/backends cannot silently reinterpret old learned state or authority.
- Apparent gains must survive no-action comparisons and include Apollo overhead.

## Task 1: Trustworthy Context And Indexed Cohorts

Files: `perceptual/adapters/macos_observer.rs`, `perceptual_regime.rs`, a new
`perceptual_experience.rs`, `engine/mod.rs`, daemon `main.rs`, metrics and tests.

Interfaces: `PerceptualCaptureScope`, `PerceptualEvidenceHistory::record_at_receipt`,
`expire`, `clear`, `associations`; captured evidence is observational only.

- [x] Reproduce mixed-foreground native windows, default-context daemon wiring,
  mixed-mode/foreground comparisons and adversarial family cardinality.
- [x] Implement bounded immutable receipt-context history, scope invalidation,
  equivalent cohort partitioning and bounded family selection.
- [x] Wire both current adapters at ingestion, remove retrospective default join,
  publish refusal/truncation metrics and preserve old payload defaults.
- [x] Verify scoped tests, one review and affected-crate/daemon checks.

## Task 2: Registry And Multi-Scale Experience

Files: new `experience_dynamics/{registry,memory,types}.rs`, adapters and
WorldState/Core input contracts; reuse FeatureStore and availability masks.

Interfaces: `ExperienceSignalDescriptor`, `ExperienceObservation`,
`ExperienceContextKey`, `ExperienceDynamics::{ingest,snapshot,restore}`.

- [x] Pin version/unit/freshness/privacy limits and direct-vs-proxy contracts.
- [x] Implement indexed bounded cohorts, fast/seconds/minutes distributions,
  surprise, adaptation, retention and transactional versioned persistence.
- [x] Prove no all-pairs work with operation counts and size-scaling benchmarks;
  test unknown schemas, overflow, wake, restore, drift and availability changes.

## Task 3: Measured Chains And Source Coverage

Files: perceptual adapters, `context_agent.rs`, context-agent native bridge,
browser adapter, `scripts/analysis/presentation_trial.*`, signal registry.

Interfaces: typed episode/parent identities, stage timing intervals and explicit
clock-error bounds; `ExperienceChain` distinguishes traced and hypothetical edges.

- [x] Map feasible public/cooperative producers and make coverage gaps explicit.
- [x] Add safe measured sources for content readiness, launch, scheduling/audio
  and rendering only where the platform or participating application exposes them.
- [x] Build bounded temporal chains without inferring cause from co-occurrence.
- [ ] Validate against real profiling traces, including delayed source transport
  and clock mismatch. Do not claim arbitrary third-party app internals are visible.
  Live macOS/Chromium capture, frame-hitch comparison and paired host measurements
  belong to Task 6's explicit integration gate; fixtures do not replace that run.

## Task 4: Core Interpretation And Cost-Aware Preparation

Files: unified state/heads/runtime, daemon Markov tick, ValueScheduler,
prewarm executor and Ledger integration.

Interfaces: `ExperienceHypothesis`, `ExperiencePreparationEstimate` and immutable
Core context; hypotheses advise, existing arbiter owns every action.

- [ ] Feed comparable temporal features to Core/WorldModel with uncertainty.
- [ ] Estimate expected latency saved minus measured RAM/energy/interference cost;
  choose preparation size/time through current Markov gates and safe catalog.
- [ ] Wire cancellation, identity, TTL, duplicate and no-op outcomes end to end.
- [ ] Test media/build/swap/game scenarios, stale plans and no-action winners.

## Task 5: Verified Stable Policy Memory And Evolution

Files: existing medallions, paired verification, RLCD, WorldModel, RSI and
versioned experience persistence; no separate reward engine.

- [ ] Link each measured forecast/action/outcome to original context and horizon.
- [ ] Learn contextual stable choices from attributable local controlled pairs;
  retain failures, abstentions and negative evidence without fabricated credit.
- [ ] Invalidate/decay across drift, app/hardware/capability/schema changes and
  let RSI propose bounded registered evolution only through existing gates.
- [ ] Demonstrate a later comparable decision improves over the prior policy
  and a simpler/no-action baseline; separate observational and causal results.

## Task 6: Integration And Live Acceptance

- [ ] Dashboard: measured/proxy coverage, temporal surprise/bottleneck, expected
  preparation benefit/cost, refusal, overhead and verified learning, not sentience.
- [ ] Full suite, privacy scan, bounded-complexity benchmarks, release manifest,
  isolated E2E, source hashes and one guarded deployment.
- [ ] Observe at least 1,000 eligible cycles, p95 <75 ms and <10% regression;
  compare net energy, actual interaction tails, refaults and media interruptions.
- [ ] Audit every full-goal requirement before marking complete. Task 1 alone,
  green tests, AIS growth or hypothetical predictions cannot complete the goal.

Commit boundaries (when requested): perception-context correctness; typed registry
and temporal memory; measured chains; Core/preparation integration; verified policy
evolution; deployment/acceptance evidence. Do not commit unrelated current-tree work.

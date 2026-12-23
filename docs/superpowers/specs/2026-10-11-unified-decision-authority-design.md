# Apollo Unified Decision Authority Design

## Goal

Keep Apollo's specialist intelligence while making adaptive action selection, compute cost, safety vetoes, execution, and learning one explainable end-to-end system. This is an incremental refactor of the current `CognitiveRuntime`, not a second planner or a rewrite of NARS, JEPA, World Model, RLCD, Gold, Foundry, or RSI.

## Current-State Findings

- `CognitiveRuntime` and `UnifiedHeads` already select typed adaptive nominations, apply RLCD/generation authority, enforce action budgets, and classify Apply/Recommend/Abstain outcomes.
- The daemon projects only selected Apply decisions; materialization and admission have conservation accounting from the preceding funnel work.
- `ActionNomination` has world identity and evidence provenance; the phase-1 implementation now assigns a bounded `ProposalId` at planner ingress. Terminal records and selected Apply context can therefore be correlated without persisting proposal payloads.
- `RootAction` remains a shared execution vector for Unified and mechanical producers. Mechanical recovery/restoration and urgent unfreeze are legitimate independent paths; ordinary adaptive actions must not silently bypass Unified selection.
- Specialist scheduling and optional-compute budgets exist in multiple subsystems, but are not represented by one auditable tiered per-cycle budget and work-admission explanation.
- The current uncommitted phase-1 implementation adds terminal accounting for decisive veto and planner input overflow, early-failure source/reason records, selected-Apply identity through the durable ledger, mechanical exception counts, and compact dashboard diagnostics. Preserve it.

## Architecture

`WorldStateSnapshot → bounded specialist evidence/proposals → CognitiveRuntime/UnifiedHeads → independent Safety/Continuity/OS vetoes → materialize/admit → actuator → DecisionLedger → measured outcome → RLCD/Gold`

RSI/Foundry remain on a separate proposal path: replay, shadow, canary, measured evidence, then existing promotion authorization. They never materialize production actions or override the runtime's safety gates.

### Authority and identities

- `CognitiveRuntime` remains the sole selector for ordinary adaptive actions. Specialists may provide nominations, evidence, confidence, uncertainty, cost estimates, and provenance only.
- A bounded `ProposalId` identifies each nomination within `(daemon_epoch, world_revision, sequence)`. It is carried in planner terminal records and through materialization/admission/execution for selected Apply decisions, where it is joined to the existing durable `DecisionId`.
- Every accepted proposal has exactly one planning terminal: Apply, Recommend, Hold/Abstain, Reject, Duplicate, or CapacityDrop, with a typed reason and responsible stage. Requests that fail before planning (missing/stale state, generation mismatch, malformed teacher input) also terminate every nomination explicitly.
- Downstream terminal transitions remain correlated to that ProposalId/DecisionId. Diagnostic history is bounded and must not persist process names, raw paths, URLs, titles, or other user content.
- Safety, Continuity/Survival, kill switch, process protection, OS capability, and actuator identity checks remain independent vetoes. Unified cannot turn a veto into Apply.
- Mechanical execution is restricted to an explicit allowlist of restorative/urgent actions and existing deterministic maintenance owners. Every other producer must submit a typed nomination or receive an explicit migration blocker.

### Compute tiers and backpressure

- `Control`: essential sensing, selector, safety, recovery, and bounded actuator execution; must not wait on deep models.
- `Decision`: Markov/World Model/RLCD predictions on meaningful context change or adaptive cadence; consume only identity-valid latest results.
- `Research`: JEPA/NARS deep work, simulations, Foundry/RSI, calibration and consolidation; low-priority, bounded, cancellable.
- A per-cycle budget reports quotas, consumption, deferrals, cancellations, and reasons. Due work with no connected consumer is counted separately by tier, so it cannot be presented as merely budget-deferred or as executed work. Backpressure deduplicates equivalent `(world identity, proposal semantics, model revision)` work and applies latest-wins to optional queues. It never raises limits or bypasses Continuity automatically.
- Scheduler changes begin in shadow and cannot alter the production decision path until resource and latency evidence passes the existing rollout gates.

### Learning and outcome integrity

- Execution is not reward. Only measured, attributable outcomes update RLCD/Gold; harmful results, no-ops, failures, reversions, censored windows, and unmeasurable outcomes remain distinct.
- Existing DecisionLedger, second measurement, causal attribution, rollback lineage, durable RLCD ACK, medallion tiers, and AIS gates remain authoritative.
- RSI proposals require replay → shadow → micro-canary → evidence → existing promotion authorization; no evidence is fabricated and no promotion is inferred from activity counts.

## Delivery Phases

1. **Trace and diagnose, behavior-neutral.** Enforce planner conservation, add bounded ProposalId terminal records, wire the selected Apply lineage to DecisionId, classify mechanical producers, and expose terminal reasons. No threshold or actuation change.
2. **Unify contracts and authorities.** Migrate ordinary adaptive bypasses to nominations; retain and test only explicit restorative/urgent mechanical exceptions. Keep independent vetoes outside Unified.
3. **Cognitive cost control.** Add tiered budgets, adaptive cadence, contextual reuse, deduplication, bounded latest-wins queues, cancellation and backpressure. Shadow first; no automatic budget relaxation.
4. **Causal/RSI validation and rollout.** Validate positive/negative/censored/reverted outcomes, restart and persistence, scenario matrix, performance, and RSI authorization. Promote only via existing evidence gates.

## Acceptance

- Every nomination in all planner/runtime branches receives exactly one terminal reason; terminal totals conserve input counts, including veto, capacity overflow, duplicate replacement, invalid state and shutdown/restart scenarios.
- Every Apply either reaches a named materialization/admission/execution terminal or records a precise failure. Selected Apply ProposalId joins to exactly one DecisionId; no candidate is silently dropped or double counted.
- Every production adaptive RootAction is sourced from Unified Apply. Mechanical exceptions are enumerated, tested, and limited to restorative/urgent or explicitly deterministic maintenance work.
- Safety/Continuity/OS vetoes remain independently enforced; RSI and specialists cannot actuate.
- Optional compute is bounded, cancellable, identity-scoped and backpressured; control does not wait for deep work.
- RLCD/Gold receive only attributable measured evidence; terminal negative, failure, no-op, censor, rollback and unavailable remain distinct.
- Representative healthy and stressed scenarios keep control p95 below 75 ms with no sustained >10% regression to captured baseline; no UX/stutter regression attributable to Apollo.
- Workspace and daemon verification pass; deployment remains a separate action and is not part of this implementation unless separately requested.

## Scenario Matrix

No candidates; one/many candidates; decisive veto; stale identity; generation mismatch; missing world state; malformed teacher; nomination/ranking/abstention/action capacity; duplicate winner in either arrival order; rollout shadow/canary/active; missing bridge; materialization failure; admission policy/budget/concurrency/stale block; PID reuse; actuator no-op/failure/revert; delayed or censored outcome; sleep/wake/session/capability revision; kill switch; pressure/thermal/media/build; queue saturation; worker timeout/out-of-order result; restart with pending ledger work; RSI replay/shadow/canary with insufficient evidence.

## Explicit Non-Goals

No new actuator families, no changed Apply floors, no weakening of Continuity or Safety, no automatic `app > 0` success criterion, no hardware-specific M1/M4 decision branches, no model rewrite, no generated user-content persistence, and no deploy/push as part of code implementation.

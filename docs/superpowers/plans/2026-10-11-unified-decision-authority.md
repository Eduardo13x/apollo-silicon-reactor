# Unified Decision Authority Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox syntax.

**Goal:** Complete a single explainable adaptive decision and learning path around Apollo's existing CognitiveRuntime, while bounding optional cognitive work and preserving independent safety vetoes.

**Architecture:** Retain `CognitiveRuntime`/`UnifiedHeads` as adaptive selector; add a bounded candidate lineage that travels through planner terminals and selected action receipts; explicitly classify remaining mechanical producers. Add tiered scheduling/backpressure only after the behavior-neutral trace is complete; retain DecisionLedger/RLCD/Gold/RSI authorization.

**Tech Stack:** Rust workspace, serde-compatible metrics/ledger contracts, existing scheduler, DecisionLedger, Tokio/crossbeam workers where already used, Cargo tests.

**Spec:** `docs/superpowers/specs/2026-10-11-unified-decision-authority-design.md`

## Global Constraints

- Do not change Apply floors, actuator catalog, safety/Continuity gates, causal Gold rules, or RSI promotion authority.
- Candidate traces and queues are bounded; no blocking I/O or deep-model wait in the control cycle.
- Preserve backward compatibility with serde defaults and existing learned state/ledger records.
- Diagnostics must not add titles, paths, URLs, content, or newly persistent reusable PIDs.
- Keep current uncommitted phase-1 changes; do not reset, clean, deploy, merge, or push.
- One Cargo lane; use an isolated `CARGO_TARGET_DIR` when the shared target scan stalls.

## Review Focus

- Decisive veto and capacity overflow must produce exactly N terminal records, including zero and oversized inputs.
- Duplicate replacement must keep the winning ProposalId and terminally mark the displaced one independent of arrival order.
- Early runtime failure before planner execution must terminally classify every submitted nomination/teacher intent.
- PID recycle, capability/session/wake revision, and stale worker completion must not transfer lineage or authority.
- Restorative/unfreeze and hard safety outcomes must remain possible even when cognitive state is unavailable, without making ordinary adaptive actions bypass Unified.

### Task 1: Planner Terminal Conservation (partially implemented)

**Files:** `crates/apollo-engine/src/engine/unified_cognitive_heads.rs`, `cognitive_runtime.rs`, `types.rs`, daemon metric projection, affected tests.

- [x] Add RED tests for decisive veto and planner input overflow.
- [x] Add explicit counts, runtime metrics and a conservation mismatch counter.
- [x] Finish focused affected-crate and daemon verification (full workspace remains final gate).

### Task 2: Proposal Identity and Bounded Terminal Trace

**Files:** `cognitive_contract.rs`, `unified_cognitive_heads.rs`, `cognitive_runtime.rs`, `types.rs`, daemon trace projection, focused integration tests.

- [x] Define identity-bound `ProposalId` and bounded terminal enum/reason.
- [x] Make planner exits account for nominations and pre-planner failures emit bounded source/reason terminals; include duplicates, evicted candidates and capacity drops.
- [x] Add conservation tests for malformed/oversized teachers and missing-state teacher terminals; deterministic duplicate winner under both arrival orders is covered. Invalid learning state is rejected at generation/checkpoint construction and is not mutable through the runtime API.
- [x] Expose bounded recent traces without writing sensitive process identity or user content.

### Task 3: Carry Apply Lineage Through the Existing Durable Ledger

**Files:** cognitive context/receipt in `cognitive_contract.rs`, `decision_ledger.rs`, daemon assignment/admission/execution wiring, `unified_cognitive_learning.rs`, tests.

- [x] Carry ProposalId with selected Apply into the existing durable decision context; materialization receipts join by ProposalId.
- [x] Verify materialization/admission/execution terminal lineage and preserve the first precise gate reason; ProposalId is joined at projection and the existing DecisionLedger carries the durable DecisionId.
- [x] Verify restart, duplicate receipt/measurement, rollback parent identity, no-op, failure, censor and measured-evidence finality. Existing ledger tests cover PID-target identity; new tests ensure all execution terminal classes remain Bronze absent measured truth.
- [x] Verify that a selected proposal's ID and execution receipt survive DecisionLedger serialization/restart, and that `Applied` alone remains ineligible for learning until empirical closure.

### Task 4: Audit and Close Adaptive Producer Bypasses

**Files:** production emitters under `src/bin/apollo-optimizerd`, action accumulator/contract, daemon contract tests.

- [x] Audit the central action handoff: legacy Boost/Throttle/Freeze/ThreadQoS emissions become typed nominations; malformed identity fails closed. The match is exhaustive over `RootAction`.
- [x] Keep only the five explicitly counted mechanical families (restoration, sealed sysctl maintenance, memorystatus policy, daemon recovery, Spotlight policy); tests verify each mapping.
- [x] Contract tests prove ordinary adaptive actions cannot pass the mechanical exception classifier or bypass the frame filter. Broader direct-mutation subsystems remain guarded by their independent Continuity/Safety chokepoints.

### Task 5: Cognitive Budget and Work Cadence

**Files:** `value_scheduler.rs`, daemon scheduler tick, runtime metrics/status, model submission sites, scheduler contract tests.

- [x] Add typed Control/Decision/Research budget telemetry in Shadow, including control p95, optional quotas, selected estimates, cumulative accepted completion time, cancellations and a blocker; quotas are bounded by existing scheduler and Continuity budgets and cannot authorize work.
- [x] Add per-report completed/cancelled usage windows and model-revision identity to permits/completions; stale work is rejected when its revision changes. Runtime revision wiring covers the three connected handoffs: HardwarePrediction, SurvivalSimulation and advisory GpuImagination.
- [x] Report due jobs without a connected handoff consumer separately by tier in status/dashboard; preserve the distinction between Continuity-refused work and unwired work.
- [x] Bind producer-owned model revisions to every connected specialist handoff: HardwarePrediction, SurvivalSimulation, and GpuImagination. Jobs without a real consumer remain explicitly unwired and cannot receive permits or claim revision-bound completion.
- [x] Consolidate cadence/authorization for connected asynchronous specialist submissions at `ValueSchedulerRuntime::take_handoff`; each owning module must consume its typed permit before submitting. Synchronous control/learning maintenance remains with its existing owner and is reported separately rather than represented as a scheduled model submission.
- [x] Verify Shadow budget telemetry cannot execute work and remains below both existing budget envelopes; retain existing resource, sleep, identity, timeout and overflow scheduler tests.

### Task 6: Causal Reward and RSI Gate Audit

**Files:** `decision_ledger.rs`, `learning_pipeline.rs`, `unified_cognitive_learning.rs`, RSI/Foundry production callers, adversarial tests.

- [x] Existing DecisionLedger/RLCD tests prove execution receipts alone are not reward and preserve improved/harmed/no-op/failed/reverted/censored/unattributed outcomes.
- [x] Existing durable ACK, duplicate/late/conflicting measurement, second-measurement attribution and RSI insufficient-canary gates remain authoritative; no parallel promotion path added.
- [x] Existing replay/shadow/canary and restart recovery tests cover evidence replay, incomplete windows and promotion refusal.

### Task 7: Dashboard, Performance and Final Adversarial Gate

**Files:** dashboard/status renderer, runtime metrics history tests, benchmark/scenario tests.

- [x] Render selected Apply separately from recommendations, terminal reasons, mechanical counts and the new Shadow tier budget without double-counting.
- [x] Run workspace/all-target tests, Clippy, adaptive-multicore workspace-bin check, fmt and diff checks after integration. Current serialized workspace run: 5,278 passed, 0 failed, 2 ignored across 108 targets; Clippy and adaptive-multicore check succeeded with existing warnings. A preceding parallel test invocation received SIGKILL; the daemon suite passed separately (491/491), then the complete serialized suite passed.
- [x] Measure the candidate after authorized deployment over 1,005 live cycles. Candidate p95 stayed at 49–53 ms versus pre-deploy 65 ms (120 samples); failures and last error remained zero, thermal state nominal, and perceptual health healthy. Current daemon RSS was 144–146 MiB; Fabric RSS delta was 109.6 MB versus 349.7 MB pre-deploy; Fabric CPU reported 0% in both snapshots. Scheduler selection latency max was 31 us versus 742 us. At cycle 1,006, 11 jobs were registered, 0 eligible/selected, with one due item deferred by `continuity-shadow`. The p95 SLO (<75 ms, no sustained regression) is met.
- [!] Trace instrumentation has no isolated on/off timing metric in the live status contract. Scheduler selection latency is recorded as a bounded overhead proxy, not claimed as a direct trace-overhead A/B. CPU busy differed under non-controlled workloads (32.6% vs 22.3%), so it is reported without attributing the difference to this change.
- [x] Perform a consolidated adversarial source/test review and one fix pass. Missing-world-state teacher intents were found to lack terminal accounting and fixed with a regression test. No external review tool or live-host deployment observation was performed.

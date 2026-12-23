# Systemic Core v1 — Frozen Contract

## Goal

Make the Unified Core interpret the live machine as a multi-resource system and
use that interpretation when selecting already-proposed actions. This task does
not create a second world model. `CausalDynamicsModel`/`WorldModel` remain the
owners of learned action/no-action dynamics; the Unified Core becomes a real
consumer of semantic system state instead of a freshness-only arbiter.

## Evidence that defines the scope

- `TelemetryContextSummary` already observes CPU, memory/compression/swap,
  refault/thrashing, UX latency/fluidity, network loss, thermal/energy, hardware
  residency and Apollo control-loop performance.
- `WorldStateDelta` and `CausalDynamicsModel` already learn ordinary no-action
  windows and action-conditioned 8-axis transitions.
- `UnifiedState` has domain regions, but `UnifiedHeads` currently reads their
  freshness/uncertainty and not their numeric values for action selection.
- Live `io_network` currently receives only `thrashing_score`; scheduling mostly
  duplicates global CPU; Apollo self-cost is absent from the unified state.

## Ownership and data flow

`live telemetry -> normalized semantic UnifiedState regions -> SystemicDiagnosis`
`-> per-intent relevance/risk cap -> existing UnifiedHeads arbiter -> existing`
`materialization/safety -> ledger/Gold -> WorldModel/CausalDynamics learning`

The new diagnosis is observational context. It cannot manufacture an intent,
materialize a root action, mint evidence, or bypass a specialist/safety gate.

## Canonical live region semantics

Every value is normalized to `[0,1]`; unavailable sensors remain unavailable.
The order below is a versioned contract for this task.

- workload: global CPU, pegged-core fraction, host stall.
- memory: memory pressure, RAM occupancy, compressor occupancy, positive swap
  growth, refault pressure.
- scheduling: global CPU and pegged-core fraction, plus scheduler-jitter
  pressure only after the jitter probe has samples.
- visual: fluidity degradation, plus perceptual latency only when its evidence
  state is assessed, plus WindowServer CPU when that observation is available.
- io-network: thrashing pressure, disk-capacity pressure when a disk observation
  exists, plus network retransmit pressure and listen-drop rate when network
  interfaces are present. Disk capacity is not treated as I/O latency; it is
  the currently trustworthy host-wide storage pressure signal.
- media: audio active, call active.
- energy-thermal: thermal pressure when the OS thermal state is recognized,
  plus measured GPU active residency when fresh. If neither exists the region
  is unavailable instead of fabricating a healthy zero.
- survival: refault pressure, memory pressure, positive swap growth.
- temporal-causal: 30-second OOM probability. Other temporal signals are added
  only when they expose explicit availability rather than a default zero.
- self-performance: Apollo control-loop p95 pressure relative to the existing
  75 ms optional-work budget, plus operation-failure pressure.

## Systemic diagnosis

The Core computes bounded domain demand from the semantic values and preserves
availability. It exposes dominant domain/severity, host demand, cross-resource
demand, Apollo self-cost severity and observed-domain count.

No unavailable region becomes a healthy zero. Non-finite or out-of-range live
inputs fail state construction instead of being silently accepted.

## Planner behavior

For every nomination, map the intent to the domains it can plausibly address.
The systemic diagnosis may only keep or reduce nomination probability. For an
otherwise Apply-eligible action, a systemic demotion caps probability just below
the existing Apply floor while preserving the Recommend floor. It never raises
probability, confidence or learned authority.

Attenuation is allowed only when all of these hold:

1. at least one relevant domain is observed;
2. relevant demand is demonstrably low;
3. no temporal/survival signal says pressure is emerging;
4. the action is not restoration (`ProcessUnfreeze`);
5. no decisive safety/teacher veto is being changed.

High Apollo self-cost may additionally reduce optional/proactive work, but must
not suppress memory survival or restoration behavior.

## Scenario matrix / acceptance tests

1. Healthy relevant domains attenuate an optional boost/prewarm nomination and
   cannot make it cross a floor.
2. Real responsiveness demand leaves the same nomination unchanged; systemic
   context never boosts producer/learned probability.
3. Emerging OOM/survival pressure prevents attenuation of memory-survival work.
4. Thermal/energy stress may cap optional performance work; restoration is
   unchanged.
5. Network degradation is represented independently of memory thrashing.
6. GPU unavailable does not become a measured zero.
7. Apollo p95 >= 75 ms becomes visible as self-cost; survival work is not
   suppressed.
8. Stale regions retain existing uncertainty behavior.
9. Unavailable regions contribute neither demand nor a healthy-zero vote.
10. Non-finite or out-of-range canonical semantic inputs fail closed.
11. Oversized regions retain the existing dimensional rejection.
12. Generation/world identity mismatch behavior is unchanged.
13. Shadow/canary/active rollout authority is unchanged.
14. Restart/checkpoint adds no new persistent authority in this task.
15. Unsupported IO/network/energy intents remain recommendation-only until a
    dedicated live bridge exists.

## Compatibility and bounds

- Bump the in-memory UnifiedState schema because region semantics and one region
  are added. This state is not a persisted authority artifact.
- Do not change `WorldStateDelta` persistence in this task. Network/GPU/I/O and
  Apollo-self-cost causal transition axes are the next model-schema task after
  this semantic ingress is measured.
- Keep region vectors <= 32 values and all planner work O(number of nominations
  + fixed region dimensions).
- Do not add sensors, root actions, actuator bridges or deployment changes.

## Verification

During implementation run one focused test invocation covering unified state,
heads and cognitive runtime behavior. At task end run the affected engine test
pass, then `cargo fmt --all -- --check` and `git diff --check`. Do not deploy or
restart the daemon in this task.

## Deferred scope

Expanding persistent `WorldStateDelta`/`CausalDynamicsModel` beyond its current
8 axes is deliberately deferred until semantic ingress shows which new
dimensions are reliable enough to learn. The next schema should add measured
network, host I/O, accelerator and Apollo self-cost transitions with explicit
availability/calibration rather than fake zeroes.

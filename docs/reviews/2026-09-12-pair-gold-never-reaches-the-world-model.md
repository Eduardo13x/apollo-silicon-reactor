# The Lab's causal evidence does not reach the model that ranks decisions

Found while working the closed-loop review. Not fixed, deliberately: the fix
is a design decision with three viable shapes and no way to validate any of
them today.

## The break

`micro_output.pair_gold` has exactly two consumers in the daemon:

| site | what it does |
| --- | --- |
| `main.rs:3727` | `tracing::info!` — a log line |
| `main.rs:9184` | `survival_evolution_runtime.enqueue_pair_gold_records` |

It never reaches `CausalDynamics`, which is the model whose rankings shape
future decisions. So the chain the review asks for —
*Gold → World Model update → better later decision* — is broken at its last
link, and it is broken for the **strongest** evidence Apollo produces.

## What the world model does learn from

`CausalDynamics::observe_action` has one production caller,
`telemetry_medallion.rs:2608`, reached only when a single actuator outcome
reaches `EvidenceTier::Gold` (`confounders == 0 && quality >= 0.85`).

Measured 2026-09-12: 9,253 such updates against 1,647,756 `observe_no_action`
updates. 0.56% of the model's diet is an intervention, and all of it is
single-arm. A micro-canary pair is the one source with a control arm — the
counterfactual the review asks for in §6 — and it is the one source the model
never sees.

## Why it was not wired here

`PairGoldRecord` carries `effect_micros` (a scalar utility delta) plus the two
`DecisionId`s. `observe_action` wants `before: TelemetryContextSummary` and
`target: WorldStateDelta`. The Lab does not hold either at the moment it mints
gold — see `microexperiment_lab.rs:1932`. Synthesising a state delta from a
scalar is fabricating observability, which this review forbids and which would
be worse than the gap.

## The three honest shapes

1. **The Lab captures context per arm.** Store the `TelemetryContextSummary`
   at each arm's opportunity, so a closed pair can feed `observe_action` with
   real before/after. Most faithful, most state in the Lab, and the endpoint
   adapter already tracks arms so the place to put it exists.
2. **A scalar-effect intake on `CausalDynamics`.** Smallest diff, but it
   changes what the model's evidence *means* — a utility delta is not a state
   delta, and mixing them silently would be the same class of defect this
   review keeps finding.
3. **Join on `decision_id`.** `ResolvedActuatorEvidence.decision_id` and
   `authoritative_gold_decision_ids()` already exist, so a pair could mark the
   medallion evidence it corresponds to as counterfactual-backed rather than
   producing a new observation. No fabrication, but it needs a field and a
   consumer that knows what to do with the distinction.

## Why none was chosen

`microexperiment_pair_gold_total` is 0 and the canary intent is `unset`, so no
pair has ever closed on this machine. Any of the three would be inert until
the canary is enabled, and none could be validated against real pairs before
then. Choosing one now means shipping an unvalidated change to how the world
model learns, on the strength of reasoning alone.

The sequence that does work: enable the canary with the guards already in
place, let real pairs close, then wire whichever shape the observed records
actually support.

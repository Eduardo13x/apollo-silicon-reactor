# Closing Apollo's causal loop — execution spec

Base: `c3c5744` on `main`. Deployed daemon carries `9dced05`; eight commits of
Rust are built but not deployed.

Target picture: `docs/diagrams/apollo-target-architecture.html`.
Current picture: `docs/diagrams/apollo-architecture.html`.
The difference between those two files is this spec.

Central principle, and the only acceptance test that matters:

> Apollo does not learn because it acted. It learns when a measured effect was
> attributed, the evidence survived validation, and that knowledge changed a
> later decision.

---

## 0. Root cause, already measured

Do not re-derive this. It was established on 2026-09-12 and written up in
`docs/reviews/2026-09-12-pair-gold-never-reaches-the-world-model.md`.

`micro_output.pair_gold` has exactly two consumers in the daemon:

| site | what it does |
| --- | --- |
| `apollo-optimizerd/main.rs:3727-3737` | `tracing::info!` — a log line |
| `apollo-optimizerd/main.rs:9181-9185` | `survival_evolution_runtime.enqueue_pair_gold_records` |

It never reaches `CausalDynamics`. The model that ranks decisions learns only
from `engine/telemetry_medallion.rs:2608`, which calls `observe_action` when a
single actuator outcome reaches `EvidenceTier::Gold`. Measured the same day:
9,253 such updates against 1,647,756 `observe_no_action` ones — 0.56% of the
model's diet is an intervention, and all of it is single-arm.

A micro-canary pair is the only evidence Apollo produces with a control arm.
It is the one kind the model never sees.

**Why it was not wired directly:** `PairGoldRecord`
(`engine/microexperiment_lab.rs:785`) carries `effect_micros` plus two
`DecisionId`s. `observe_action` (`engine/causal_dynamics.rs:557`) wants
`before: TelemetryContextSummary` and `target: WorldStateDelta`. The Lab holds
neither when it mints gold at `engine/microexperiment_lab.rs:1932`.
Synthesising a state delta from a scalar is fabricating observability. This
spec takes the option that does not.

---

## 1. How to work here

Each rule below is a mistake that was made in this campaign and cost real time.

**Build only through the hardware profile, and only from bash.**

```bash
bash -lc 'export PATH="$HOME/.cargo/bin:$PATH"; export CARGO_INCREMENTAL=0
  cd <repo>; source scripts/hardware-build-profile.sh
  cargo test --workspace "${APOLLO_CARGO_FEATURE_ARGS[@]}" -- --skip e2e_
  cargo test --test e2e_dry_run "${APOLLO_CARGO_FEATURE_ARGS[@]}" -- --test-threads=1'
```

`scripts/hardware-build-profile.sh:5` derives its path from `${BASH_SOURCE[0]}`,
which is empty in zsh; sourced from zsh it builds into a sibling `target/` the
deploy never reads. `CARGO_INCREMENTAL=0` is required because the repo sits in
an iCloud FileProvider domain and cargo's incremental sessions get moved under
`rustc`. The e2e suite shares one global socket and must run serially — a
parallel failure there is the harness, not the change.

**A function with no caller is not a fix.** Twice in this campaign a correct
implementation shipped with zero consumers and production was unchanged. Before
claiming any commit complete:

```bash
grep -rn "<NewSymbol>" --include="*.rs" src crates | grep -v "<its own file>" | wc -l
```

Zero means not done. Every new type also needs a **seam test** exercising
producer to consumer, not the unit alone.

**Mutation-check every new test.** Revert the production change, confirm the
test fails with the message you wrote, restore. Do this **only on committed
work** — a `git checkout --` on an uncommitted file destroyed a type, a
function and three tests in this campaign, twice.

**Verify and commit as separate commands.** Never chain `cargo test && git
commit`.

**Do not trust a label.** `markov_prewarm_blocker` said `resource-gate` while
`markov_resource_gate_detail` said `continuity`. Read the producing code.

**Never widen a bound to silence a flake.** Change the statistic, not the
threshold.

**Deploys are the operator's.** Never run `apollo-deploy-gate.sh`.

---

## 2. What exists, what is a type, what is new

Check before creating. Equivalent functionality already exists for most of it.

| Concept | Status | Where |
| --- | --- | --- |
| WorldIdentity | exists | `engine/world_state.rs` |
| decide_actions | exists | `engine/decide_actions.rs` |
| ActionAccumulator | exists | `engine/action_accumulator.rs` |
| execute_actions | exists | `engine/execute_actions.rs` |
| DecisionLedger | exists | `engine/decision_ledger.rs` |
| MicroCanary | exists | `engine/micro_canary.rs` |
| Lab | exists | `engine/microexperiment_lab.rs` |
| Survival | exists | `engine/survival_evolution.rs` |
| CausalDynamics | exists | `engine/causal_dynamics.rs` |
| Continuity | exists | `engine/continuity.rs` |
| safety_me | exists | `engine/safety.rs` |
| pre-exec filters | exists, instrumented `a40719c` | `daemon_action_safety.rs` |
| WindowedCounter | exists `65be229` | `engine/windowed_counter.rs` |
| OpportunityAudit | exists `f1660bd` | `engine/microexperiment_lab.rs` |
| **ExperimentIntent** | **new type** | extends `micro_canary.rs` |
| **ObservedOutcome** | **new type** | extends `decision_ledger.rs` |
| **AttributedOutcome** | **new type** | new `engine/credit_assignment.rs` |
| **EvidenceCandidate** | **new type** | new `engine/evidence.rs` |
| **SurvivalVerdict** | **new type** | extends `survival_evolution.rs` |
| **EvidencePromotion** | **new module** | new `engine/evidence_promotion.rs` |
| **CausalEdge typing** | **extends** | `causal_dynamics.rs` |

ControlArm and TreatmentArm are **not** new components. `micro_canary.rs`
already represents both; only the reporting needs to distinguish them.

---

## 3. Commit sequence

Nine commits, ordered so each is independently revertible and none leaves the
tree red. Every one ends with the full suite, clippy, a consumer count, and a
mutation check on its new tests.

### C1 — `feat(canary): an experiment must say what it tests`

`ExperimentIntent { id, hypothesis, candidate_action, expected_effect,
target_metric, baseline, observation_window, confidence_required,
safety_bounds, causal_variables }`, persisted with the canary's existing
state so it survives restart.

`offer_with_stratum` refuses without one. The existing `canary_intent` metric
(`unset` today) stops meaning "the operator has not enabled this" and gains a
separate field for that; conflating operator opt-in with experiment intent is
how `intent unset` became unreadable.

**Tests A, K.**

### C2 — `feat(ledger): an outcome is measured, not declared`

`ObservedOutcome { action_id, decision_id, timestamp, pre_state, post_state,
observed_metrics, external_context, measurement_window }` on the ledger
envelope beside the existing `ExecutionReceipt`.

The receipt says the syscall returned; the outcome says what the machine did
afterwards. `execute_actions` success must not be able to populate the effect
fields — only telemetry may. Enforce with a constructor that takes a telemetry
sample and no `Result`.

**Test: an execution receipt alone cannot produce an ObservedOutcome.**

### C3 — `feat(credit): attribute before believing`

New `engine/credit_assignment.rs`. `AttributedOutcome { action_id, effect,
attribution_confidence, confounders, competing_actions, context }`.

Reuse `causal_graph.rs`'s external-blame discount rather than inventing a
second confounder model. Simultaneous actions in the same window reduce
attribution confidence; they do not split credit evenly.

**Tests: simultaneous actions lower confidence; a window with an external
regime change yields `unknown`, not zero.**

### C4 — `feat(lab): a comparison is not yet knowledge`

`EvidenceCandidate { evidence_id, experiment_id, intervention, baseline,
observed_effect, confidence, repetitions, contradictions,
environment_context }` produced by the Lab from `AttributedOutcome` plus the
pair's control arm.

This is where the Lab stops being terminal. `PairGoldRecord` remains for
compatibility; `EvidenceCandidate` is what moves forward.

**Test B.**

### C5 — `feat(survival): produce a verdict, not a dead end`

`SurvivalVerdict { evidence_id, survives_restart, survives_context_change,
repeated_success, regression_detected, confidence_delta, verdict }` with
verdict in `Promote | Hold | Reject | Contradict`.

Only `Promote` moves on. Reuse the existing scar/replay machinery and the
`shares_authority_with` boundary from `d4e958e` for context change.

**Tests C, L.**

### C6 — `feat(evidence): promotion is its own decision`

New `engine/evidence_promotion.rs`: dedup, contradiction detection, sample
size, context match, confidence, temporal decay. Persisted, bounded, and
restored on boot.

It is **runtime, not a guardrail** — it decides what may become belief, it
does not veto actions. Do not give it authority over actuation.

**Tests D, H, I.**

### C7 — `feat(causal): type the support behind an edge`

`CausalEdge { cause, effect, confidence, support_count, contradiction_count,
passive_support, interventional_support, contexts, first_seen, last_verified,
decay, trusted }`.

`observe_action` at `engine/causal_dynamics.rs:557` keeps its single-arm path
and is recorded as passive support. Promotion writes interventional support. An
edge cannot reach `trusted` on passive support alone.

**Test E.**

### C8 — `feat(world): learned edges reach the next decision`

`CausalDynamics → WorldModel → decide_actions`. Learned edges may change
candidate generation, expected effect, expected utility, scoring, confidence,
action priority and experiment selection.

They may not change Continuity, safety_me or the pre-exec filters. Those keep
final authority and the test proves it.

**Tests F, G, J.**

### C9 — `feat(telemetry): funnel and closed-loop metrics`

Every counter from §10 of the request, each a `WindowedCounter` so "lately" and
"ever" are separable. `learned_edges_used_in_decision` is the one that matters
and must be derived from ledger links, never from a query.

Reconciliation asserted where published, as `OpportunityAudit::reconciles`
already does.

---

## 4. Tests A–L

Each names the commit that must make it pass.

| | Claim | Commit |
| --- | --- | --- |
| A | A MicroCanary without ExperimentIntent cannot run | C1 |
| B | A Lab result does not enter as trusted | C4 |
| C | Survival can produce `Promote` | C5 |
| D | `Promote` produces an EvidenceCandidate promotion | C6 |
| E | Promoted evidence updates CausalDynamics | C7 |
| F | A trusted edge later changes an action's scoring | C8 |
| G | That change is recorded in the DecisionLedger | C8 |
| H | Contradictory evidence lowers confidence | C6 |
| I | Old evidence loses weight | C6 |
| J | Continuity/safety still veto what the causal model recommends | C8 |
| K | A timeout or passive prediction is not an executed intervention | C1 |
| L | Restarting Apollo does not delete valid pending evidence | C5 |

---

## 5. Integration test and simulation

Unit tests passing is not done. Two further levels are required.

### The closed-loop integration test

One deterministic test, `crates/apollo-engine/tests/closed_loop_contract.rs`,
driving the whole chain in-process with an injected clock and no live daemon:

```
baseline → hypothesis → intent → canary(control, treatment)
→ execute → telemetry → ObservedOutcome → CreditAssignment
→ AttributedOutcome → Lab → EvidenceCandidate → Survival(Promote)
→ EvidencePromotion → CausalEdge → scoring change on a later decision
```

It must assert the **later decision differs** and that the difference is
attributable through the ledger by `evidence_id`. This is the acceptance
criterion; everything else is scaffolding for it.

### The replay simulation

Extend `scripts/analysis/` (venv lane, pandas available) with a Decision Ledger
replay that runs historical decisions under old and new policy and reports
additional actions, vetoes, deferrals, regressions, estimated utility, false
positives, CPU cost and decision p95.

**No live activation with a significant regression.** The canary intent stays
as the operator set it.

`scripts/analysis/scenario_runner.py` already produces reproducible episodes;
`quiet-window` measures whether a window where Apollo may speculate exists at
all. On this machine it measured 0.0 over 45 seconds, which is why the replay
matters: the loop cannot be demonstrated by waiting.

---

## 6. Non-goals

No new LLM. No rewrite. No parallel subsystem where extension works. No
weakening of Continuity, safety_me, pre-exec filters, the speculation gate,
allowlists, cooldowns, rollback, quarantine or Survival protections. Learning
never gains authority to remove a control.

No dashboard counter, simulated outcome, GPU usage or source-volume change may
move AIS. AIS changes only on observable, verifiable improvement.

`activity != learning`, `learning != improvement`, `improvement != trusted
knowledge`.

Do not fabricate ANE observability. `coreml_ane_observation` already reports
`unsupported` and that is correct; keep `requested`, `preferred`, `configured`,
`observed`, `inferred` and `unobservable` distinct.

---

## 7. Definition of done per commit

Compile, full suite, clippy, `cargo fmt`, consumer count above zero for every
new symbol, mutation check on every new test, raw output shown. Then a clean
tree handed to the operator.

The campaign is done when the integration test in §5 passes and a replay shows
no significant regression — not when the tree compiles, and not when a counter
moves.

---

## 8. Dedicated agents

Three agent definitions live in `.claude/agents/`. They exist because the three
kinds of work in this campaign fail in different ways, and one prompt cannot
hold all three postures at once.

| Agent | Lane | Invariant it enforces |
|---|---|---|
| `causal-loop-builder` | C1–C9, one commit per invocation | Extend what exists; count consumers; commit before mutating |
| `causal-loop-adversary` | after any stage is reported done | Verify mechanically; the diff over the message |
| `evidence-replay-analyst` | §5 replay and scenarios | Absence is not a value; state the denominator |

The builder takes exactly one commit and stops. Given two it will do the first
and hand back — the commits in §3 are ordered because each one's test needs the
previous one's seam, and a batched implementation cannot be mutation-checked
per stage.

The adversary runs **after** the builder reports done, never instead of it, and
never by the same invocation that wrote the code. Its highest-yield check is
the consumer count: the two defects that reached this tree — a fix that
correlated only the control arm of a causal pair, and a type with zero callers
— both had green suites. Reviewing your own work is how they got there.

The analyst never writes Rust and never recommends activation on a replay
alone. It reads production only through `scripts/apollo_audit`, whose contract
is that a failed read returns `value=None` with a reason.

All three carry §1 verbatim in spirit: no agent may weaken a guardrail, widen a
bound, fabricate a value, or deploy. Deploys are the operator's.

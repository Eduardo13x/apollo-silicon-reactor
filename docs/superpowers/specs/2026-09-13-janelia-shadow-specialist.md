# Janelia as a real shadow specialist, not a side experiment

Effort: high. No deploy, no restart. Every commit ends compiled, tested,
clippy-clean, with a clean tree handed to the operator.

---

## 0. What exists today, measured against what was asked

Commit `e2a1cb8` ("feat(survival): add a bounded associative shadow
forecaster") and `70c918c` (the provenance correction) added a real thing: a
128→45-weight readout over the actual **MaleCNS v1.0** right ALPN→KC→MBON
connectome (`crates/apollo-engine/assets/malecns-right-mb-v1.json`,
`engine/malecns_circuit.rs`, `2,112` neurons, `33,596` connections, CC-BY 4.0,
hash recorded in `assets/MALECNS-NOTICE.md`). That part is genuine and stays.

What it is wired to, verified by grep, is exactly one thing:

```
src/bin/apollo-optimizerctl/dashboard.rs:2395:  let associative = &survival.associative_shadow;
```

`AssociativeSurvival::observe(world, now, fresh, incident)` (`engine/
associative_survival.rs:81`) is called once per cycle from `SurvivalRuntime::
tick` (`survival_evolution_tick.rs:1072`), on a **generic** `WorldStateSnapshot`,
forecasting a scalar "incident in the next 30s". It does not see a decision
opportunity, does not know what Apollo chose, does not know what happened
next, and publishes nowhere but a TUI field. This is exactly "ornamental":
real weights, real connectome, output read by nobody but a human glancing at
a dashboard.

**This spec's job is not to replace that circuit — it is to give it an
opportunity to observe, a place to record what it said, and a way to find
out later whether it was right.**

### The architecture asked for, adopted verbatim

```text
macOS telemetry
      ↓
  WorldModel
      │
      ├──────────────→ decide_actions
      │                     ↓
      │              ActionAccumulator
      │                     ↓
      │               execute_actions
      │                     ↓
      │              ObservedOutcome
      │
      └──────────────→ JaneliaRuntime
                            ↓
                     JaneliaShadowProposal
                            ↓
                      DecisionLedger
                            │
                            └─────────────┐
                                          ↓
ObservedOutcome ─────────────────→ JaneliaShadowEvaluation
                                          ↑
AttributedOutcome ────────────────────────┘
                                          ↓
                                         Lab
                                          ↓
                                  EvidenceCandidate
                                          ↓
                                       Survival
                                          ↓
                                  EvidencePromotion
                                          ↓
                                  CausalDynamics
```

**"WorldModel" has no literal type of that name in this codebase.** It maps
to `WorldStateSnapshot` + `WorldIdentity` (`engine/world_state.rs:41,93`) —
the same mapping the causal-closed-loop spec (§3, commit C8) already uses the
placeholder name for. Every other box below is named to match the user's
diagram; where the literal type differs, the mapping is stated and the real
name is what ships.

### Where this campaign stops, on purpose

The lower half of the diagram — `Lab → EvidenceCandidate → Survival →
EvidencePromotion → CausalDynamics` — is the causal-closed-loop campaign
(`docs/superpowers/specs/2026-09-12-causal-closed-loop.md`), and it is not
finished: C1/C2 are solid, C3 is unreviewed, and **C4 has a known, verified
defect** — a control arm can never be attributed, so `EvidenceCandidate` is
never produced in production today (adversarial finding, this session,
`e7f53c4`). This spec does not fix that, and does not need to: Janelia's
day-to-day shadow evaluation compares its prediction to Apollo's **actual
decision** and the **actual observed outcome** directly — an observational
comparison, not the Lab's paired control/treatment mechanism. That keeps this
work fully buildable and testable regardless of C4's state, while staying
"prepared... without needing a rewrite" for when C5-C9 exist, exactly as
asked.

Concretely: this campaign builds through `JaneliaShadowEvaluation` and a
computed, non-acting `EligibleForCanary` signal. It does **not** create
`ExperimentIntent`s automatically, does not touch `MicroCanary`'s selection
logic, and does not wire anything into `CausalDynamics`. Promotion past
"computed eligible" is a deliberate, later, evidence-gated decision — per the
user's own constraint that time, run count, sample count, or self-declared
confidence may never promote anything by themselves.

---

## 1. How to work here

Identical discipline to the causal-closed-loop campaign, because it is the
same repository and the same failure modes already cost real time twice each:

**Build only through the hardware profile, only from bash, `CARGO_INCREMENTAL=0`:**

```bash
bash -lc 'export PATH="$HOME/.cargo/bin:$PATH"; export CARGO_INCREMENTAL=0
  cd <repo>; source scripts/hardware-build-profile.sh
  cargo test --workspace "${APOLLO_CARGO_FEATURE_ARGS[@]}" -- --skip e2e_
  cargo test --test e2e_dry_run "${APOLLO_CARGO_FEATURE_ARGS[@]}" -- --test-threads=1'
```

**A function with no caller is not a fix**, except in the one place this
campaign *wants* zero callers: nothing in `execute_actions.rs` or
`ActionAccumulator` may ever import anything from the Janelia module. That
specific zero is the guardrail — verify it stays zero, don't "fix" it.

**Mutation-check every new test, only on committed work.** `git checkout --`
on an uncommitted file has destroyed a type, a function and three tests in
this repo, twice.

**Verify and commit as separate commands. Never chain them.**

**Do not trust a label — read the producing code.** `AssociativeSurvival`'s
own doc comments already show this matters: it says "128 fixed weights" in
one place after the readout size changed to 45.

**Never widen a bound to silence a flake.**

**No `FlyEncoder`.** No abstraction invented to satisfy the diagram if an
existing one already does the job.

**Deploys are the operator's. Never run `apollo-deploy-gate.sh`.**

---

## 2. What exists, what is exactly reused, what is new

| Concept | Status | Where |
| --- | --- | --- |
| Real connectome + readout | exists, real data | `engine/malecns_circuit.rs`, `engine/associative_survival.rs` |
| Per-candidate decision context | exists | `ActionContext` built at `decide_actions.rs:1372` (and `:1482` for the class-level shadow probe) |
| A working "shadow, no authority" precedent, in this exact function | exists | the freeze-class probe at `decide_actions.rs:1372-1400` feeding `ShadowEvaluator`/`decide_override` (`engine/shadow_evaluator.rs`) |
| Per-cycle decision entry point | exists | `DecisionStage::new()` at `main.rs:2133`, wraps `decide_actions()` (`pipeline/decision_stage.rs`) |
| World identity / revision | exists | `WorldIdentity` (`world_state.rs:41`): `daemon_epoch, session_revision, capability_revision, workload_id` — already used by `AssociativeSurvival`'s own staleness check |
| Per-decision evidence envelope | exists | `DecisionEnvelope` (`decision_ledger.rs:587`), already carries `observed_outcome`/`attributed_outcome` keyed by `DecisionId` |
| Real attribution | exists | `credit_assignment.rs::attribute()`, `AttributedOutcome` |
| Specialist comparison shape | exists | `SpecialistVote`/`VotingResult`/`tally_votes` (`predictive_agent.rs`) |
| Bounded counter with "lately vs ever" | exists | `engine/windowed_counter.rs` |
| ExperimentIntent + declare() | exists (C1) | `engine/micro_canary.rs` — reusable unchanged if a Janelia hypothesis is later promoted |
| Lab / EvidenceCandidate | exists, **broken for the control arm** | `engine/microexperiment_lab.rs`, `engine/evidence.rs` — not touched here |
| **JaneliaRuntime** | **new** | new `engine/janelia_runtime.rs`, composes existing `AssociativeSurvival`/`malecns_circuit` — not a rewrite |
| **JaneliaOpportunity** | **new type** | the coherent (RootAction candidate, ActionContext, WorldIdentity, DecisionId) tuple both `decide_actions` and Janelia observe |
| **JaneliaProvenance** | **new type** | dataset, circuit hash, load timestamp, event timestamp, runtime version |
| **JaneliaShadowProposal** | **new type** | extends the ledger envelope, per user's field list |
| **JaneliaShadowEvaluation** | **new type** | correlates a proposal with `ObservedOutcome`/`AttributedOutcome` for the same decision |
| **JaneliaEligibility** | **new, pure computation** | aggregates evaluations into a verdict; creates nothing |

---

## 3. Commit sequence

Eight commits. Each independently revertible, none leaves the tree red.

### J1 — `feat(janelia): an opportunity is the same context decide_actions already builds`

Identify, inside the real `decide_actions()`/`RootAction` surface, the
concrete decision classes that satisfy the scope rule below — do not guess
from outside; read `action_types.rs`'s actual `RootAction` variants (today:
`BoostProcess, ThrottleProcess, FreezeProcess, UnfreezeProcess,
SetMemorystatus, ToggleSpotlight, QuarantineDaemon, SetThreadQoS`) and the
Markov/prewarm mechanisms that live outside `RootAction` entirely
(`cache_warmer.rs`, `planner.rs`, `microexperiment_lab.rs`'s experiment
families) before deciding where a "temporal memory / association / novelty /
anticipation-prewarm / context-pattern / signal-combination" hypothesis is
actually defensible. **Scope principle, not a hardcoded list**: if no such
hypothesis applies to a decision class, Janelia does not participate in it.
Document the chosen classes and the reasoning in the commit message.

Define `JaneliaOpportunity`: the in-scope `RootAction` candidate (or
experiment-family candidate), the `ActionContext` already built for it, the
`WorldIdentity` it was built from, and the `DecisionId` it will become. No
new context is synthesized — this struct borrows fields that already exist
at the call site; it does not add a parallel data path.

**Tests (user's #1, #2):** a real opportunity from the production decision
seam reaches this struct; `decide_actions` and the struct observe the same
`ActionContext`/`WorldIdentity` for one candidate (field-for-field equality,
not a re-derivation).

### J2 — `feat(janelia): separate semantics, adaptation, connectome, and interpretation`

Build `JaneliaRuntime` in new `engine/janelia_runtime.rs`, composing the
existing `AssociativeSurvival`/`malecns_circuit` rather than replacing them.
Four explicit, separately-named, separately-testable stages — the user's
requirement that biological provenance and Apollo's interpretation never
mix:

1. **Apollo's semantic state** — the `JaneliaOpportunity` as-is (pressure,
   thrashing, candidate action, etc.) — Apollo's vocabulary only.
2. **Adaptation** — a function mapping semantic fields to the circuit's raw
   input vector. This is the "interface/adapter" the user asked to be
   technically explicit rather than an artifact-only shim. It knows about
   both vocabularies; nothing downstream of it does.
3. **Real connectome** — unchanged call into `malecns_circuit::encode`, real
   weights, real graph, no knowledge of RAM/stutter/pressure/anything Apollo-
   specific.
4. **Interpretation** — maps the circuit's raw MBON output back into a
   `recommendation` (an `Intervention`-shaped or `RootAction`-class-shaped
   value, whichever the chosen scope in J1 makes comparable) with a
   `confidence` and an `expected_effect` (`WorldStateDelta`-shaped, reusing
   the causal-closed-loop's existing type rather than inventing a second
   effect representation).

`fn JaneliaRuntime::evaluate(&mut self, opportunity: &JaneliaOpportunity) ->
JaneliaShadowProposal` is the one public entry point tying the four stages
together.

**Test (user's #3):** given a fixed opportunity, the four stages compose to
a specific, reproducible `JaneliaShadowProposal` — and swapping only the
adaptation stage's inputs (not the connectome) changes the output
deterministically, proving the interpretation stage does not silently
absorb Apollo semantics the connectome never received.

### J3 — `feat(janelia): the proposal is provenance, not just a number`

`JaneliaProvenance { dataset, circuit_hash, load_timestamp, event_timestamp,
runtime_version }` — `dataset`/`circuit_hash` read from `malecns_circuit`'s
existing `DATASET` const and the SHA-256 recorded in
`assets/MALECNS-NOTICE.md` (expose it as a `pub const` in `malecns_circuit.rs`
if not already machine-readable); `load_timestamp` set once at
`JaneliaRuntime` construction; `event_timestamp` a monotonic clock read at
evaluation time (reuse whatever monotonic source `AssociativeSurvival`
already uses — it takes `now: u64`); `runtime_version` from
`env!("CARGO_PKG_VERSION")`.

`JaneliaShadowProposal { decision_id, opportunity_id, recommendation,
confidence, expected_effect, context_revision, janelia_snapshot, provenance,
monotonic_timestamp, authority: JaneliaAuthority }` where `JaneliaAuthority`
is an enum with exactly one variant, `Shadow`, today. One variant is a type-
level guarantee, not decoration — nothing can construct any other authority
level until a real second variant is added, and adding one is not part of
this campaign.

Extend `DecisionEnvelope` with `janelia_shadow_proposal:
Option<JaneliaShadowProposal>` (private field, `#[serde(default)]`,
mirroring `observed_outcome`'s existing shape exactly) and an `attach_
janelia_shadow_proposal` method on `DecisionLedger` beside `attach_
observed_outcome`.

**Test (user's #4):** a proposal produced by J2 reaches the ledger and is
retrievable by the same `DecisionId` the real decision used — a seam test,
not a unit test on the struct alone.

### J4 — `feat(janelia): a proposal meets its outcome, or fails closed`

`JaneliaShadowEvaluation { proposal_summary, actual_decision, observed_
summary, evaluable: bool, agreement: Agreement, evidence_kind:
EvidenceKind::Observational }`. `EvidenceKind` has exactly one variant here
too — `Observational`. `Causal` is not a variant this campaign can construct;
that only exists once a real `MicroCanary` control/treatment pair produces
it, per §0.

Computed when both a `janelia_shadow_proposal` and an `observed_outcome`
(and, when present, `attributed_outcome`) exist for the same envelope.
Fail-closed, mirroring C2/C3's existing discipline rather than inventing a
new one:

- `WorldIdentity` at proposal time must match at evaluation time
  (`daemon_epoch, session_revision, capability_revision, workload_id`) — a
  mismatch marks `evaluable: false`, reason `revision-mismatch`.
- `event_timestamp` must not be regressive relative to the proposal's own
  clock — a mismatch marks `evaluable: false`, reason `timestamp-regression`.
- Missing or partial `JaneliaProvenance` marks `evaluable: false`, reason
  `provenance-incomplete`. None of these ever silently drop the record —
  each reason is itself counted (see J5).
- An ambiguous window (the decision was superseded, reused, or the ledger's
  own existing sanitization already dropped the envelope) marks `evaluable:
  false`, never forces an evaluation.

**Tests (user's #5, #6, #9, #10, #11, #13):** proposal correlates with its
`ObservedOutcome`; evaluates against `AttributedOutcome` when present; stale
data fails closed; revision mismatch fails closed; incomplete provenance
earns no credit; the resulting record's `evidence_kind` is always
`Observational` and nothing anywhere can promote it to a causal claim
without a real `MicroCanary` pair.

### J5 — `feat(janelia): count what happened, so silence means something`

New `WindowedCounter`s, named exactly per the user's list, wired through
`RuntimeMetrics` the same way `observed_outcomes_unmatched_total` already is:
`janelia_opportunities_seen`, `janelia_opportunities_eligible`,
`janelia_shadow_runs`, `janelia_shadow_predictions`, `janelia_predictions_
with_outcome`, `janelia_predictions_evaluable`, `janelia_predictions_
rejected_for_freshness`, `janelia_predictions_rejected_for_provenance`,
`janelia_predictions_rejected_for_revision`, plus derived `janelia_coverage`
and `janelia_evaluation_rate`.

Critically: `opportunities_seen` is incremented at the decision-loop call
site **independently** of whether `JaneliaRuntime::evaluate` is actually
invoked (e.g., by the same scope check J1 defines, run unconditionally),
while `shadow_runs` only increments inside the real call. This is what makes
"Janelia saw 1000 opportunities and produced 0 valid results" mechanically
distinct from "Janelia was never invoked" — in the second case
`opportunities_seen` still climbs and `shadow_runs` stays flat.

**Test (user's #12):** a mutation that removes the call to
`JaneliaRuntime::evaluate` (but leaves the scope check in place) is caught —
`opportunities_seen` keeps climbing, `shadow_runs` does not, and a test
asserts the two counters cannot both be flat while in-scope opportunities
exist.

### J6 — `feat(janelia): measure whether it is any good, not just whether it ran`

Utility/calibration metrics, reusing existing shapes rather than inventing
parallel ones: `AssociativeSurvival`'s own `model_error`/`baseline_error`
pattern extended per-recommendation-class; comparison against
`SpecialistVote`/`VotingResult` for the same decision when specialists also
voted; latency around `JaneliaRuntime::evaluate`; bucketed performance by
recommendation class and by context (reuse `WindowedCounter` per bucket
rather than a new histogram type).

**Test:** the calibration/accuracy numbers move only when real evaluations
land — a synthetic or duplicate evaluation must not move them (ties into
J4's fail-closed set).

### J7 — `feat(janelia): eligibility is computed, never granted`

`JaneliaEligibility::compute(evaluations: &[JaneliaShadowEvaluation]) ->
EligibilityVerdict` — pure function, no side effects, creates nothing. A
verdict requires a minimum sample size **and** a measured calibration/
accuracy delta over baseline **and** a minimum disagreement-with-Apollo rate
(so a Janelia that only ever agrees with Apollo cannot become "eligible" by
volume alone) — explicitly not time-based, not count-only, not self-declared
confidence.

Published to telemetry/dashboard as a status a human (or a future C5+
commit) can act on. **This function does not call anything in
`micro_canary.rs` or `decision_ledger.rs`'s intent-creation path.**

**Test (user's #14):** given a constructed sequence of evaluations that
should qualify, `compute` returns `Eligible`; given the same sample size
with no accuracy delta, or the same accuracy delta with only a handful of
samples, or perfect agreement with Apollo throughout, it returns `NotYet` —
proving no single signal alone can trigger it.

### J8 — `test(janelia): the authority boundary holds, and the promotion path still works`

Pure verification commit, mostly tests, matching the user's remaining list
and the A-M anchors (§5):

- **User's #7, #8:** grep-verified (per this project's existing
  `protection_contract.rs` convention) that nothing in
  `execute_actions.rs`/`ActionAccumulator` imports anything from
  `janelia_runtime.rs`/`JaneliaShadowProposal` — the zero-consumer check
  that is *supposed* to stay zero. A mutation that adds such an import must
  fail a test.
- **User's #15, #16:** an `ExperimentIntent` built by hand (via the existing
  C1 `declare()`) referencing a Janelia-originated hypothesis is gated by
  `offer_with_stratum` exactly like any other declared experiment — no
  special-casing found or added; control/treatment arms remain real
  actuation, proven by the existing C1-era tests, re-run against this
  scenario rather than re-invented.
- **User's #17:** `JaneliaShadowProposal`/`JaneliaShadowEvaluation` cannot
  construct an `AttributedOutcome` or `ObservedOutcome` directly — both stay
  sealed to `credit_assignment.rs`/`telemetry_medallion.rs` (the same seal
  the C2 fix (`b8ba256`) already put in place). A test attempts the
  construction from outside those modules and fails to compile
  (`compile_fail` doctest, matching the pattern `b8ba256` already used for
  exactly this kind of guarantee).

---

## 4. Tests, mapped

| # (user's list) | Claim | Commit |
| --- | --- | --- |
| 1 | A real opportunity reaches Janelia | J1 |
| 2 | decide_actions and Janelia see the same context | J1 |
| 3 | Janelia produces a correlatable ShadowProposal | J2 |
| 4 | Proposal reaches the DecisionLedger | J3 |
| 5 | It can later be found with its ObservedOutcome | J4 |
| 6 | It can be evaluated against AttributedOutcome | J4 |
| 7 | A shadow prediction never enters ActionAccumulator | J8 |
| 8 | It cannot gain authority accidentally | J8 |
| 9 | Stale data fails closed | J4 |
| 10 | Revision mismatch fails closed | J4 |
| 11 | Incomplete provenance earns no credit | J4 |
| 12 | Broken wiring / non-execution is detectable | J5 |
| 13 | Observational evidence is not promoted as causal | J4 |
| 14 | A recommendation can legitimately reach EligibleForCanary | J7 |
| 15 | MicroCanary can use it as treatment only after gates | J8 |
| 16 | Control/treatment stay real, never synthetic | J8 |
| 17 | No baseline can be manufactured to favor Janelia | J8 |

---

## 5. What must be demonstrable at the end, with anchors

Per the user's A-M list — each must resolve to a real `file:line`, verified
against the tree at completion, not asserted from this document:

A. where Janelia is invoked from the real cycle — J1/J2
B. what real input it receives — J1/J2 (the adaptation stage)
C. where it uses the real connectome — J2 (unchanged `malecns_circuit::encode`)
D. where snapshot/provenance is recorded — J3
E. where JaneliaShadowProposal is created — J2/J3
F. how it correlates with ObservedOutcome — J4
G. how it is evaluated against AttributedOutcome — J4
H. what distinguishes observational from causal evidence — J4 (`EvidenceKind`)
I. what gate currently stops Janelia from acting — J8 (the zero-import check + `JaneliaAuthority::Shadow` as the only constructible variant)
J. what gate could make it EligibleForCanary — J7
K. how it would later reach ExperimentIntent/MicroCanary — J8 (compatibility proof, existing C1 machinery, unchanged)
L. what test proves it cannot go silently dark — J5
M. what test proves it cannot gain authority by accident — J8

## Integration test and continuous health

One deterministic integration test, `crates/apollo-engine/tests/
janelia_shadow_seam.rs`: construct a small sequence of cycles with in-scope
and out-of-scope opportunities, drive them through the real `decide_actions`
→ `JaneliaRuntime` → ledger → evaluation path, and assert the full counter
set from J5 reconciles (`opportunities_seen ≥ shadow_runs ≥ predictions_
evaluable`, and every rejection reason is individually non-negative and
sums correctly against `shadow_predictions - predictions_evaluable`).

A second, opt-in scenario (extending `scripts/analysis/scenario_runner.py`
per the existing Python campaign's convention) replays recorded cycles and
reports coverage/accuracy/calibration exactly as J6 computes them — read-
only, offline, never wired to production.

---

## 6. Non-goals

No automatic promotion from Shadow to any executing state. No creation of
`ExperimentIntent` by this campaign. No change to `MicroCanary`'s selection
logic, `Lab`, `EvidenceCandidate`, `Survival`, `EvidencePromotion`, or
`CausalDynamics` — those stay exactly as the causal-closed-loop campaign
left them, defect included. No `FlyEncoder` or any other new abstraction
where an existing one already fits. No fabricated treatment, baseline,
intervention, or attribution to manufacture favorable evidence. No claim
that Janelia is useful — only that it is measurable.

Standing constraints from the causal-closed-loop campaign apply unchanged:
no weakening of Continuity, safety_me, pre-exec filters, the speculation
gate, allowlists, cooldowns, rollback, quarantine or Survival protections.
No dashboard counter, simulated outcome, or GPU/source-volume change may
move AIS. `activity != learning`, `learning != improvement`, `improvement !=
trusted knowledge`.

## 7. Definition of done per commit

Compile, full suite, clippy, `cargo fmt`, consumer count for every new
symbol (the one deliberate exception noted in J8), mutation check on every
new test, raw output shown. The campaign is done when the integration test
in §5 passes and every letter A-M resolves to a real anchor in the tree —
not when it compiles, and not when a dashboard number moves.

## 8. Dedicated agents

Reuses `causal-loop-builder` and `causal-loop-adversary` from
`.claude/agents/` — both are spec-path-agnostic (the spec file is named per
invocation, not hardcoded), so no new agent definitions are needed for this
campaign.

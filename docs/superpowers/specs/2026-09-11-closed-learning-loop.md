# Closed learning loop: verified implementation contract

Base: eacd33b plus the preserved September 10 working-tree fixes.

## Diagnosis before implementation

The live daemon reports 2,651 Shadow exposures, zero open mutable Lab pairs,
eight QoS protocol pairs, zero causal Markov pairs and canary intent `unset`.
Continuity is Protected with reason `media-active`. The Lab's current media
boolean can be false while Continuity retains its protection window. These
are separate facts, not proof of a single faulty Continuity condition.

`MicroexperimentRuntime::tick` builds candidates from increments in already
applied interaction/Markov actions. `evaluate_shadow` increments eligibility
and randomization diagnostics without requiring mutable gates. Therefore
`would` is not a queue of admitted experiments. Shadow never opens mutable
pairs. Its phase gate requires eight causal Markov pairs from the independent
micro-canary. `boot` is restored evidence progress, not bootstrap attempts.

UX-p is a heuristic score, not a failure percentage. `main.rs` retains the last
nonzero jitter indefinitely and converts absent foreground readings to zero.
The latency formula can then classify missing CPU as starvation and saturate
at 100%. Historical capture inputs are unavailable; the current reading is
responsive. Correct availability and freshness, not thresholds.

## Component map and current contracts

| Transition | Carrier / identity | Admission and rejection | Expiry / persistence / next owner |
| --- | --- | --- | --- |
| Predictor -> proposal | FocusPrediction, canonical action, workload | Timing, confidence, existing resource gates | TTL; FocusMarkov persists transitions; Markov tick |
| Natural action -> Lab hypothesis | PairCandidate.sequence, origin, stratum | Origin, catalog, inherited safety | Bounded Shadow collection; Lab checkpoint; endpoint adapter |
| Hypothesis -> experiment | PairGates, LabPhase, MicroCanary | Independent opt-in, privacy, Continuity, sampling, budget | One per family/two global; live canary resets at boot |
| Experiment -> actuation | ExperimentId, ProbeCorrelation | Identity, broker, reversible catalog, late recheck | Existing TTL and rollback; actuator owner |
| Actuation -> outcome | ActuatorDecisionEvent -> DecisionId, ExecutionReceipt | Actual applied/control and terminal identity | DecisionLedger; utility window |
| Outcome -> pair | CompletedExplorationPair | Same context/policy/class, two distinct arms, comparable windows | 240-cycle horizon; micro-canary -> Lab |
| Pair -> evidence | PairConsumption or PairGoldRecord | Protocol and Markov authority kept distinct | Dedup and checkpoints; medallions and Survival |
| Evidence -> ranking | WorldModel utility evidence | Existing trust, maturity, error, locality gates | Bounded contextual models; actuator proposals retain safety gates |

Known gap: the canary closure currently infers treatment terminal state from
family, and its arm correlation is not consistently attached to physical
receipts. No closed-loop credit may use that inference. Model maturity must
not be lowered to conceal missing joins.

## Incremental changes

1. Publish all independent gate causes and a bounded opportunity audit with
   allow/shadow/defer/veto semantics. Keep old counters compatible and label
   Shadow exposure explicitly. A defer neither deletes evidence nor adds harm.
2. Correct UX source availability, finite checks, minimum samples and age.
   Unknown/insufficient samples have no score and cannot request a boost.
3. Bind canary arms to actual ledger receipts and observed outcomes. Missing
   receipt, rollback or confounded window is censored, never credited.
4. Apply only settled comparable evidence to the matching local context.
   Record the model revision and the later decision whose ranking changes.
   ClosedLoopRate uses linked settled eligible episodes as its denominator;
   no eligible episodes means undefined, not zero success or failure.
5. Replay before any production activation. Preserve current canary intent;
   an explicit Off must survive restart. No new destructive actuators.

## Acceptance matrix

- Zero/one/partial/stale/nonfinite UX samples; measured sustained degradation.
- Defer preserves hypothesis; veto forbids actuation; Shadow records observations.
- Wrong identity, catalog, policy, context or horizon cannot close a pair.
- No actuation produces no penalty; no measurement produces no credit.
- Positive and negative evidence are contextual; another context is unchanged.
- Dedup, restart, bounded retention and default-compatible persistence.
- End-to-end replay ties candidate, experiment, receipts, measured outcome,
  contextual update and a changed later decision using existing IDs.
- Per-phase focused compilation/tests, final integration and measured overhead.

No dashboard counter, simulated outcome, GPU use or source volume changes AIS.
Live activation waits for replay evidence; warmup AIS is not a rollback trigger.

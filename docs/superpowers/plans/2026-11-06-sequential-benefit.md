# Sequential Benefit Implementation Plan

> Implement inline with superpowers:executing-plans, one Cargo lane.

**Goal:** bounded incremental comparison of already-authorized randomized
micro-canary utility pairs, without granting authority or inventing UX gains.

**Architecture:** MicroCanary owns the run-scoped evaluator. Only its completed
receipt-backed pairs feed a keyed BTreeMap. Its existing publish method exposes
one versioned status through RuntimeMetrics and the learning dashboard.

**Contract:** at most 64 action/context/policy/horizon groups, 256 replay IDs,
1,000,000 samples per group. No eviction/reuse of group alpha. A global 0.05
error budget is split across 64 groups and time n by 1/(n(n+1)).
Paired effects are bounded to [-2,2] utility units. Use Hoeffding:
r_n = 4 sqrt(log(2*n*(n+1)/(0.05/64))/(2*n)).
Report support only beyond a fixed practical margin of 0.02 utility units.
This conservative interval concerns the running average of bounded pair
effects under the randomized protocol and its assumptions, not each action.

Group identity includes canonical action, family/class, policy version,
preassigned stratum, declared experiment deadline, and equal positive observed
arm spans. Require non-overlapping arms and catalog-compatible treatment/control.
Missing, non-finite/oversized or foreign metadata never becomes zero.
Any censored/expired or assembly-refused experiment, unhonoured control,
intent change, invalid accepted pair or sample/capacity overflow invalidates
statistical claims for this run. Do not reset automatically or salvage only
favourable completions. Restart creates a new diagnostic run, not lifetime
family-wise assurance. No persistence or changes to existing learned state.

Only micro-canary Markov/QoS are currently authorized; Boost and deterministic
Lab PairGold are not silently called randomized evidence. No new trials,
sampling increase, actuators, automatic promotion or gate relaxation.
Energy and user input latency remain separate, unverified outcomes.

Source-audit amendment: OpenExperiment stamped both arms with opened_cycle.
Record actual issuance at assignment/complement delivery. Legacy/direct-test
arms lacking that metadata remain descriptive, not verifier inputs. No
automatic carryover assurance: non-overlap is necessary but not sufficient.
Statistical status is paired-utility support conditional on protocol
assumptions, never a causal/UX/AIS promotion certificate.

**Complexity:** O(log K + log D) amortized per pair, O(K+D) bounded memory.
Status publication is O(K), independent of historical n. Other Apollo
attribution paths are not covered by this complexity claim.

## Acceptance Matrix

- [ ] Deterministic reference for the confidence formula, zero/small n, positive,
      negative, neutral and small effects; repeated inspection cannot shrink n.
- [ ] Identity, bounded units, horizon, overlap, role validation; replay and
      out-of-order delivery; same action across strata/policies stays separate.
- [ ] Capacity and ancient replay cannot reset evidence or recycle alpha.
- [ ] Censor, expiry, unhonoured control and intent change invalidate support.
- [ ] Micro-canary completion feeds the evaluator; publishing/dashboard
      preserve scope and old daemon unavailable semantics.
- [ ] Focused tests, affected engine/CLI/daemon unit suites and diff check.
      No production causal claim without real eligible pairs.

## Execution

1. Add regression tests for the evaluator and the actual canary handoff.
2. Implement the bounded engine module and wire only MicroCanary completion,
   attrition and publication. Expose versioned metrics and dashboard labels.
3. Batch review all failure paths, run affected verification once, document
   empirical limits. Deployment is a separate guarded gate.

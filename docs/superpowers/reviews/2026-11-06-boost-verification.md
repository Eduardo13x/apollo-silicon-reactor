# Boost verification: integration evidence

## Implemented boundary

The broker can tag or omit one existing boost only after Continuity admission.
Dry-run, denied authority, missing Continuity, restoration and multi-action
batches cannot offer trials. Dispatch additionally requires the existing shared
pair gate, fresh exact target identity, no tracked effects, quiet/non-sensitive
context and a closed discretionary reason catalog. The trial does not create
an action or lower an admission floor.

The same PID/start identity, actual action key and assignment stratum are
required on the second opportunity. No overlapping arm is served. Actual
receipts and medallion samples close the arms; a treatment must additionally
have its exact effect undo receipt and an empty target effect ledger. Repeated
boosts, other interventions, identity/context change, wake, pause, missing or
late measurements and failures censor rather than manufacture zero outcomes.
The estimator retains negative signed results and marks an incomplete run
invalid instead of silently selecting its successful pairs.

## Correctness findings addressed

- Load changes inside an arm are outcomes, not automatic censoring criteria;
  comparable load bands are required at assignment of the other arm.
- A matching correlation alone is insufficient: receipt key, target, cycle,
  local attribution and stable DecisionId are checked.
- Default Mach policy restoration is not an exact prior. The experiment is
  deliberately restricted to `boost:nice-only`, including the existing
  WindowServer SIP/nice path. Unexpected mixed effects censor the trial.
- I/O role changes made by ordinary boosts now also receive the existing
  TASK_CATEGORY_POLICY TTL backstop; no new actuator or permission was added.
- The new UI row follows the existing primary learning row. Strict key tests
  still reject `boost:Editor`; the typed error is now UnknownClass, because
  the family has one explicitly catalogued trial class.
- Existing canary consent does not opt into boosts. Separate additive consent
  is durable, defaults off, and remains subordinate to global canary off.

## Verification

Single-lane `cargo test --workspace --quiet --no-fail-fast --features
adaptive-multicore -- --test-threads=1`, signature-aware test runner:

```text
Workspace: 5501 passed; 0 failed; 12 ignored; 112 suites
```

Eleven dedicated boost contract tests exercise both random orders, real Ledger
receipt joins, exact undo, stale contexts, incorrect parents, missing windows,
mixed Mach effects, unrelated interventions, deadlines and unsafe gates.
Broker tests exercise receipt-only omission after admission and refusal before
offer; no host mutation is needed. Decision-audit Python suite: 8 passed.
Formatting and diff whitespace checks passed. Existing daemon dead-code warning
in MarkovResourceGateStatus::evaluate remains outside this task.

No release build, installation or live trial was performed. These tests verify
the producer and its integration, not a benefit on this Mac. After a guarded
deploy, `canary on` plus `boost-canary on` explicitly enable bounded sampling;
Continuity can still refuse every opportunity. Status distinguishes opt-in,
gate blocks, measurement, receipt/undo waits, complement waits and censoring.
The evidence concerns paired system utility for this exact nice-only path;
it grants no AIS/RSI/Gold authority and does not certify direct UX or energy.

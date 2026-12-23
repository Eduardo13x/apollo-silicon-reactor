# RLCD Lookup Integrity

## Frozen Contract

Fix silent RLCD lookup failures and misleading retained-evidence labels. Existing
identity, age (64 revisions), maturity, Gold and Continuity gates remain unchanged.
Do not fabricate forecasts or grant historical/imported records live authority.

- One bounded lookup classifies each nomination: empty memory, family, objective,
  pressure, horizon, legacy, scope, age, immature, or ready.
- Runtime aggregates exactly one lookup terminal per evaluated nomination.
- Publish additive serde-default metrics through the existing metrics lock;
  no sensor, disk I/O, new worker or unbounded collection enters the hot path.
- Dashboard separates retained maturity, nomination applicability, and degraded
  predictor recovery. Existing CalGold counter meanings stay unchanged.
- No source changes outside learning/runtime/metrics/dashboard and their tests.
- Preserve dirty tree, persistent learning, all actuators and existing authority.

## Acceptance Matrix

1. Empty and mismatching family/objective/pressure/horizon report distinct causes.
2. Legacy, generation/epoch/session/capability/process/thermal changes, future
   revisions and age >64 never calibrate; schema-old metrics still deserialize.
3. Immature evidence stays neutral; mature negative local evidence reduces a
   comparable later nomination across ordinary cycle advancement and restore.
4. Runtime counters conserve every lookup, without counting gate suppression as
   empirical RLCD evidence. Different action families receive no authority.
5. Dashboard distinguishes retained counts and recovery Gold, reports exact
   mismatch causes, preserves bounded lines and unique row labels.
6. Run focused red/green tests, then affected engine/client tests, daemon check,
   format and diff checks in one Cargo lane. No production deploy in this task.

## Deferred

Do not broaden evidence scope, reset calibration, loosen resource/privacy gates,
enable RSI mutations, force canary opportunities or claim measured user benefit.
The current live counters alone cannot establish which RLCD key dimension fails;
the new causal-neutral diagnostics are the prerequisite for that next decision.

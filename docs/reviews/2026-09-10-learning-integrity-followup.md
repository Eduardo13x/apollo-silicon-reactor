# Learning integrity follow-up

Base: eacd33b2d0a9. Scope: the reproduced restart, pair-comparability and
historical-prior regressions, plus duplicate Survival search on receipt.

## Contracts

- A contextual restore validates installation, capability revision and schema
  before an archived episode can be submitted under a new daemon epoch.
  Execution results retain live identity, generation, deadline and freshness
  checks. No action authority is granted by simulation.
- Complementary canary arms must agree on family, class, exploration arm,
  canonical key, stratum and policy, within the existing experiment horizon.
  Sampling, opt-in, Continuity and privacy gates are unchanged.
- Legacy Markov transitions contribute a total prior of at most four
  observations per source, preserving relative destination frequency. Existing
  recent weights and actuation calibration are not reset.
- The worker produces an opaque oracle result containing its exact input.
  The daemon compares that bounded input against its in-flight request before
  accepting it. It does not repeat beam search. Unsealed/serialized results
  still require the full deterministic oracle check.

## Verification Matrix

- Same-installation restart with a different daemon epoch; foreign installation.
- Wrong action class, wrong arm, expired complementary arm; existing pair tests.
- Legacy 1000:10 transition distribution; existing changing-habit tests.
- Sealed oracle equivalence and stale-epoch rejection; existing forged results.
- Engine tests and daemon compilation/tests through the official hardware profile.

## Boundaries

This change does not enable canary, relax Continuity, reset learned state, or
raise AIS. It is not production acceptance: the 1,000-cycle observation,
real opportunities and latency/energy comparison still require a deployed build.
The broader plan's durable checkpoint acknowledgement, full timing calibration
and persisted family-selection policy are not claimed complete by this patch.

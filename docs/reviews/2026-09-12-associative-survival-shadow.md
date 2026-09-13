# Associative Survival: bounded shadow experiment

## Contract

This is a sparse associative learning experiment inspired by neural expansion
and sparsification, NOT a simulation of the Janelia MaleCNS connectome. No
Janelia data is downloaded or claimed as training data.

The existing Survival runtime supplies WorldStateSnapshot features and its
validated memory/stutter signals. A fixed 128-cell sparse projection retains
eight winners. Only their output weights learn from observed outcomes.

Target: whether a memory or stutter incident is observed in the next 30 seconds.
An already visible incident cannot start a forecast. Each non-overlapping
window is scored BEFORE updating weights. An EWMA base-rate predictor is scored
on the exact same outcomes. These are observational forecasts, not causal credit.

Missing memory/stutter coverage, gaps over five seconds, sleep, kill switch,
duplicate or regressing clocks censor pending observations. Workload, session,
capability, daemon epoch, or feature-schema/shape changes reset the experimental
model. Counters refer to the current context, not lifetime performance.

## Wiring and limits

SurvivalRuntime::tick -> observe_associative_shadow -> validated incident signals
and snapshot -> AssociativeSurvival -> SurvivalEvolutionStatus.associative_shadow.

The predictor does not feed readiness, strategy selection, actuators, WorldModel
authority, medallions, or AIS. Existing checkpoints and episode formats are
unchanged. This first experiment is runtime-only and relearns after restart;
existing historical scars cannot supply its missing full feature vectors.

128 fixed weights, one pending eight-index window, no history growth, no worker,
GPU, sensor query or I/O. Per observation: 512 sparse input reads and bounded
top-eight selection. No full sort or quadratic scan of history.

## Acceptance

- Forecast scored before training; same-window baseline comparison.
- No training on missing, duplicate, interrupted, or already-active incidents.
- Deterministic sparse coding and bounded storage.
- Synthetic contextual replay distinguishes learning from base-rate guessing.
- Engine tests and daemon compilation verify actual wiring.

At least 32 scored windows are needed even for a preliminary comparison. There
is deliberately no automatic promotion: improvement on synthetic replay does
not establish improvement on a real Mac. Live out-of-sample validation and
measured overhead must precede any proposal to use this as a policy adviser.

## Verification performed

- Predictor tests: 5 passed, 0 failed, including contextual synthetic replay.
- `cargo check` for optimizerd and optimizerctl with adaptive-multicore: passed.
- `git diff --check`: passed.
- The additional `associative_shadow_is_wired_without_mutating_survival_authority`
  test was added after those runs. Its Cargo invocation was cancelled while
  waiting behind Claude's workspace build. The available alternative test
  executable was older and matched zero tests; it is NOT verification.
- No deployment, production overhead measurement, or live effectiveness claim.

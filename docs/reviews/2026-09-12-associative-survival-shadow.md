# Associative Survival: bounded shadow experiment

## Contract

The initial inspired-only implementation was superseded at the user's explicit
request. The feature encoder now uses a measured MaleCNS v1.0 right ALPN -> KC ->
MBON pathway: 2,112 neurons and 33,596 original connections. Source URLs, hashes,
selection rules, license and model assumptions are in `assets/MALECNS-NOTICE.md`.
It is a real connectome-constrained subcircuit, not a whole-fly simulation.

The existing Survival runtime supplies WorldStateSnapshot features and its
validated memory/stutter signals. An explicit artificial input adapter feeds
the measured pathway. Eight MBON winners are retained; only their engineering
readout weights learn from observed outcomes. Internal biological counts remain
unchanged. There is no random-topology fallback.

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

45 readout weights, one pending eight-index window, no history growth, worker,
GPU, new sensor query or I/O. The immutable graph is loaded at engine startup.
Propagation takes O(edges + neurons), only when a forecast opens (once per
30-second horizon under continuous coverage), using fixed stack buffers.
Ordinary intervening observations only collect outcomes. No full sort or
quadratic scan of history.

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

## Prior inspired-only verification (superseded)

- Predictor tests: 5 passed, 0 failed, including contextual synthetic replay.
- `cargo check` for optimizerd and optimizerctl with adaptive-multicore: passed.
- `git diff --check`: passed.
- The additional `associative_shadow_is_wired_without_mutating_survival_authority`
  test was added after those runs. Its Cargo invocation was cancelled while
  waiting behind Claude's workspace build. The available alternative test
  executable was older and matched zero tests; it is NOT verification.
- No deployment, production overhead measurement, or live effectiveness claim.

## Real-connectome acceptance

- Exact artifact dimensions and source identities.
- Removing measured edges removes the encoder's output; changing inputs changes
  its output. Invalid connections or inputs fail closed.
- Existing prequential training/replay and censoring tests run on this real
  encoder, not the former random projection.
- Synthetic replay tests mechanism only. Training on local live data begins
  when the updated daemon runs; no historical training is claimed. Existing
  root-only telemetry could not be read because sudo authentication was absent.

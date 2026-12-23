# Systemic Core v2 — persistent multi-resource world model

Status: frozen implementation contract, 2026-11-07.

This plan supersedes the v1 deferral of persistent `WorldStateDelta` / `CausalDynamicsModel`
expansion. UnifiedState v2 remains the semantic ingress and conservative fallback; the learned
world model described here is the persistent dynamics owner. It is advisory only. The existing
Unified Core / RLCD / dispatch path remains the single action authority.

## Non-negotiable invariants

1. Missing telemetry is never a healthy zero. Every learned state, delta and forecast carries
   per-axis availability/support.
2. Only real admitted transitions update observed dynamics, calibration, attribution or Gold.
   Simulation, GPU imagination and recursive model rollouts never mint observed evidence.
3. Every decision compares an explicit no-action future with every candidate action that already
   exists for that decision. The model cannot synthesize a new actuator command.
4. World-model influence is demotion/ranking/admission advice under existing producer authority,
   RLCD, safety, protected-process, privilege, continuity, survival and rollback gates. It cannot
   override a reject or become a second arbiter.
5. `DecisionId` remains the exact-once join between proposal, materialization, execution, measured
   outcome, calibration and learner update.
6. Old persisted state remains loadable when structurally compatible. Legacy state without sensor
   availability is restored as shadow prior, not current authoritative evidence.
7. No deploy, daemon restart, production-state mutation, or claim of real Mac improvement is part
   of this task.

## Persistent state contract

`WORLD_STATE_SCHEMA_VERSION = 2`. The learned output order is append-only and fixed:

| # | Axis | State normalization | Delta sign | Availability |
|---|---|---|---|---|
| 0 | memory pressure | `[0,1]` | `+` worse | pressure collector alive |
| 1 | fluidity | `[0,1]` | `+` better | fluidity observation admitted |
| 2 | perceptual latency | `[0,1]` | `+` worse | samples > 0 and not withheld |
| 3 | package energy/power | watts / bounded reference | `+` worse | both endpoints have measured package watts |
| 4 | CPU busy | `[0,1]` | `+` worse | CPU sample present |
| 5 | thermal | `[0,1]` | `+` worse | recognized thermal observation |
| 6 | memory thrashing | bounded normalized rate | `+` worse | thrash source admitted |
| 7 | host stall | `[0,1]` | `+` worse | stall sample present |
| 8 | compressor pressure | `[0,1]` | `+` worse | compressor sample present |
| 9 | positive swap growth | signed source -> positive-growth burden | `+` worse | signed swap-rate sample present; reclaim is not damage |
| 10 | refault pressure | bounded normalized rate | `+` worse | refault sample present |
| 11 | scheduler jitter | p95 / bounded latency reference | `+` worse | jitter sample count > 0 |
| 12 | WindowServer load | CPU fraction | `+` worse | WindowServer process observation exists |
| 13 | sampled storage I/O activity | sampled-process read+write MB/s / bounded reference | `+` higher contention/cost | a valid process-rusage delta window exists |
| 14 | network retransmit pressure | retransmits / bounded reference | `+` worse | at least one network interface + rate sample |
| 15 | network listen-drop pressure | `[0,1]` | `+` worse | at least one network interface + rate sample |
| 16 | GPU active residency | `[0,1]` | `+` higher resource demand | validated `gpu_active_residency` sample |
| 17 | OOM/survival risk | `p_oom_30s [0,1]` | `+` worse | hazard publication present for the cycle |
| 18 | Apollo cycle cost | daemon p95 / 75ms budget | `+` worse | control-loop timing has samples |
| 19 | Apollo failure rate | bounded failures / cycles | `+` worse | cycle/failure counters are meaningful |

Disk capacity remains a separate observed context feature and diagnostic. It must never be labelled
I/O latency or throughput. If sampled process I/O cannot be observed in a cycle, axis 13 is unavailable.

Audio/call state, foreground/app-launch/window-operation state, disk-capacity pressure and other
protection context are input features, not reward-bearing outputs. In particular, a call ending must
never look like a beneficial transition.

### Availability representation

The hot-path representation uses a fixed value vector plus an axis mask. Numeric storage may contain
neutral placeholders for unavailable axes, but no loss, utility, support, confidence or authority may
consume those placeholders. `WorldStateDelta` exposes availability in its serialized form so roundtrips
preserve observed-zero vs unavailable.

`between(before, after)` marks an axis available only when both endpoints have compatible measured
samples. Sensor disappearance/reappearance therefore does not create a transition. Algebra is mask
aware: scaling preserves a mask; subtraction/intersection requires both operands; sequential state
application never makes an unknown axis known merely because a model emitted zero.

### Signed semantics

All deltas remain signed. Fluidity is the sole health-oriented axis (`+` means improvement). Burden
axes use `+` for worsening. Swap source rate remains signed at telemetry ingress; the learned burden
axis represents positive growth without interpreting negative reclaim as harm. Direction is never
destroyed before attribution/calibration.

## Regressor and support contract

Each dynamics regressor persists per-output support/evidence in addition to ensemble weights and
residual variance. A real transition updates only available output rows. Validation MAE, interval
coverage, residual variance and aggregate uncertainty use only measured/supported axes; adding missing
axes can never improve apparent calibration by denominator dilution.

Empirical support is separate from model uncertainty and calibration risk:

- **support**: effective real-sample mass per relevant output plus bounded feature-support statistics;
- **uncertainty**: ensemble disagreement + residual uncertainty on supported outputs;
- **calibration risk**: empirical prequential error/coverage plus decision-value consistency error.

The model keeps bounded feature support statistics (no quadratic feature-cross explosion). A forecast
is out-of-support when the current feature vector materially exceeds learned support, when relevant
outputs have insufficient real evidence, or when installation/hardware/source epoch is incompatible.
Out-of-support forecasts are diagnostic only and have zero ranking authority.

Forecast influence weight is monotone non-increasing in uncertainty and calibration risk, and monotone
non-decreasing in empirical support. Any hard threshold may reduce it to zero. Family fallback never
gains causal authority merely from broader sample count.

## Features and coupling

Feature encoding contains bounded state values plus explicit availability indicators and a small,
hand-chosen set of meaningful couplings: memory×thrash/refault/swap, CPU×thermal, CPU×jitter/stall,
WindowServer×fluidity/latency, storage-I/O×launch/window operation, network×call context,
GPU×thermal/energy, OOM×memory dynamics and Apollo-cost×host pressure. Missing inputs use neutral
numeric placeholders only together with an availability bit. No automatic O(N²) crosses.

## Persistence and migration

World-state schema is independent of the actuator-evidence and telemetry-context schemas. A compatible
telemetry-context schema bump must not erase the dynamics model.

Migration rules:

- historical 7-output/12-feature regressors: run the existing 7→8 remap first, then append v2 axes;
- current 8-output/13-feature regressors: append v2 axes without relabelling indices 0..7;
- legacy weights may survive as **shadow priors**, but all per-axis authority/calibration is reset because
  v1 did not persist availability; new axes begin unavailable/unlearned;
- legacy energy authority is never reconstructed from `0`, because old code collapsed missing watts;
- restored trusted causal effects lose output authority until fresh v2 observed support re-establishes
  the corresponding axis mask; provenance/audit lineage may remain;
- installation mismatch resets local learned authority; unknown or mismatched hardware blocks forecast;
- non-finite, corrupt, oversized, impossible-dimension or stale state is discarded/sanitized at the
  smallest safe component boundary;
- future world-state schema is quarantined/preserved without reinterpretation or downgrade;
- causal model remains bounded by count and deterministic serialized-size budget; eviction chooses
  weakest/stalest evidence coherently across model and edge metadata.

## Real transition learning

No-action dynamics continue learning ordinary operation only from uncontaminated windows: same workload,
bounded monotonic time/cycle gap, no issued/resolved/pending actions, valid origin/hardware, and admitted
context. This is the first-class baseline model.

Action dynamics continue to train only from measured, admitted outcomes. Exact/workload/family models
may all be updated, but output rows require a measured raw transition. Counterfactual-adjusted causal
effect on an axis additionally requires supported no-action evidence for that axis; otherwise the raw
transition is descriptive only and cannot become causal authority.

Duplicate `DecisionId`/sample IDs, replay after restart, pending/incomplete episodes, unknown attribution,
confounded cohorts and simulated transitions do not train observed dynamics or calibration.

## Explicit counterfactual comparison

`TemporalSequencePlan` is generalized into the common comparison surface. For each live candidate set it
must expose:

- explicit `no_action` forecast;
- one forecast for every candidate already available to the owning decision lane;
- candidate-minus-baseline multi-resource delta;
- utility decomposition: experience, performance, stability/survival, resources, energy, Apollo cost;
- per-axis availability/support and bottleneck contribution;
- empirical support, uncertainty, calibration risk, OOD/abstention reason;
- evidence scope/id/revision only when actually earned.

Do-nothing is first-class and can win. Unknown is distinct from do-nothing winning.

For root dispatch, the temporal candidate set expands beyond Boost/QoS to every materialized root action
with an actuator key. Existing external lanes (`markov_prewarm`, interaction QoS, I/O shaping,
Chromium e-core/purge/jetsam, predictive threshold/profile/prethrottle/purge, network-flow and other
materialized side bridges) use the same comparison API before their owning lane admits them. The world
model does not move ownership or bypass each lane's existing gates.

## Utility and bottleneck diagnosis

Utility is decomposed, not a single opaque score. A shared candidate-vs-baseline scalar may be used for
ordering only after component calculation and only over axes supported in both forecasts. Missing axes
contribute neither health nor gain; they are reported as unavailable. Safety/survival components are
lexicographically protected from optional performance/energy gain.

The diagnosis reports a dominant bottleneck and bounded secondary coupled bottlenecks from supported
axes. Apollo self-cost may itself be the dominant bottleneck. Context-only protected states (audio/call)
may increase the cost/risk of interventions but cannot generate positive reward by disappearing.

## Decision-value calibration

The value actually consumed by ranking is calibrated against real outcomes. Apollo records the predicted
action-vs-no-action advantage at decision time in bounded `CalibrationProvenance`. On resolved local Gold,
the same `DecisionId` compares it with the measured counterfactual-adjusted utility. This is the primary
off-policy advantage-consistency residual.

Additionally, when a real post-state and a supported next no-action value are available, Apollo records a
bounded Bellman-like residual `predicted_value - (realized_step_value + gamma * continuation_value)`.
This controls forecast trust only. It is not causal attribution, not a reward label, and not an
implementation claim of the doubly-robust estimator from the Bellman Calibration paper.

Calibration state tracks signed error, normalized MAE, interval coverage/Brier where applicable,
advantage residual and Bellman-like residual separately. Good calibration cannot create causal authority;
poor calibration can downweight or block imagination.

## Literature mapping

Primary sources were freshly re-checked on 2026-11-07. Paper-backed principles and Apollo-specific
adaptations are deliberately separated below; benchmark results are never treated as evidence about this
Mac or this daemon.

Paper-backed principles adopted:

- DreamerV3 — Hafner, Pasukonis, Ba & Lillicrap, *Mastering diverse control tasks through world models*,
  Nature 640 (2025), DOI `10.1038/s41586-025-08744-2`; original preprint arXiv:`2301.04104` under the
  title *Mastering Diverse Domains through World Models*. Principle: learn a predictive world model from
  real experience and use imagined futures for planning. **Apollo adaptation:** imagination is strictly
  advisory and never re-enters the observed/Gold transition stream.
- van der Laan & Kallus, *Bellman Calibration for V-Learning in Offline Reinforcement Learning*,
  arXiv:`2512.23694` (2025). Principle: the value estimate actually used for decisions can be diagnosed
  against Bellman-consistent targets under off-policy data. **Apollo adaptation:** Apollo records only a
  bounded Bellman-like consistency residual using a real resolved immediate utility plus a supported
  no-action continuation. It does not claim the paper's doubly-robust estimator, realizability results, or
  post-hoc recalibration algorithm.
- Frauenknecht, Subhasish, Solowjow & Trimpe, *On Rollouts in Model-Based Reinforcement Learning*, ICLR
  2025 (Infoprop). Principle: separate epistemic from aleatoric uncertainty and terminate/downweight model
  rollouts as accumulated model error corrupts their support. **Apollo adaptation:** support, transition
  calibration risk, decision-value calibration risk and uncertainty independently reduce model influence;
  unsupported/high-risk imagination reaches zero influence rather than producing synthetic training data.
- Malik et al., *Calibrated Model-Based Deep Reinforcement Learning*, ICML 2019, PMLR 97:4314-4323.
  Principle: uncertainty consumed by planning should itself be empirically calibrated. **Apollo
  adaptation:** per-axis transition validation and separate decision-value/Bellman diagnostics are exposed
  independently instead of collapsing all epistemic risk into one confidence scalar.
- Wu et al., *OCEAN-MBRL: Offline Conservative Exploration for Model-Based Offline Reinforcement
  Learning*, AAAI 2024, DOI `10.1609/aaai.v38i14.29520`, and Liu et al., *MICRO: Model-Based Offline
  Reinforcement Learning with a Conservative Bellman Operator*, IJCAI 2024, DOI
  `10.24963/ijcai.2024/507`. Principle: model error/OOD regions require explicit conservatism rather than
  optimistic exploitation. **Apollo adaptation:** conservatism means abstention, demotion or zero model
  influence; the world model never becomes a second actuator or manufactures a specialist proposal.
- Xu, Liang & Lan, *CRPO: A New Approach for Safe Reinforcement Learning with Convergence Guarantee*,
  ICML 2021, PMLR 139:11480-11491. Principle: objective improvement and constraint satisfaction are
  distinct concerns. **Apollo adaptation:** existing hard safety, survival, protected-process, privilege,
  kill-switch and rollback gates remain external constraints that model utility cannot trade away.

Reviewed but not adopted directly:

- Gao et al., *Beyond Outcome Rewards: Post-Rationale Distribution Optimization for Selective Prediction
  in Reasoning Models*, arXiv:`2609.38850` v2 (2026). Its proper-score / decision-aligned calibration idea
  is relevant only as a conceptual analogy; its rationale/LLM training machinery does not transfer to the
  machine-control world model. Importantly, the primary arXiv record is PRDO; it must not be cited as an
  "OpenJev-RLCD" paper.
- Pan et al., *RLCSD: Reinforcement Learning with Contrastive On-Policy Self-Distillation*,
  arXiv:`2606.11709` (2026). This is token-level reasoning-model self-distillation and supplies no needed
  mechanism for Apollo's measured multi-resource transitions.
- TypeSafe/Jev's public "RLCD" label is **not treated as a paper-backed algorithm** here. As of this
  verification pass, no primary academic publication with a reproducible TypeSafe RLCD objective/training
  recipe was found. Apollo's internal RLCD naming therefore documents its own existing learning/authority
  path and must not imply reproduction of TypeSafe's unpublished method.

No benchmark result from any paper is evidence of improved macOS performance.

## Arbiter / RLCD integration

There remains one arbiter. The world-model comparison becomes a bounded advisory input before candidate
ordering. RLCD's learned authority cap remains upstream; world-model trust may only reduce effective
ranking/admission influence unless a pre-existing explicitly-authoritative evidence path already permits
bounded reordering. It never raises a producer above its authority, changes an unsupported intent into an
Apply, or overrides decisive veto, bridge, budget, continuity, survival, root/non-root or safety checks.

`DecisionLedger` persists the bounded no-action/candidate forecast summaries needed to calibrate the exact
decision later. Observed outcome, model forecast and promoted causal evidence remain distinct types/fields.

## Observability

Bounded diagnostics answer, per latest decision/selected action:

- dominant + coupled bottlenecks;
- selected intervention or explicit no-action;
- baseline and action predicted vectors;
- cross-resource action-minus-baseline delta;
- available/supported axis mask;
- support, uncertainty, calibration risk and OOD/abstention reason;
- predicted decomposed utility;
- actual observed post-action vector when resolved;
- per-axis prediction error;
- attribution/evidence actually earned;
- dynamics/calibration/RLCD update counts and residuals;
- reason imagination was downweighted/rejected;
- Apollo model/control-loop overhead.

The UI/metrics vocabulary must explicitly distinguish `observed`, `counterfactual`, `imagined`,
`promoted-causal`, and `resolved-outcome`.

## Acceptance matrix

Minimum mechanical coverage:

1. v2 roundtrip preserves values, masks, support and calibration.
2. 7-axis/12-feature and 8-axis/13-feature checkpoints migrate without relabel and without new evidence.
3. missing field/mask never becomes measured zero; measured zero remains distinguishable.
4. future schema is quarantined; corrupt/non-finite/oversized/wrong-dimension state fails conservatively.
5. origin/hardware/staleness gates fail closed; compatible context-schema changes do not erase dynamics.
6. each optional sensor disappearing/reappearing cannot synthesize a delta.
7. partial targets update only available rows and per-axis denominators.
8. signed swap semantics survive roundtrip and learning.
9. clean no-action operation trains baseline; contaminated windows do not.
10. local Gold action transitions train exact/workload/family once; duplicate DecisionId/sample does not.
11. simulation/GPU imagination cannot increment Gold, observed transition, attribution or promotion counts.
12. explicit no-action forecast exists; action beats baseline, baseline beats action, and unknown are distinct.
13. every live root candidate is evaluated; external side-bridge lanes call the same comparison without
    transferring actuation ownership.
14. unsupported relevant axes, OOD, high uncertainty and high calibration risk independently reduce or
    block model influence.
15. calibration and Bellman-like residual update only from real resolved transitions and never grant
    causal authority.
16. world-model advice cannot override safety/gate rejects, protected processes, privilege or survival.
17. rollback/restart/exact-once DecisionId semantics remain unchanged.
18. observability surfaces baseline/action vectors, masks, support/calibration, actual outcome and error.
19. model count/serialized bytes remain bounded and hot-path cost is measured.
20. affected unit/persistence/migration/counterfactual/calibration/integration/regression suites, crate/bin
    suite, formatter and `git diff --check` pass locally.

## Local closure evidence — 2026-11-07

The systemic implementation was closed with the repository's integration gate, not merely with focused
world-model tests:

- `telemetry_medallion::tests::` is 141/141 green, including the regression that ensures an unavailable
  no-action baseline cannot erase a measured treatment transition;
- the complete task-end suites are green: `cargo test -p apollo-engine` exits 0 and the optimizer binary
  suites are 127/127 for `apollo-optimizerctl` and 521/521 for `apollo-optimizerd`;
- the adaptive-multicore workspace release suite
  `cargo test --workspace --release --all-targets --features adaptive-multicore -- --skip e2e_ --test-threads=1`
  exits 0; the engine unit target alone executes 3,636 tests, followed by the remaining integration targets;
- that release gate found a real compatibility defect in an old policy-scorer fixture: the production
  freeze guard now accepts `Option<f64>` for OOM availability, while the fixture still passed bare `0.0`.
  The test now uses `Some(0.0)` only where it explicitly means a measured zero OOM probability; the
  focused release target is 3/3 green. Production semantics were not weakened to make missing OOM equal zero;
- strict Clippy with `adaptive-multicore` and `-D warnings` exits 0;
- `./scripts/build-release.sh` exits 0 and verifies the portable build manifest at
  `target/apollo-adaptive-multicore/apollo-build-manifest-v2`;
- the isolated candidate daemon E2E/benchmark is 21/21 green. It runs the real candidate in `--dry-run`
  with temporary socket and kill-switch paths, and reports `cycles_in_10s=4511663`, socket flood 32/32,
  profile verification 1 and clean health 1. This number is a synthetic local throughput score, not a
  before/after claim about the installed daemon or macOS;
- the live `apollo-stress-bench.py` was deliberately not used as candidate evidence because it reads the
  installed daemon and applies real host pressure. Running it here would mix the old production binary with
  the local candidate and would not validate this code revision;
- `cargo fmt --all -- --check` exits 0 after formatting only the files explicitly reported by the formatter,
  preserving the unrelated dirty worktree.

No deployment, launchd restart, production-state mutation or post-deploy measurement occurred in this gate.

## Explicitly not claimed

This task can establish local contract correctness, migration safety and deterministic test behavior. It
cannot establish that Apollo makes the user's Mac faster, smoother, cooler or more efficient. That would
require a separately authorized deploy/restart and fresh post-deploy mechanical evidence.

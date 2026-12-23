# Systemic Core: Research and Evolution Direction

Research date: 2026-11-07. Proposal only; no production behavior changed.

## Primary Literature

1. [PRDO, arXiv 2609.38850v2, revised 2026-11-01](https://arxiv.org/html/2609.38850v2).
   Previously titled OpenJev-RLCD. Trains the deployed post-rationale answer
   distribution with proper scores, separately for each sampled rationale.
   Better selective ranking is not necessarily better full-coverage accuracy.
   This is language-model research, not an evaluated macOS controller.
2. [RLCSD, arXiv 2606.11709v2, revised 2026-09-14](https://arxiv.org/html/2606.11709v2).
   Contrasts correct and incorrect privileged contexts to reduce stylistic
   artifacts in self-distillation. RLCSD is distinct from calibrated-decision
   RLCD. Its token-level training cannot be copied directly into Apollo.
3. [CRPO, arXiv 2607.28026, 2026-07-30](https://arxiv.org/abs/2607.28026).
   Uses contrastive self-distillation and entropy signals for agentic LLM
   training. Relevant as a warning about privileged-teacher exposure bias;
   not evidence that simulated Apollo strategies improve real workloads.
4. [DreamerV3, Nature, 2025-04-02](https://pmc.ncbi.nlm.nih.gov/articles/PMC12003158/).
   Learns environment dynamics and trains behavior through imagined trajectories.
   Published cross-domain results concern benchmark environments. They do not
   establish desktop benefits or justify its full training cost on this Mac.
5. Bellman Calibration for V-Learning in Offline RL (2025).
   Calibrates the value consumed by the decision rule against Bellman-consistent
   off-policy targets. For Apollo the useful lesson is that ranking quality alone
   is insufficient when value magnitude influences admission or horizon choice.
6. Calibration-risk routing for controlled world-model adaptation (2026).
   Separates fit, selection and calibration evidence, then reduces the influence
   of imagined trajectories outside calibrated support. In Apollo that maps to
   an uncertainty/authority ceiling; imagined evidence still cannot mint Gold.

The applications below are engineering proposals, not results from these papers.

## Current Repository Evidence

- `unified_cognitive_state.rs`: nine typed input regions, preserving freshness
  and unavailable observations, plus the learned projection.
- `unified_cognitive_heads.rs`: ten heads, including Dynamics, Value, Planner,
  Causal, Survival and Meta; bounded nomination and execution budgets.
- `cognitive_contract.rs`: fourteen intent families, including kernel tuning,
  memory, I/O, network, energy, prewarm and coordinated actions.
- `unified_cognitive_learning.rs`: empirical RLCD memory uses weighted outcome
  counts, compiled effectiveness bounds and Brier error. This is not a trained
  PRDO language model and should not be advertised as one.

These contracts are not proof that every sensor, actuator bridge or prediction
is live. Graphify locates relationships; current source and runtime receipts
must establish actual coverage.

## Target: Explain the System, Not Just Score an Action

Use the existing core, not an additional independent planner:

`snapshot -> bottleneck hypothesis -> action/no-action futures -> value/risk ->`
`single arbiter -> existing actuators -> ledger outcomes -> calibrated update`

1. Represent demand and contention jointly: runnable work, memory/compression,
   swap/refault rates, I/O queues, GPU contention, network waits, media deadlines,
   thermal/energy limits and Apollo's own cost. Unobserved is not zero.
2. Predict a vector of future changes with uncertainty and explicit horizons,
   rather than only whether a boost will help. Compare feasible interventions
   with an explicit no-new-action baseline and existing outstanding leases.
3. Separate prediction calibration, action usefulness, execution reliability
   and causal authority. Censoring is not failure, no-op is not a measured win,
   and simulation cannot award observed Gold.
4. Score the distribution actually consumed by the arbiter. Keep contributor
   and aggregate calibration separate; averages must not conceal bad experts.
5. Choose by expected user benefit minus overhead and risk, within existing
   safety/Continuity constraints. Do not chase RAM occupancy, zero swap,
   accelerator utilization or AIS as surrogate goals.
6. Learn ordinary dynamics from valid observational windows; acquire stronger
   action-effect authority only from attributable outcomes and comparable
   experiments. Normal use must remain useful training even without a crisis.
7. Keep planning, replay and distillation bounded and off the control path.
   Teachers transfer predictive capability only after local validation;
   retaining a teacher is preferable to absorbing an unhelpful one.
8. Treat model calibration as part of the state of knowledge. A predicted
   future outside validated support remains a hypothesis with reduced weight,
   even when its point estimate is attractive.
9. The Unified Core must consume semantic system values, not just region names
   and freshness. Carrying an `io_network` container is not evidence that
   network state participates in the decision.

## First Implementation Slice

Audit existing Dynamics/Value outputs against the typed state and all supported
bridges. Produce a coverage matrix: observed, predictable, actionable, measured,
causally supported, or unavailable with a reason. Then close one demonstrated
cross-resource gap end to end rather than adding another module by name.

Test against a deterministic heuristic at equal compute budget, using held-out
episodes and chronological splits. Include unseen workloads, 8/16/32 GiB
profiles, sensor failures, changed capabilities, confounding and censored windows.
Report forecast quality, risk/coverage, actual UX and energy including Apollo,
causal uncertainty and ablations. No percentage gain is promised in advance.

The 2026-11-07 source audit found the first concrete gap: `UnifiedState` carries
typed workload/memory/scheduling/visual/io-network/media/energy-thermal/survival
regions, but the live planner consumes their freshness far more than their
numeric content. Production ingress is also thin: `io_network` carries memory
thrashing only, scheduling repeats global CPU, and Apollo's own control-loop cost
is outside the unified state. The first implementation task therefore fixes
semantic ingress and makes those values produce a bounded systemic diagnosis
before expanding the persistent causal-dynamics vector.

Broad system understanding is the goal; unbounded compute, unrestricted kernel
mutation, unavailable sensors and removal of privacy/safety are not requirements.

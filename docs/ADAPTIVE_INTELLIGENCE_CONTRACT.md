# Adaptive intelligence contract

Apollo already owns calibration, world-model imagination, drift detection,
shadow self-improvement, dual-rate learning, exploration, and policy rollback.
This contract adds the missing transversal layer. It does not add eight new
engines, does not grant actuator authority, and does not let a learner rewrite
the criteria that certify its own evolution.

## Existing coverage

| Requested capability | Already present | Remaining gap closed here |
| --- | --- | --- |
| Intrinsic metacognition | `MetaCognition` ECE, humble mode, per-subsystem debias | Diagnose the deficient engine and apply the sealed strategy to existing gates |
| External verification (SEAL) | Saga, Guardian, `PolicyRollbackGuard`, foundry shadow-only | Self-authored scores cannot accept a candidate; sealed exogenous audit decides |
| World model / counterfactuals | `world_model`, GPU imagination, prediction ledger, Rubin drift | Prefer the world-model imagined drop versus the realized causal outcome when both are ready |
| Epistemic accounting | composite `EpistemicUncertainty` | Per-knowledge-unit belief, evidence, confidence, validity, contradictions, lineage |
| Cognitive immune system | adversarial probe, evidence promotion, saga reject | Quarantine and revoke contradicted units; restore drift quarantine after agreeing evidence |
| Cognitive budget | value-scheduler optional-work tiers | Depth selection from expected utility, cost, and risk |
| Curriculum | exploration scheduler, microexperiment lab | Name the least-evidenced regime and mark when the live workload is collecting |
| Memory organization | typed `cognitive_memory` rings | Applied layout reorders `recall`; `query()` keeps insertion order |
| Neuroplasticity | RSI/`evolvable` catalog, StableCore refused | Reweight LinUCB, Kalman, and NARS/monopoly participation inside floors/ceilings |
| Drift / unknown situations | `DriftDetector`, cognitive router OOD abstention | Invalidate stale units; a regime is unknown when it lacks samples or usable knowledge |
| Transfer | `ReptileMeta` workload fingerprints | Transfer only when the source has unquarantined evidence; a target that already has units must also have usable knowledge |

## Sealed rules

1. Exogenous criteria are compile-time constants. No runtime setter exists.
2. A candidate's self-score is logged and ignored for acceptance.
3. Acceptance requires enough exogenous samples and no regression beyond
   `max(delta_min, rho * |incumbent|)`.
4. Memory-layout and specialist-weight changes apply only after an accepted
   exogenous verdict for that proposal.
5. Safety, Guardian, saga verifiers, and StableCore stay outside this layer.
6. The layer advises and reorganizes cognitive participation. It does not
   emit `RootAction`s.
7. Production observation prefers the world-model imagined drop versus the
   realized causal outcome when both are ready. Otherwise it uses the causal
   predicted/realized pair, then the RL score versus realized effectiveness.
8. RSI promotion consults the sealed exogenous audit on the canary
   treatment/control pair. A self-score cannot promote a regressing candidate.
9. Reflex depth, `conservative-observe`, and `recheck-knowledge` may only
   withdraw optional work already gated by continuity. They cannot loosen
   Guardian, saga, survival, or exploration authority. `increase-exploration`
   cannot open an arm those gates already closed. `recalibrate` continues to
   use the existing MetaCognition debias.
10. Knowledge contradicted past the quarantine threshold is revoked on the
    same observation cycle. Drift quarantine remains reversible: a later
    agreeing observation, after drift has fallen, restores that unit.
    Revoked units stay revoked.
11. Specialist reweight and memory-layout switches apply only after a sealed
    exogenous shadow audit of the candidate against the incumbent. The
    first cycle cannot reorganize. A later rise in prediction error restores
    the previous weights and layout.
12. Transfer may soften depth for an unknown regime. It does not mark that
    regime as evidenced, and it does not authorize an action. A target
    regime that already holds knowledge units can receive transfer only
    while at least one of those units remains unquarantined and unrevoked.
13. Applied LinUCB, Kalman, and NARS/monopoly participation scales the
    existing specialist votes. It cannot bypass accuracy weights, Guardian,
    or saga authority.
14. An applied memory layout reorders `CognitiveMemory::recall` and the
    assistant `MemoryQuery` reply. Insertion order and `query().last()`
    stay unchanged so explain still reports the newest trace.
15. Curriculum names a workload fingerprint with no usable knowledge when
    one exists; otherwise it names the least-evidenced fingerprint. It can
    mark that the live workload is the one still collecting experience. It
    cannot switch the user's workload or open an exploration arm.
16. In the daemon, traces written during the current cycle are stamped with
    the same workload fingerprint the adaptive layer uses as its regime,
    after that cycle's mode is classified. Assistant-only ticks without that
    stamp keep the observational JEPA regime bits.
17. A reorganization candidate is shadow-scored against the incumbent on the
    same exogenous measurements before it can be accepted. Specialist weights
    use the participation-weighted MetaCognition calibration gap. Memory
    layout uses the first memory trace that layout would recall, when memory
    is present. Otherwise it uses the knowledge unit that layout would recall
    first. Live prediction error is the restore baseline, not the candidate
    score. The first cycle still cannot reorganize. Self-score remains ignored.
18. After the current observation updates, quarantines, restores, or
    revokes knowledge, a regime is unknown when its sample count is below
    `MIN_EXOGENOUS_SAMPLES` or `usable_confidence` is absent. Observation
    count alone does not keep a regime known.

## Remaining gaps

| Gap | Why it stays open |
| --- | --- |
| Later live restore after a shadow accept | A shadow accept can still be undone when later prediction error rises past the reorganization baseline |
| RL, causal-graph, and freeze-intelligence weights | Those subsystems are already debiased or safety-gated; scaling them here would duplicate MetaCognition or touch freeze authority |
| `increase-exploration` as an actuator | Opening an exploration arm would loosen an existing gate |
| Production observation of this layer | The installed daemon publishes adaptive metrics. Durable learning is still closed by missing Pair Gold provenance, and the installed binary still fails ledger conservation. Local fixes are not deployed. See `docs/ADAPTIVE_STAGE_RECONCILIATION.md`. |
| Paper benchmarks | The cited PDFs that returned 403 were not reproduced |

## Papers consulted

- Liu & van der Schaar, arXiv:2506.05109 — intrinsic metacognitive learning.
- Guo et al., arXiv:2607.24300 — sealed exogenous acceptance.
- Feng et al., arXiv:2502.05907 — continual world model and curriculum.
- Experience-driven lifelong learning, arXiv:2508.19005.
- ALMA repository `zksha/alma` — memory design as a learnable object. The
  OpenReview PDF returned HTTP 403.
- Dual-Process Agent, Electronics 2026, 15(6):1232.
- MUSE, Neural Networks / arXiv:2411.13537 abstract. ScienceDirect returned 403.
- Recalibrate SSRN 6411378 returned 403. Drift invalidation uses Apollo's
  existing `DriftDetector` plus this contract's knowledge-unit expiry.

## Non-claims

This contract does not claim production AIS change, deployed daemon behavior,
or reproduction of the papers' original benchmarks.

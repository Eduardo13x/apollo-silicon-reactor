# Bounded DREAM replay for Apollo RSI

## Evidence and scope

Sources: https://dream-rsi.com/ and its 36-page technical report,
https://dream-rsi.com/assets/dream-rsi.pdf (sections 2-3 in particular).
The upstream repository https://github.com/zhengkid/Dream-RSI lists the full
implementation as not yet released. This is a native Rust adaptation of the
published mechanism, not an installation of unavailable upstream software.

Graphify was queried first; its existing graph predates the untracked RSI/JEPA
modules. Current source is authoritative. Production currently admits Foundry
before asking JEPA for a proposal; JEPA refuses while another candidate is open.
RSI also admits two candidates despite sharing one private MicroCanary runtime.

## Frozen contract

```text
Foundry / conservative core / conservative meta / JEPA residual
                    -> bounded proposal set (4)
                    -> DREAM search-order advisor
                    -> ONE existing RSI candidate pipeline
                    -> replay gate -> shadow -> real MicroCanary
                    -> MutationAuthority (unchanged) -> overlay / rollback
                              |
               measured closed windows, including regressions
                              v
               bounded discovery roots and evaluated branches
                              -> replay fixed ordering policies
                              -> incumbent + chronological validation
```

JEPA suggests what is poorly modeled. Only completed, finite, distinct real
control/treatment windows supply replay rewards. Forecasts, generic telemetry,
shadow costs, expired trials and incomplete pairs are not measured rewards.
Replay is a search-efficiency proxy over recorded attempts, NOT an exact
counterfactual simulator of macOS. Replay cannot grant Gold, AIS or promotion.

Owner: RsiRuntime. New pure `dream_replay` module stores numeric/enumerated
traces; it has no actuator, model-weight mutation or compilation access.
Roots group attempts by parent generation and coarse regime, at most eight
attempts per root and eight roots. Each evaluated attempt is a recorded fork
from that generation, not a fabricated transition. Within a root, ordering
policies may reveal only recorded nodes and cannot inspect their scores before
selection. They spend the same two-attempt budget. No parallelism bonus: Apollo
must not reward extra hardware activity. Score = average best-so-far measured
improvement over two attempts minus attempt cost: finding a good result earlier
matters. Regressions remain negative. Roots must cover the current proposal set;
an unavailable live branch cannot contribute to an offline ordering advantage.

Three immutable orders: existing Foundry/Core/Meta/JEPA, prediction-first,
and stability-first. Include incumbent; require at least three comparable roots
with multiple branches, use older roots for selection and newest for validation,
and reject any per-root regression. An unrecorded opportunity uses deterministic
fair exploration, not an invented reward. Every fourth admission rotates among
currently eligible branches so Foundry cannot permanently starve JEPA.

Admission collects proposals before mutating RSI and admits at most one.
All existing Continuity, pressure, sleep, disabled and promotion gates remain.
Replay runs only at an eligible admission, is cached between trace updates,
and performs bounded work (3 policies x 8 roots x 8 attempts). No new workers,
per-cycle checkpoint or accelerator work is added. The advisory sidecar shares
the existing durable RSI checkpoint cadence, not a new polling/write loop.

History is installation/hardware/capability scoped. Missing origin disables
replay; scope changes invalidate advice and incompatible pending trace capture.
Restart cancels trace eligibility of unfinished experiments. Rollback removes
positive credit from its recorded attempt and invalidates cached advice.
Record each completed candidate once, even if it remains pending promotion.

Persistence uses the existing RSI checkpoint cadence and an independent
`rsi_state.dream.json` sidecar, versioned, <=32 KiB, permissions 0600 and atomic
rename. The existing RSI schema is unchanged. Old/missing/corrupt replay starts
empty without resetting RSI/JEPA/World Models. Recompute advice after restore;
never trust a serialized winner. No titles, paths, process identities or content.

Status/dashboard distinguish replay roots, measured trials, policies evaluated,
selected ordering, selections influenced, and coverage/parked/disabled blockers.

## Acceptance matrix

- Existing overlapping candidate admission fails; only one private canary owner.
- Repeated eligible JEPA proposals get a turn without inventing extra proposals.
- Replay improves order on repeated recorded successes, preserves the incumbent
  on ties and rejects a chronological holdout regression.
- Unseen branches, NaN/Inf, incomplete/duplicate strata and passive predictions
  cannot create rewards; negative measured outcomes do not become positive.
- Deduplication, eight-by-eight eviction, rollback invalidation, corrupted and
  oversized persistence, legacy restart, unknown origin and hardware change.
- Kill switch/disabled and parked work do not select or run replay.
- Runtime test traverses real RSI windows into replay, persists and reloads it;
  replay alone cannot promote a generation. Dashboard owns a distinct line.
- Focused tests, then affected engine/binary suite and fmt/diff checks. One Cargo
  lane. No deployment or production-performance claim without separate evidence.

## Explicitly deferred

Upstream LLM policy-code rewriting, arbitrary code execution, imagined labels
for JEPA training, automatic Gold, accelerator utilization targets, and claims
of upstream speedups on this machine. Native closed-policy replay is the useful
first integration; widening its catalog requires real evidence and new tests.

# Receipt-backed boost verification

## Frozen contract

The missing producer is an explicitly opted-in, bounded boost/omission trial,
not a new actuator or a relaxation of admission. The broker offers an existing
single BoostProcess only after Continuity admission. Root authority, identity,
normal executor safety and all experiment gates remain mandatory. Recovery,
foreground, launch, coalition, active lease and sensitive contexts are excluded.
The existing cooperative compositor carve-out is not widened.

Ownership: MicroCanary owns a separate runtime-only BoostTrial. One pair, 1%
sampling, random arm order, three-cycle raw utility windows, 240-cycle deadline.
The two arms require the exact target/start identity, action, foreground,
workload, capability/session/thermal authority and load stratum. No prefix joins.
Only CompositorPriority, InteractiveFocus and CausalInference reasons may be
offered; swap-driven DisplayPipeline and pressure/recovery actions are excluded.
Correctness amendment from the undo audit: the current trial catalog is
`boost:nice-only`. Task-policy resets restore defaults, not the original Mach
state, so those executions cannot establish a washed-out counterfactual. Before
sampling, task-policy must be unavailable or refused by the existing SIP path;
after execution, the effect set must be exactly one Nice effect with its prior.
Other boosts are unchanged and grant this experiment no evidence. WindowServer's
existing SIP/nice route is covered without special process or chip authority.
Load strata are compared at assignment, not used to reject the treatment's own
measured effect inside its window. Activity/authority boundaries still censor.
The complement waits for the first measurement and all treatment undo receipts.
Normal actions always win: an interfering action censors, never gets suppressed
to preserve an experiment. No extra sensor polling or worker is introduced.

The broker tags the original execution event, never invents an Applied receipt.
An omission emits a correlated Blocked receipt. Measurements come from existing
medallion windows. Every recorded effect must have its own successful undo;
NoOp, missing receipt, partial rollback, invalid identity, missed horizon,
pause/wake/session change, interference and deadline censor the whole trial.
Receipt loss cannot become a zero utility. Counters and the conservative
sequential estimator are descriptive only; no Gold, Markov, AIS, RSI or model
authority is promoted. Direct UX/energy benefit remains a separate claim.

The boost setting defaults off, persists additively beside canary intent and
also requires the existing global canary switch. Existing opt-ins do not enable
this new family. A deploy does not change production intent. No open experiment
or target identity is persisted. Bounds: one trial, two arms, seven effects,
64 estimator groups/256 replay IDs, no unbounded history. Existing canary pairs
and this trial share the global exposure cap of two.

## Acceptance matrix

- Disabled/legacy intent is observational; explicit off survives restart.
- Broker denial, dry-run, multi-action batch and Continuity rejection cannot offer.
- Fresh safe background/compositor opportunity may be randomly applied/omitted;
  foreground, recovery, media, stale privacy, launch, thermal, pressure, lease,
  coalition and stale PID cannot. No protected action becomes eligible.
- Same scope pairs, changed target/policy/context never pairs; changing normal
  cycle revision alone does not cancel. Wake/session/capability changes do.
- No-op/failed/partial effects censor; all undo receipts must match the actual
  parent DecisionId and expected effect, and the ledger must be clear.
- Arm windows never overlap; receipt delay does not change measurement horizon;
  missed samples/deadlines, overflow, unrelated actuation and repeated boosts
  censor without blocking normal execution. Restart abandons runtime trials.
- Both randomized orders reach the estimator with real receipt-backed samples;
  negative utility is retained, no simulated outcome receives authority.
- Status distinguishes opt-in, safety block, measurement, undo wait, complement
  wait, completed and censored. Dashboard does not imply direct UX proof.

## Verification

Focused coordinator, catalogue, broker, medallion and persistence tests; daemon
and CLI wiring tests; one affected-crate/binary pass, architectural mediator
guards, formatting/diff checks. Production enabling and deployment are separate
explicit operations. Live benefit requires eligible measured trials, not just
passing unit tests or incremented execution counters.

After deployment, explicit operator commands are `apollo-optimizerctl canary on`
and `apollo-optimizerctl boost-canary on` (privileged socket authorization applies).
`boost-canary off` cancels the new trial; `canary off` overrides both producers.
There is no boost burst override. Censoring invalidates inferential claims for
that diagnostic run; completed/measured trials remain distinguishable from a
statistically supportable benefit. A restart starts a fresh runtime diagnostic,
never resurrects an unfinished target or changes stored consent.

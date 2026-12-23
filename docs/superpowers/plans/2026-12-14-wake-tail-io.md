# Wake tail I/O

**Goal:** Test whether taking dashboard publication and noncritical writes out
of the control loop improves physical wake responsiveness on the M4.

**Contract:** Default is the unchanged inline control. When explicitly started
with `APOLLO_TRIAL_OFF_CYCLE_IO=1`, use two utility workers: one for status,
one for best-effort metrics/profile writes. Coalesce status notifications and
replace one pending snapshot per file; the main loop never waits for either
worker. Keep status protocol, write permissions, metrics cadence and durable
WAL, undo and recently-applied state unchanged. In the trial, use the live
cycle for the profile cadence and respect the Continuity persistence budget.
Revoke pending writes at sleep or on loss of continuity; an in-flight
filesystem operation cannot be interrupted. Neither worker gates actuation.
GPU scheduler accounting and process-lineage cache are follow-up candidates,
kept out of the wake crossover to preserve attribution.

- [x] Red wiring test; add bounded workers and connect the three call sites.
- [x] Test mailbox coalescing while the consumer is busy, independent lanes,
  contention and invalidated persistence permits. Verify
  default control, debug/E2E mode, and neither lane participates in rollback.
- [x] Run affected daemon tests via the hardware profile and check format/diff.
- [ ] On the M4, run repeated balanced A/B pauses with the same binary,
  workload, dashboard and protected policy. Record daemon-native first cycle
  and independent AppKit draw latency. Reject absent/multiple wake receipts,
  power-state mismatch, regressions in protection or tail p95, and results
  that improve only Apollo's internal stopwatch. Keep the trial opt-in until
  evidence supports promotion. Do not infer pre-notification display timing
  from the AppKit probe.

## M4 measurement

Build the AppKit probe with `xcrun swiftc -O scripts/analysis/FluidityProbe.swift
-o "$PROBE"`. Run `python3 scripts/analysis/wake_tail_trial.py --probe "$PROBE"
--arm inline` with the trial variable unset, or `--arm off-cycle` with the
variable set in the approved launchd environment. The collector is read-only
and rejects mismatched arm, epoch, receipt, binary or changed failure counters.
The local operator puts the Mac to sleep once after the probe window appears
and wakes it the same way each time. Check the power log to exclude dark wakes.
Keep the display, workload, protection profile and active status subscriber
fixed across trials; status CLI polling alone is not a push subscriber.
Pair the same binary SHA-256 and compare both AppKit metrics and daemon
receipt latency. Do not equate draw callbacks with photons on the display.

## After the wake crossover

1. GPU: keep submission CPU time as a distinct cost; attach terminal result,
   backend time, wall time and timeout to the issued request identity. Late
   or duplicate receipts cannot clear a newer request. Compare wait, failed
   results, GPU use under media, and user latency without changing authority.
2. Process lineage: use a census generation plus scope/policy revision, and
   invalidate on exec as well as PID/birth change. Cache only classification
   from that census; fresh identity and protection checks remain mandatory
   at execution. Compare native lookups and lineage time under an unchanged
   census and under heavy process churn.

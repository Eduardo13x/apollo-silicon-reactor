# Production Effect Coverage Implementation Plan

Goal: deploy the existing bounded boost experiment and evaluate all existing
actuator families, including scheduler, storage, memory and kernel policies.
No new privileged actuator, private API, kext or weakened gate is introduced.

## Frozen Contract

- Reuse DecisionLedger's measured outcomes for all 20 ActuatorFamily variants.
  Report a deduplicated retained cohort, not new lifetime counters or causal
  proof. Unknown families, absent data, failed/no-op receipts and stale/mismatched
  windows cannot become measured improvements. Imported/simulated data remain
  separate. Child restorations remain recovery, not a second treatment success.
- Use the existing finite context/outcome validation. Separate applied receipts,
  complete observed windows, positive/negative/neutral utility, unmeasured/censored
  results, and observational attribution. Paired evidence remains separate.
- Publish at most once per 10 cycles after attribution, with cycle/epoch stamp.
  Use bounded existing ledger retention and ordered deduplication; O(N log N),
  no pairwise joins, no new history, sensor poll, worker or persistence schema.
- Correct sysctl objectives in both root-action and receipt paths: network keys
  target network health; VM compression targets pressure; vnode/GPU memory limits
  target balanced utility; file limits target availability; low-priority I/O
  throttle policy targets responsiveness. Existing typed cognitive objectives
  and horizons retain precedence. Thread QoS demotion and Spotlight/quarantine
  variants must retain their own semantics rather than family-wide defaults.
- Add read-only `verify-effects` CLI and concise retained-cohort dashboard row.
  Preserve all old metrics and learning state. No automatic AIS/RSI promotion.
- Production remains macOS cooperation through current public/syscall surfaces,
  not kernel patching or artificial GPU/ANE utilization. REA is investigation
  tooling, not proof that a kernel mutation improved the machine.

## Tasks And Acceptance

1. Write failing tests: VM/network/I/O/cache/file/GPU-limit objectives; all allowed
   sysctl keys; native vs receipt semantics; recovery retains its objective.
2. Implement shared sysctl classification and integrate both measurement paths.
3. Implement retained-family snapshot using actual receipt/outcome joins. Tests:
   duplicated archives, delayed outcomes, positive/negative/zero, imported state,
   invalid/late horizons, blocked/no-op/failed, all families, empty/legacy data.
4. Wire bounded publish after attribution, CLI and dashboard. Verify source hop
   and serde compatibility; do not claim late/missing data as successful work.
5. One integrated gate: focused Rust/Python tests, fmt/diff, official release
   build/test/deploy gate, manifest/hash and live launchd/metrics verification.
   Preserve the current dirty tree. Do not commit/push without a request.

## Kernel Execution Task (Explicit User Goal Extension)

Bound the serial sysctl worker to one waiting request, use nonblocking admission,
and attach a 500ms monotonic expiry. Expired queued work must perform no syscall;
expiry during precondition read must prevent the following write. A write already
in the kernel cannot be interrupted: retain existing exact readback and late
compensation, never abandon an owned mutation. Delete the unreachable unpaired
WriteI32 request instead of adding another raw mutation path.

Optimize repeated task QoS requests using actual TASK_OVERRIDE_QOS_POLICY readback
on the already-authorized port, not a stale PID cache. Equal policy is a successful
no-op; unreadable policy falls back to the existing write behavior. Both retained
port and ordinary task-port paths share this check. No process gains permission
or bypasses existing SIP, identity, Continuity or lease rollback. Verify encoded
ABI against local SDK and XNU; use a self-process native probe, not injection into
WindowServer. No ANE/GPU affinity claim or private scheduler patch.

Probe-driven refinement: native self-task median get/set costs were 726.5/744.2
ns, too close to justify read-before-write on every new policy. A bounded 4096
entry hint map only selects repeat requests for fresh readback. Misses/different
requests retain one write, hits never skip on cached data alone. Invalidating a
PID clears its hint; exhaustion forgets hints, never authority. The C probe is a
syscall-cost microbenchmark, not user-fluidity or net-energy evidence.

Acceptance: full queue rejects immediately; pre/read-time expiry makes zero
writes; in-flight late mutation still compensates; equal QoS skips exactly one
kernel write; different/unavailable readback retains normal behavior; test native
policy round-trip on a disposable self process and run the deployment gate once
after all source edits. Sources: Apple XNU osfmk/mach/task_policy.h and
osfmk/kern/task_policy.c (TASK_OVERRIDE_QOS_POLICY, get_default semantics).

## Research

REA: https://github.com/morluto/rea (local binary/runtime inspection, optional
native providers; unnecessary to decompile macOS to fix visible source wiring).
Anytime-valid monitoring: https://arxiv.org/abs/2302.10108 .
Controlled experiment practice: https://www.microsoft.com/en-us/research/publication/online-experimentation-at-microsoft/ .
These inform evidence separation; they do not turn pre/post observations into
randomized controls or authorize survival-action holdouts.

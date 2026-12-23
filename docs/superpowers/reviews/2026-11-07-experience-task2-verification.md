# Experience Dynamics Task 2: Local Verification

## Scope

This is Task 2 of the six-task Experience Dynamics plan, not completion of the
whole objective. No commit, push, release build, restart or deployment was made.
The shared pre-existing dirty tree was preserved.

The existing TelemetryMedallion owns the typed bounded registry and multi-scale
normality memory. WorldModel receives its optional snapshot through the existing
trusted view; UnifiedState accepts only a fresh optional projection. Invalid
experience never makes an otherwise valid Core state unavailable. Native
perception is still a slow proxy, not universal input-to-presentation telemetry.

## Bounds And Semantics

- Registry: 64 typed versioned signals; frame: 32 unique values.
- Memory: 64 contexts, 1024 cells, 128 source streams; indexed deterministic LRU.
- EMA/absolute-deviation scales: 250 ms, 5 s, 120 s. These are not p95 estimates.
- Aggregation interval and clock error qualify each scale independently.
- Eight fresh local samples support a deviation. History after a lifecycle or
  source restart is a descriptive prior, not actuator authority or Gold.
- Scope invalidation uses a generation index; it does not scan retained cells.
- Checkpoint payload <=1 MiB, envelope <=2 MiB. Contexts and identity tuples are
  compacted; inner collections are bounded during decoding.
- Unknown/future bounded envelopes are retained in quarantine. Malformed or
  oversized optional envelopes become a bounded invalid marker without aborting
  unrelated medallion deserialization. No claim is made to preserve oversized
  original bytes beyond the subsystem's size limit.
- All current action, safety, Continuity, privacy, Gold and AIS gates are unchanged.

## One Independent Review

Terra performed one read-only review without Cargo or source edits. Its findings
were handled in one batched fix pass:

1. Malformed optional envelope aborted unrelated persistence: reproduced RED,
   now isolated by a consuming bounded tolerant decoder.
2. Source epoch reused live support: reproduced RED, now revalidates the prior;
   old-source cells do not reappear through a partially updated context.
3. Coarse observation refreshed stale fast support: reproduced RED, now each
   scale retains and validates its own observation time and expiry.
4. Newest signal relabeled a mixed-revision snapshot: reproduced RED, now the
   oldest contributing identity bounds snapshot freshness conservatively.
5. Capacity eviction destroyed a cell about to update: reproduced RED, now the
   incoming frame's existing cells are protected during victim selection.
6. Delayed native close claimed exactly 8 s: reproduced RED, now reports actual
   elapsed aggregation duration. An overlong span is not admitted as fast data.
7. Scope reset hid all-cell work from operation counts: replaced with O(1)
   generation invalidation and an operation/scaling regression test.

Ruling: process/thermal changes still invalidate consumption of old snapshots,
but ordinary process churn does not erase observational normality. This memory
does not grant RLCD or actuation authority. Requiring eight equal process
revisions would suppress normality learning. Finer comparable regime context
and causal interpretation remain Tasks 3-5, not authority inferred here.

## Verification Evidence

Commands use the repository hardware profile, build lock and one Cargo lane.
Affected tests used `scripts/run-test-executable.sh` as the Darwin runner.

```text
cargo test -j1 -p apollo-engine --tests
81 summaries: 4489 passed; 0 failed; 2 ignored

cargo test -j1 --bin apollo-optimizerd --features adaptive-multicore -- --skip daemon_e2e
test result: ok. 526 passed; 0 failed; 0 ignored

cargo check -j1 --bin apollo-optimizerd --features adaptive-multicore
Finished dev profile successfully

cargo fmt --all -- --check
git diff --check
both exit 0
```

The affected engine run includes 26 Experience Dynamics contracts. Daemon tests
exercise the actual native adapter -> medallion -> WorldModel route, not only a
synthetic ExperienceFrame.

Supplementary debug-build scaling run, including repeated session changes:

```text
events width examined updated elapsed_us
32     1     32       32      1077
256    1     256      256     1969
2048   1     2048     2048    12559
32     8     256      256     1795
256    8     2048     2048    11641
2048   8     16384    16384   58847
32     32    1024     1024    4186
256    32    15360    8192    43256
2048   32    130048   65536   352032
```

Operation counts include input validation and indexed victim searches. They
remain bounded by three examined cells per input value in this matrix. This
does not prove the entire daemon subquadratic, nor establish production p95,
energy savings, or causally improved user experience. Elapsed times are one
local debug run, not latency guarantees.

Full logs: `/tmp/apollo-experience-task2-engine-all.log` and
`/tmp/apollo-experience-task2-daemon-all.log`.

## Remaining Gates

Tasks 3-6 still cover individual source timing/clock alignment, measured chains,
Core bottleneck interpretation and net-benefit/cancelable prewarm, attributable
stable policies/RSI, dashboard, integrated release verification and approved live
observation. In particular, periodic checkpoint construction cost must be profiled
with the existing persistence pipeline; local ingestion timings do not prove that
checkpoint JSON work is outside every control-loop path. No production benefit or
AIS increase is claimed by this task.

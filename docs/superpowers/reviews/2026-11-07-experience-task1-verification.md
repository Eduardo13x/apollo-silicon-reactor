# Experience Dynamics Task 1 Verification

## Implemented Foundation

- Native proxy windows split at foreground/clock/scope changes and discard
  invalid numbers; real responsive zero remains an observation.
- A bounded receipt-context history replaces the daemon's immutable default
  contention join. Current context is attached once, never to restored history.
- Individual events, report aggregates and proxy windows stay distinct. Current
  browser report sums are retained but excluded from individual-latency analysis.
- Indexed cohorts separate source, producer, surface, mode/modality, foreground,
  surface context, pressure and thermal bands. At most 128 inputs, 64 cohorts,
  16 selected families and eight retained contenders per context are analyzed.
- Top-process omissions remain unknown, not absent controls. Unknown thread
  counts no longer fabricate two-thread actionability. Analysis never grants
  causality, Gold, action authority or an optimization reward.
- Replay indexes have separate producer/stream limits. Old payloads remain
  readable without inventing complete context or new source coverage.

## Independent Review

One read-only Terra review, no edits or Cargo. Six findings were reproduced and
fixed in one pass: short between-cycle sleep/wake, surface pooling, hidden top-K
omissions, partial-expiry cache invalidation, paused metric publication and silent
missing-context loss. A monotonic invalidation revision guards cached support;
one publisher clears stale fields before publishing current coverage.

## Verification

Commands used one Cargo lane with the hardware profile and macOS test runner.

- `cargo test -p apollo-engine`: 4,467 passed across 81 summaries; 12 ignored.
- Daemon binary tests excluding E2E: 525 passed, zero failed.
- Perception-focused batch: 126 passed.
- Production-source context/wake/pause wiring: 3 passed.
- Metrics cache invalidation test: passed.
- Additional capacity/old-payload tests: full 11 history tests passed.
- Adaptive-multicore daemon check: passed, no warnings.
- Formatting and whitespace checks: passed.

Raw full test logs: `/tmp/apollo-experience-task1-engine-all.log` and
`/tmp/apollo-experience-task1-daemon-all.log`. Focused logs are under
`/tmp/apollo-experience-task1-green.log`.

## Still Unproven

This is Task 1, not completion of the six-part goal. Multi-scale personal memory,
expandable registry, improved direct producers, traced bottleneck chains,
cost-aware prewarm, stable verified policy evolution and final integrated/live
acceptance are still required. No release rebuild or deployment of Task 1 was
performed by this worker. No real performance benefit, consciousness, universal
kernel visibility or whole-daemon asymptotic guarantee is claimed.

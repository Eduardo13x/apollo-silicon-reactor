# RLCD Scope Diagnostics Verification

## Change

Retained RLCD evidence can fail applicability legitimately, but the old generic
scope terminal did not name the boundary. New fixed-size diagnostics distinguish
generation, daemon epoch, capabilities, session, workload, processes, thermal,
pause, sleep and future-revision differences. Concurrent differences are kept.

Lookup terminals remain compatible. `RlcdLookupStatus` schema 2 carries a nested
scope breakdown; old payloads keep their historical count without fabricated
detail. Learning-handoff rejection has a separate session-local breakdown,
published after learning through `RuntimeMetrics`. The dashboard distinguishes
both paths and shows unavailable detail explicitly.

Authority, age limits, learning admission, persistent learning and all actuator
gates are unchanged. Diagnostics do not grant Gold or make stale history valid.
No sensor reads, disk I/O, new worker, dynamic collection or unbounded traversal
was added to the decision path.

## Evidence

- RED: changed epoch/session produced no detailed runtime diagnostic.
- RED: dashboard did not render scope and ingestion detail.
- GREEN: fresh eligible evidence affected a subsequent compatible nomination
  after an ordinary revision advance; foreign/duplicate handoffs did not mutate
  persistent learning. Every existing scope boundary and age limit stayed closed.
- Independent read-only review found saturated counters could truncate fields.
  Reproduced RED, fixed using existing bounded formatting; final client suite
  asserts complete fields and unique bounded labels at maximum counters.
- Engine: 4,446 passed, 0 failed, 12 ignored across 80 summaries including docs.
- Client: 128 passed, 0 failed.
- Adaptive-multicore daemon `cargo check`: passed.
- `cargo fmt --all -- --check` and `git diff --check`: passed.

Full output: `/tmp/apollo-rlcd-scope-engine-tests.log` and
`/tmp/apollo-rlcd-scope-client-tests.log` (temporary local verification logs).

## Remaining

No release rebuild or deployment was performed. Installed daemon SHA-256 stayed
`c673ff89c8918c2ec48dc03627011ea04ada255b5bb707ef5409135cb53250be`.
The exact live scope distribution is still unknown: current production does not
publish the new detail, and private checkpoint reads require authentication.
The new source must pass the release/install gate before live confirmation.
This is not proof of a production learning repair or user-visible causal benefit.

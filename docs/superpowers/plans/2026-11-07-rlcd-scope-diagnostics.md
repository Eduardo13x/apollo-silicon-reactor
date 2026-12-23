# RLCD Scope Diagnostics

## Frozen Contract

The live runtime retains four RLCD records (one mature), but no lookup is
applicable. Family and scope mismatches are observable; the scope dimension is
not. Direct checkpoint access is unavailable to this session. Do not infer that
an identity mismatch is a bug or authorize old evidence to hide the rejection.

- Classify all differing generation/world authority dimensions without exposing
  raw identities, process names, content or paths.
- Preserve the existing lookup terminal and freshness/authority comparisons.
- Carry bounded, saturating, session-local detail through runtime metrics and
  the dashboard. Old payloads remain readable; unavailable detail is explicit.
- Diagnose learning handoff identity rejections separately from lookup rejection.
- No new sensor, worker, I/O, persisted learning schema or actuator on this path.
- No reset, new Gold, authority increase, relaxed gates, commit or deploy.

## Acceptance Matrix

1. Each generation, epoch, capability, session, workload, process, thermal,
   kill-switch and sleep mismatch is named; concurrent differences remain visible.
2. Future/old revisions remain age rejections, not scope rejections. Ordinary
   revision advancement and same-scope restored evidence remain applicable.
3. Fresh eligible outcomes affect a subsequent compatible nomination; foreign
   and duplicate outcomes cannot mutate retained learning.
4. Runtime lookup and ingestion counters reach JSON/dashboard without new I/O;
   counters saturate, legacy payloads default safely, and row labels stay unique.
5. Focused red/green, affected engine/client tests, daemon check, format and diff
   checks in one Cargo lane; one read-only adversarial review.

## Deferred

Actual mismatch distribution needs this instrumentation installed and observed.
Do not claim a live learning repair or causal speedup from local tests. A full
release build/deploy remains a separate integration gate.

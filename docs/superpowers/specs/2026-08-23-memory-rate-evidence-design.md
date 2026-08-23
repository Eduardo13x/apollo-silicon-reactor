# Memory Rate Evidence And Capability-Routed Relief — Design

**Date:** 2026-08-23
**Status:** Draft — pending operator approval
**Scope:** Apple Silicon; RAM-, chip- and macOS-version-agnostic
**Supersedes nothing.** Completes the migration started by
`2026-08-21-apple-silicon-memory-regime-design.md`.

## Problem Statement

On an M4 / 16 GiB / macOS 26 host under heavy RAM demand (Android emulator,
parallel compilation) the user observes microstuttering. Apollo does not react:
across 4665 cycles it applied zero purges, zero throttles, zero freezes and
zero paging hints, while reporting `fluidity_score = 0.995`.

Five independent findings, each verified mechanically, explain this. They share
one root cause.

### Root cause

**Apollo's memory model measures the level of the pool. Microstutter is a
property of the rate of the work.**

macOS on a fast-SSD Apple Silicon host absorbs memory demand into the
*compressor*, not into swap. `vm.swapusage total = 0` on this host. The
stutter is the latency of synchronous decompression on the faulting thread —
a rate. Every escalation path in Apollo is denominated in a level, and every
level is denominated in swap.

### The five findings

**F1 — The adaptive threshold floor equals its base.**
`overflow_guard.rs:30-35` defines `BASE_BG_PRESSURE = 0.65` and
`BG_PRESSURE_FLOOR = 0.65` (likewise 0.73 and 0.78 for the other two bands).
`thresholds()` computes `(BASE + offset).max(FLOOR)`, and
`compute_dynamic_offset_uncached` emits only non-positive terms. Every
tightening — the decay term, the Build `-0.08`, the PID D-term — is discarded.
Verified: with `applied_offset = -0.1500`, `bg_pressure = 0.6500`.
The live daemon reports `overflow_threshold_offset_pp = -11` while the
threshold in use has never moved.

**F2 — `query_ram_gb()` divides by 1e9.**
`overflow_guard.rs:175`. `hw.memsize` is a power of two, so every Apple
Silicon capacity lands one bucket too high: 8 GiB reads as 8.59 (loses its
`-0.03`), 16 GiB reads as 17.18 (gains a `+0.05` meant for larger machines).
The two capacities that most need earlier action are the two that lose it.

**F3 — The surgical relief actuator is dead on this OS.**
`RootAction::SetMemorystatus` is implemented solely as a write to
`kern.memorystatus_vm_pressure_send` (`execute_actions.rs:1554`). That OID
does not exist on macOS 26. `platform.rs:216` probes it, so
`can_memory_pressure_send = false` and `daemon_paging_hints.rs:59` returns
empty on every cycle at every pressure. Meanwhile `jetsam_control` already
wraps `memorystatus_control()`, which *does* work as root on macOS 26, and is
used elsewhere in the daemon — but not on this path.

**F4 — Relief gates are denominated in swap on a host that does not swap.**
Purge requires `swap_used >= max(1.5 GiB, total/2)`; warn-limits require
`swap_used > 256 MiB`; page-reclaim gates at pressure 0.55. And
`compressor_pressure` cannot rescue them: evaluating the real formula
(`collector.rs:683-701`) at 9 GiB compressed with a nearly empty page cache
yields **0.272**, below every gate. Because `raw <= blend_fraction * 0.85` and
relief is subtracted, reaching 0.55 would require the compressor to hold >64%
of RAM with zero free, inactive, purgeable or speculative pages. Unreachable.

**F5 — Apollo cannot observe the stutter.**
`fluidity.rs:253-265` computes `1 - f(WindowServer CPU%, GPU load, launch)`.
No frame-delivery term, no VM-stall term. The one rate signal that *is*
computed, `refault_delta_per_sec`, is consumed only by `adaptive_overhead.rs`
and `adaptive_stutter.rs` — both of which govern how much work **Apollo
itself** performs. No relief actuator reads it.

### Why the existing regime model does not already solve this

`MemoryRegimeDetector::update` (`memory_regime.rs:358`) *does* admit a rate
term: `compression_net >= compression_flow_fraction_per_second` contributes to
`adverse_flow`. But `adverse_flow` alone can only reach `Building`.

- `Contended` requires `pressure >= 0.65 && adverse_flow`.
- `Crisis` requires `pressure >= 0.82 && strong_flow`, or an exhausted swap
  envelope — and `strong_flow` is defined purely as swap growth or swapouts,
  deliberately excluding compression.
- `normalized_score = 0.65*pressure + 0.20*flow_score + 0.15*swap_fraction`,
  where `flow_score` is swap growth only.

So the regime is **structurally capped at `Building`** under compressor
thrash on a host that does not swap — which is precisely the microstutter
condition. The rate dimension exists but is admitted only to the weakest
state.

## Design Principle

Memory evidence is **two-dimensional and symmetric**. Level and rate are
independent escalation paths; either may establish a regime, and each
corroborates the other. Neither is privileged.

```text
                 level evidence                rate evidence
        (how much RAM is committed)     (how much VM work per second
                                          sits on the critical path)
                     |                              |
        pressure, swap_fraction_of_ram   refault/compression/swapout
                     |                    normalized by measured
                     |                    host VM throughput
                     +--------------+---------------+
                                    |
                          MemoryRegimeDetector
                        (escalates on either axis)
                                    |
                     +--------------+---------------+
                     |                              |
             MemoryReliefLever              fluidity stutter term
        (capability-routed actuation)     (observability of the harm)
```

## Non-Negotiable Contract

Inherited unchanged from the 2026-08-21 spec, and extended:

- No new kernel polls, subprocesses, threads, timers, sleeps, file writes or
  lock acquisitions on the daemon cycle path. The rate half is derived from
  `host_statistics64` fields the collector **already reads**.
- No new entitlement, privilege or allowlist entry. F3 is repaired by routing
  to an API the daemon already holds, never by acquiring a new one.
- All existing hard safety gates remain authoritative. `safety.rs` remains
  complete mediation. The hard-coded Brave/Chromium protection is untouched.
- No relaxed threshold may expand the set of processes eligible for freezing,
  throttling, jetsam changes or purge. Repairing F1/F2 makes Apollo act
  *sooner*, never on *more* processes.
- Every new persisted field uses `#[serde(default)]`. No migration destroys
  learned state.
- `Unknown` fails closed to no escalation.

## Component Design

### C1 — Rate normalizer

`NormalizedMemoryState` already carries `compression_fraction_per_second`,
`reclaim_fraction_per_second` and `swapout_fraction_per_second`, all
RAM-relative. RAM is the wrong denominator for a latency signal: a
decompression costs CPU time on the faulting thread regardless of how much RAM
the host has.

Add a **capability-derived** denominator: `MemoryCapabilities` gains an
observed `vm_fault_throughput_bytes_per_second`, and the state gains

- `refault_fraction_per_second` — `(pageins + swapins + decompressions)`
  derivative, converted with the observed page size;
- `vm_work_saturation` in `[0, 1]` — refault bytes/sec over the host's
  measured fault throughput.

The denominator is measured, not a chip constant, so new silicon works without
code changes. Until enough samples exist it is `None`, and `vm_work_saturation`
is `Unknown` — fail-closed, per the inherited contract.

### C2 — Symmetric escalation

`MemoryRegimePolicy` gains rate-side thresholds mirroring the level-side ones
(`contended_vm_saturation`, `crisis_vm_saturation`), plus their own dwell.
`update()` computes a level target and a rate target independently and takes
the **stronger** of the two. `strong_flow` stops meaning "swap only" and
becomes "swap growth, swapouts, **or** sustained VM-work saturation".

`normalized_score` gains a rate term and is re-weighted so that neither axis
can be starved by the other.

### C3 — Consumers read evidence, not bytes

Every remaining relief gate stops reading `swap_used_bytes` against a byte
constant and reads `MemoryRegimeEvidence` instead. The swap floor keeps its
meaning where swap exists — it becomes one term of the evidence, not the
precondition for looking at any of it.

Scope confirmed by inventory: maintenance purge, warn-limits, page-reclaim,
memory-budget. (Governor and survival were already migrated on 2026-08-21.)

### C4 — Capability-routed relief

Introduce one `MemoryReliefLever` chokepoint that selects the best mechanism
the host actually offers:

| Mechanism | Probe | Status on macOS 26 |
|---|---|---|
| `kern.memorystatus_vm_pressure_send` | sysctl exists | absent |
| `memorystatus_control` memlimit | root | available |
| `memorystatus_control` priority | root | available |
| per-PID purgeable-region purge | `task_for_pid` | available |

`RootAction::SetMemorystatus` routes through it. The action becomes
`Applied` only on confirmed effect, per the existing sysctl-receipt rule. If
no mechanism is available the action is `Blocked` with a named reason — never
silently dropped at the producer.

This is what makes the fix survive the next macOS release: the daemon degrades
by mechanism, not by feature.

### C5 — Stutter observability

`fluidity` gains a term reflecting genuine stutter rather than compositor CPU.
Source selection is deferred to the signal inventory now in flight; the
requirement is that the term be derived from signals already reachable by a
root daemon **without new entitlements**, and that it be additive and bounded
so an unavailable source degrades to today's behaviour.

## Acceptance Matrix

| Dimension | Required scenarios |
|---|---|
| Thresholds | negative offset applies; floor still bounds at `BASE-0.15`; positive offset unchanged |
| RAM buckets | 8/16/24/32 GiB exact byte counts land in their intended bucket |
| Rate evidence | zero, steady, burst, burst-then-flat; 4/16/64 KiB pages; unavailable denominator |
| Escalation | rate alone reaches Contended and Crisis; level alone still does; neither starves the other |
| Fail-closed | `Unknown`, stale sample, invalid page size, missing denominator → no escalation |
| Consumers | each migrated gate fires on compressor-only evidence and on swap evidence |
| Routing | each mechanism present/absent; none available → named block, not silence |
| Safety | protected set unchanged; Brave/Chromium untouched; no new privilege |
| Regression | no measurable daemon cycle p95 increase; no new allocation on the cycle path |
| Calibration | thresholds justified by a captured episode, not chosen a priori |

## Deferred Scope

- Intel Mac support.
- New memory actuators beyond routing to APIs the daemon already holds.
- Broadening the process-eligibility set.
- Chip-specific constants.

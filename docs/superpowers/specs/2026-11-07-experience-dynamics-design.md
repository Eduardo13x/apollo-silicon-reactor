# Expandable Experience Dynamics

## Goal And Meaning

Extend Apollo's existing typed Core to learn temporal chains of system/user
experience, locate bottlenecks, anticipate useful preparation and retain policies
that demonstrate stable benefit. Interpret "sentient-like" as operational context
awareness, memory, prediction, uncertainty and correction, not consciousness.
The complete goal covers all six requested capabilities, not just observability.

## Architecture Choice

Extend existing perceptual adapters, WorldStateSnapshot, Core, Markov, Ledger,
World Model and verified-pair learning. Do not add a competing decision engine.

`Capabilities/events -> typed measured observations -> capture-time context ->`
`bounded multi-scale experience -> bottleneck hypotheses -> existing Core ->`
`existing gated actions/prewarm -> measured outcomes -> verified policy memory`

ExperienceDynamics is owned and persisted by the existing TelemetryMedallion;
its revisioned advisory view flows through TrustedTelemetryView/WorldModel.
LocalConsolidator/LearningHierarchy remain the durable verified-policy owners.

Continuous high-frequency global polling is rejected: it can create the very
stutter being measured. A larger unconstrained neural model is not a substitute
for observation coverage. Use sparse typed events, bounded indexed histories,
adaptively sampled public OS probes and explicit missing-data states instead.

## Evidence And Privacy

- Keep direct instrumented duration, correlated duration, proxy and aggregate
  windows distinct. A summed browser report is not one interaction latency.
- Receipt-time context is an association, not proof of execution-time cause.
  Delayed reports without a valid clock bound cannot acquire precise attribution.
- Native whole-system input-to-display timing is not universally observable via
  the existing public interfaces. Publish that coverage gap, never healthy zeros.
- Use numeric aggregates, opaque local context keys and bounded typed classes.
  No titles, URLs, text, images, audio or reusable PIDs in experience memory.
- Kernel observations remain behind platform adapters; no SIP bypass, kext or
  private API writing. Existing permissions and process protections remain.

## Required Components

1. **Trustworthy contextual perception.** Capture the available machine context
   when each observation enters, retain its scope and precision, split foreground
   windows on context/clock boundaries, and compare only equivalent cohorts.
2. **Versioned expandable signal registry.** Stable numeric signal ids with unit,
   precision, freshness, source capability and schema. Unknown versions remain
   unavailable. Core features use sparse availability masks, not synthetic zeros.
3. **Multi-scale experience memory.** Fast event tails, seconds-scale load and
   minutes-scale habits. Contextual robust distributions, uncertainty, drift and
   surprise; bounded storage and incremental updates, no all-to-all comparisons.
4. **Bottleneck chains.** Trace only known event/parent links. Distinguish network,
   I/O, decode, main-thread work, scheduler wait, GPU/presentation and audio
   deadlines when measured. Untested dependencies remain hypotheses.
5. **Personal normality and proactive preparation.** Compare matching activities,
   not every CPU percentage against a universal threshold. Markov/prewarm uses
   predicted saved latency minus RAM, energy and interference cost; cancellation
   is part of the same lifecycle and uses existing identity/TTL/rollback gates.
6. **Stable verified policy memory.** No-action remains a candidate. Observations
   and simulations do not mint Gold. Durable influence requires attributable
   local measured pairs; preserve negative results, decay, change detection and
   invalidation across hardware/session/capability/app changes.

## Complexity And Resource Contract

Bound histories, registry cardinality, cohorts, fanout and query results explicitly.
For event count N, at most K selected families and at most C retained cohorts,
target O(N log N + K*N) analysis with fixed K/C, O(log C) indexed updates and
O(N) retained numeric state. Never claim the whole daemon is subquadratic merely
because one helper is. Count operations and benchmark event-size scaling.

Optional work obeys Continuity/ValueScheduler and latest-wins cancellation.
Reduce Apollo's own work first under pressure. New measurements must include
their own observation cost; no accelerator activity or AIS target is a reward.

## Current First-Task Contract

The current daemon assigns one immutable default ContentionSnapshot to every
perceptual association. The native observer may average multiple foregrounds
and label the result with the last one. The association function claims strata
in its comment but does not partition its input. Correct these before teaching
new multi-scale policies from that data.

- Capture receipt-context once, retain at most 128 joined observations, expire
  after 15 minutes, clear on session/capability/pause/sleep boundaries, and never
  retroactively attach current context to restored history.
- Keep at most 16 selected contender families per cohort and at most 64 cohorts
  per analysis. Report analysis truncation explicitly; no unbounded family scan.
- Cohorts separate source, producer, modality/mode, foreground, surface context,
  memory-pressure band and thermal regime. With/without evidence must share them.
- A native context or backwards-clock change resets its unfinished proxy window;
  invalid numeric samples never enter its average. Preserve valid zero readings.
- Receipt-side granularity distinguishes individual events, aggregate reports and
  proxy windows. Report sums do not enter individual-latency comparisons. Missing
  thread counts do not become fabricated multi-thread eligibility.
- No new action, Gold, relaxed threshold or claimed user benefit in this task.

## Completion Evidence For Full Goal

Require contract/lifecycle/privacy tests; real source coverage tests; reproducible
latency and hitches traces; multi-scale drift/replay tests; indexed scaling and
allocation/RSS measurements; prewarm usefulness and cancellation outcomes;
control/treatment comparisons including Apollo overhead; authority/rollback
regressions; and live stable behavior across meaningful workload windows.
Missing evidence means unfinished, not successful by default. Physical M1/M4
coverage must be distinguished from simulated configurations.

# Experience Integration Audit

Two read-only audits, no agent edits or Cargo runs. Findings require integration
tests before being treated as repaired. Existing dirty work remains intact.

## Core And Preparation

- `daemon_markov_tick::apply_pending_prewarm` returns events/admission but does
  not create the production `MarkovPrewarmLease`; `last_markov_prethaw` therefore
  cannot drive current prewarm settling/calibration/early cancellation. Effects
  still have EffectLedger ownership/TTL; cleanup is not wholly absent.
- Main encodes `temporal_causal` solely from OOM risk; missing OOM can make the
  prewarm context unavailable despite a valid Markov prediction. Calm current
  load is not the same thing as absent imminent switching demand.
- Perceptual source precision is retained in storage but scalar projections and
  host utility do not constitute direct measured user experience.
- Add ExperienceDynamics to the existing TelemetryMedallion, publish its view
  through TrustedTelemetryView/WorldModel, and project typed evidence to Core.
  Do not create a competing model owner or unrelated persistence database.
- Existing bottleneck "coupled" rankings are not directed causal chains. Reuse
  traced identities and causal validation rather than elevating co-occurrence.
- Reuse LocalConsolidator/LearningHierarchy for verified stable choices; do not
  make restored RLCD epochs applicable by relaxing current authority rules.

## Source Precision And Feasible Expansion

- Context agent: 1s numeric state with epoch/sequence and its own monotonic clock;
  root HAL unavailable, input/output activity is not audio deadline/underrun timing.
- Foreground/launch: sampled names and fork receipt notifications are detection
  times, not exact input, process-start or scheduler-event timestamps.
- rusage/task counters: sampled deltas with permission-dependent coverage, not
  individual I/O latency or thread switch traces. IOReport is not universally
  available and does not justify new private-API dependence.
- Network: global TCP counters and socket presence do not attribute transfers to
  arbitrary applications. Preserve that ambiguity in Core and experience memory.
- Browser: reports aggregate per-navigation sums/counts; individual interaction
  ids are discarded before transport. Existing adapter names those as instrumented
  interactions. New experience memory must explicitly tag their aggregate nature;
  later direct source work needs bounded per-interaction identities and clocks.
- Native observer: external 8s proxy windows; no direct input-to-presentation.
- `presentation_trial.swift` is synthetic and explicitly has no production credit.
- Public event expansion candidates: NSWorkspace activation and CoreAudio
  property listeners in the existing user-session agent; no new blanket privilege.
  Input Monitoring, Accessibility and capture permissions remain consent-dependent.

## Required Scenario Additions

Independent producer/surface/navigation sequences; clock-domain error and
transport delay; root vs user HAL/device changes; PID reuse/inaccessible counters;
background network while another app is foreground; optional host access absent;
aggregate reports vs individual timing; post-admission prewarm cancellation;
missing OOM with valid temporal forecast; scope/version/rollout invalidation.

References supplied by source audit:
- https://developer.apple.com/documentation/AppKit/NSWorkspace/didActivateApplicationNotification
- https://developer.apple.com/documentation/coreaudio/audioobjectaddpropertylistenerblock(_:_:_:_:)

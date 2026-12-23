# GPU: measurement, forecast and causal validation

## Reproduced defect

The IOReport bridge emits state duty cycles as fractions. The Rust snapshot
documents GPU load as 0..1 and forwards it unchanged into the legacy
`ioreport_gpu_pct` field. The previous JEPA fixture incorrectly injected
`25.0`, so a second division by 100 passed the fixture. With the producer's
`0.25` the old adapter actually returned `0.0025`. The daemon also compared
that legacy fraction with a game threshold of `35.0`, which no valid
fraction could reach.

Snapshot existence alone was not evidence that a GPU channel was present.
The old GPU parser could also match an unrelated GPU-driver channel or
discard the first performance state based on its index.

## Measurement contract

| Boundary | Signal | Validity |
| --- | --- | --- |
| IOReport | GPU performance-state active duty / total duty | Finite complete fractional distribution with named idle evidence; <=3 s delta and sample age |
| Background powermetrics | Exact `GPU HW active residency: ...%` line / 100 | One line, finite 0..100%, <=12 s since the actual successful probe; never refreshed by thermal-only polls |
| Daemon | Optional `gpu_active_residency { fraction, source, age_ms }` | Prefer valid IOReport, else valid powermetrics. Missing is null, idle is measured 0. Legacy fields remain compatible |
| JEPA | GPU fraction, without another conversion | Missing or malformed input abstains. No previously published forecast is reused when parked or when this cycle produces no usable forecast |
| Continuity | Interactive graphics protection at 0.35 | Context and media gates retained; not an attribution of GPU usage to a specific process |

The powermetrics parser reuses the background reader's existing
`cpu_power,gpu_power,ane_power` invocation. No new subprocess, permission
change or load in the control loop. Visual render load remains a distinct
proxy, used only where a visual fallback already existed.

## Read-only hardware evidence

On this host (`sw_vers`: 27.2, 26B123), the installed daemon reported
`ioreport_available=false`. The quiet-window capture took five snapshots
(cycles 79175 through 79195) with no IOReport, no user interaction p95 and
zero published swap total in all five. The installed binary predates this
change; it cannot attest to the new fallback. The capture had no treatment
or control, so its counterfactual and credit are null.

`strings /usr/bin/powermetrics` confirmed the active residency format in the
local binary. A direct unprivileged sample returned
`powermetrics must be invoked as the superuser`. The running daemon already
reports power from its background reader, but watts alone do not prove that
it has parsed residency. No elevated command was used. IORegistry returned
`Device Utilization %`; its equivalence to hardware-active residency has
not been established, so it was not added as a substitute.

[REA](https://github.com/morluto/rea) is relevant if a future OS changes the
private channel or output contract. For this defect, source tracing, a
local binary string check and a failing producer-unit fixture were enough;
no REA installation or kernel modification was needed.

## How to verify the next stage

1. **Candidate sensor test.** After an explicitly authorized candidate run,
   use the existing read-only collector to save provenance and missing data:

   ```sh
   python3 scripts/analysis/scenario_runner.py quiet-window --seconds 60 --interval 2
   /usr/local/bin/apollo-optimizerctl metrics |
     jq '{daemon_epoch, cycles, gpu_active_residency, ioreport_available,
          user_interaction_p95_ms, swap_total_bytes, p95_cycle_ms}'
   ```

   Collect both quiet and repeatable GPU-workload windows in an isolated
   test session. Check measured zero vs absence, source, age, and normalized
   raw readings. Compare the same sensor interval where available; do not
   demand that unsynchronized IORegistry and powermetrics values agree.

2. **Predictive quality.** Preserve input identity, feature units, source
   age and the issue/target horizons. Compare forecasts issued before the
   outcome against a persistence baseline on held-out, time-ordered windows.
   Report coverage, error and abstentions separately. The present scalar
   JEPA ledger records current pressure as its prediction; that number is
   a persistence reference, not a validated decoding of the learned latent
   prediction. This task does not promote it to evidence. The current
   adapter can also still abstain on absent user latency or zero swap
   denominator; a missing collector result is not proof of healthy zero swap.

3. **Intervention benefit.** Choose one reversible action and preregister
   the outcome, minimum useful effect, harm limits and comparison horizon.
   Use an independently measured user outcome (e.g. input-to-present
   latency for graphics, not the daemon's cycle p95). Assign matched
   workload windows to treatment and no intervention with randomized
   order and washout; reject interference, reboot/identity drift and
   incomplete samples. Count censored windows by arm and report effect
   uncertainty using windows as the unit, not individual correlated cycles.
   The need to account for temporal carryover is described in
   [Design and Analysis of Switchback Experiments](https://arxiv.org/abs/2009.00148).
   No causal credit from this read-only baseline.

The sensor defect is distinct from these two validation questions. Fixing
the units improves measurement fidelity; it does not certify a model's
predictions or an actuator's benefit.

## Verification

- Regression before the fix: assertion left `0.0025`, right `0.25`.
- Final workspace under the hardware profile with `adaptive-multicore`:
  `5469 passed; 0 failed; 12 ignored` across 110 targets, exit 0.
- The producer-unit, parser, missing/idle/stale, graphics protection and
  parked forecast tests passed. `git diff --check` exited 0.
- Scoped formatting passed. Global format check still flags unrelated
  existing changes; no mass reformat was applied.
- No deployment, restart, permission change or live intervention was run.

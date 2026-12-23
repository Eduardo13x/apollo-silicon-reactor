# Apollo: local policy training and evaluation

The decision loop continues to serve the active generation. Evaluation runs
outside the daemon. It cannot write learned state or promote a candidate.

## Forecast evaluation

```sh
python3 scripts/analysis/decision_audit.py | jq '.ledger.policy_training'
```

The audit reads the existing checkpoint and current metrics. It explicitly
reports an unavailable checkpoint when the current user has no read access.
Use `--state <checkpoint>` to evaluate a readable checkpoint offline. No
heuristic substitutes for a missing result.

The trainer considers each supported actuator family on its own. It separates
platform, workload, active audio/call, pressure band, forecast producer and
forecast horizon. It uses only local measurements with an applied receipt and
matching epoch and endpoints. Adjacent/overlapping windows sharing telemetry
are not counted twice in a group. The chronological tail scores the recorded
forecast, zero-change baseline and a bounded residual correction; only the
earlier rows fit that correction. Both sides need at least eight rows to
publish descriptive MAE. That is a coverage floor, not confidence, sample-size
adequacy for promotion, or a model-selection rule.

The stored forecast stream may include model revisions. This is not a frozen
model-vs-model deployment comparison. No forecast accuracy number measures
the counterfactual, a net UX gain, or off-policy decision quality. Missing
and censored outcomes remain excluded and counted.

## Matched-load crossover

On macOS, compile the existing AppKit probe and launch the harness:

```sh
xcrun swiftc scripts/analysis/FluidityProbe.swift -o /tmp/apollo-fluidity-probe
python3 scripts/analysis/fluidity_crossover.py \
  --probe /tmp/apollo-fluidity-probe --scenario build-browser --pairs 6
```

Available scenario labels: `idle`, `wake`, `web`, `build-browser`, `call`,
`memory-pressure`. Keep workload, display setup and power source matched
across arms. Run calls and memory-pressure tests with disposable workloads;
do not manufacture an OOM. The operator changes the arm, the daemon confirms
it and the script counterbalances order. The script never pauses, resumes
or suspends the machine. The control is **sentinel-only**, not daemon-off.

Frame-gap measurements come from the probe, not from Apollo. Wake also
reports native callback-to-dispatch and callback-to-completed-cycle, when
supported by the installed daemon. Neither internal number is visible
display latency. The probe does not measure network load time or audio
underruns; those require their own endpoints. A result from this harness has
no automatic production, AIS, Gold or RSI promotion credit.

## Isolated native QoS matrix

`scripts/analysis/native_load_matrix.py` uses the existing self-only
presentation QoS library to compare unchanged and adjusted Mach task QoS.
It reads health via the existing noninteractive sudo permission for
`apollo-optimizerctl metrics`; it does not toggle or restart the installed
daemon. A fresh isolated Chromium profile drives local HTTP/DOM work or
a no-camera, no-microphone WebRTC loopback. The other workloads run clang
or touch a bounded 192 MiB allocation. The guard abandons the run at
pressure 0.53, swap growth above 64 MiB or unhealthy daemon/thermal state.

With `--headless` it measures wakeup delay of the disposable probe's own
timers, not frames, page load time, compilation time or call quality.
Without that flag it requires actual visible Metal presentations; an
occluded test window means no result. Either comparison is evidence about
the tested actuator in that process only, not a production promotion.

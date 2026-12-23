# Experience Integrity Fixes

## Approved Scope

Five external-review findings only. The broader Experience Dynamics goal was
cleared by the user; this work does not reopen its unfinished causal-policy or
host-validation tasks. Preserve the shared dirty tree and installed daemon.

## Corrected Behavior

1. Native proxy timestamps now cross an explicit fresh process-to-host clock
   calibration. The Core consumes the same monotonic domain as the producer;
   uncertain, stale, future or overflowing mappings are refused. Proxy precision
   remains distinct from direct application input latency.
2. Individual stage values retain their own completion timestamp. Old stages
   remain in historical trace summaries, not in fresh online baselines. Missing
   legacy value timestamps default to the frame watermark. Admission validates
   every value before any baseline or replay sequence is committed.
3. Anomalies compare against the pre-observation mean and deviation, excluding
   the observation under test. Eight fresh prior samples are required. These
   references are runtime-only and reset on restore/lifecycle boundaries; they
   are not persisted as authority. Individual stage duration is not an averaging
   interval: clock uncertainty qualifies its temporal resolution. Real aggregate
   windows cannot reuse references from a finer scale they did not update.
4. Partial browser metrics use the passive `vitals` phase, not `settled`.
   Missing navigation timings stay absent rather than zero. Only a completed
   navigation report can signal settlement. Passive metrics do not create or
   renew acceleration leases. Extension version is 2.0.4, protocol schema v2.
5. The stale/mixed release must be replaced by a full profile-selected build,
   followed by manifest/hash/signature checks. It is not repaired by merely
   regenerating a manifest around older binaries.

No changes to actuation permission, protected processes, Continuity, Lab exact
pair authentication, speculative kernel rollback readiness, Gold or AIS credit.
No install, launchd mutation, commit or push.

## Reproductions And Review

Observed RED before the corrections:

- Native observation accepted under relative time but unavailable under Core
  host time.
- Stage completed at 1.06s published as completed at the episode end, 1.10s.
- Eight 10ms priors followed by a 1000ms observation yielded no anomaly.
- FCP at 100ms scheduled a premature terminal report at 850ms, with load/DOM
  timings falsely zero while the page was still loading.
- New passive WebFlow phase was rejected by the old closed schema.

One independent read-only review, no agent Cargo or edits. Its two important
findings were incorporated in one fix pass: long individual stages could be
mistaken for averaging windows, and persisting per-observation references could
exceed the checkpoint cap. The Rust long-stage reproducer failed before the fix;
the Rust full-population fixture confirmed unnecessary reference persistence
and remained under the cap in that particular run. A larger JSON-layout
reproduction from the reviewer exceeded the cap. Runtime-only references solve
the storage issue without increasing bounds. A further coarse-window regression
failed before clearing references for scales the window cannot update.

## Local Verification

One Cargo lane, hardware profile and build lock:

```text
Focused engine: 63 passed; 0 failed
Engine affected suite: 4527 passed, 0 failed, 2 ignored across 84 summaries
Daemon unit suite: 532 passed; 0 failed
Optimizerctl unit suite: 129 passed; 0 failed
Chromium Node contracts: 30 passed; 0 failed
Native-trial Python contracts: 8 passed
Strict engine/all-targets and daemon/ctl Clippy: exit 0 with -D warnings
cargo fmt --all -- --check: exit 0
git diff --check: exit 0
```

The daemon run excludes `daemon_e2e`; no live daemon startup or system scenario
trial was performed. These are local correctness/safety checks, not measured
application UX improvement, whole-system energy savings or verified causal Gold.

Logs: `/tmp/apollo-integrity-engine-all.log`,
`/tmp/apollo-integrity-daemon-all.log`, `/tmp/apollo-integrity-ctl-all.log`,
`/tmp/apollo-integrity-focused-final.log`, `/tmp/apollo-integrity-native.log`,
`/tmp/apollo-integrity-clippy-{engine,bins}-final.log`.

## Release Acceptance

`CARGO_BUILD_JOBS=2 ./scripts/build-release.sh` completed with exit 0:

```text
Finished release profile [optimized + debuginfo] in 20m 48s
Build manifest verified: target/apollo-adaptive-multicore/apollo-build-manifest-v2
```

Profile: adaptive-multicore, schema4 manifest, Apple Silicon portable apple-a14
baseline. A second independent `apollo_verify_build_manifest` passed. All six
executables are Mach-O arm64 and `codesign --verify --strict` passed for each.
Log: `/tmp/apollo-integrity-release.log`. No deployment was performed.

SHA256 of the coherent release:

| Executable | SHA256 |
| --- | --- |
| apollo-optimizer | 802494ddf3b0db33d97c6a588dc3d53f72617e7756d61341c642db47f558f29b |
| apollo-optimizerd | 5360d619b8413a08522113b461e4e9bc798e17fbd0fd7e86af95b5b2b68236a1 |
| apollo-optimizerctl | a23d17924cf076e3aa46d0f229c3e5e27106a04a859ce30c627e8808f9cd0be5 |
| apollo-context-agent | aaee46b528c567ea86d19a681cf59c9c936d8496843053ab8b0314eac2135cdd |
| apollo-web-bridge | 44e6622b2e81b9b69c1a9fbeddecefe598ecc299196035cb12c3e24b0afd165e |
| apollo-menubar | aed0adb49d8005fa3d1aafa761590c41fd04f2d76ab10c46c161a240511dc4b5 |

Source/test/config digest before AND after build (docs excluded, unchanged):
`ce3e79706e6d35db97d4eee65f83b8e41e8adc431965040d214a17075aea698e`.

The extension changes require loading/reloading version 2.0.4 after the compatible
daemon/bridge update. No browser extension was reloaded by this worker. A portable
build is not a physical M1 runtime benchmark, and local signatures do not imply
Apple notarization or production UX/energy acceptance.

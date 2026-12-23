# Apollo native predictive process loop (2026-11-28)

## Real source and decision path

```mermaid
flowchart LR
  Mach["Mach host_processor_info / CPU source stamp"] --> Projection["kernel_outlook / calibrated 5s vs persistence"]
  Memory["PressureCollector / original VM stamp"] --> Scope["Current owner, workload, cycle, age, thermal and safety"]
  Projection --> Scope
  Scope --> Gate{"Already planned discretionary CausalInference boost?"}
  Gate -->|Unsafe optional acceleration| Hold["Blocked native-predictive-gate event"]
  Gate -->|Otherwise| Broker["ActuationBroker / Continuity / ProcessIdentity / Safety"]
  Broker --> Effect["Real nice and Mach/Task QoS effects (if admitted)"]
  Effect --> Ledger["EffectLedger: exact PID birth, TTL=12s, undo/retry"]
  Broker --> Receipt["Execution receipt: applied/blocked/failed/no-op"]
  Receipt --> Decision["DecisionLedger: DecisionId + pre-actuation host sample"]
  Hold --> Decision
  Decision --> Telemetry["TelemetryMedallion: later independent host measurement window"]
  Telemetry --> World["World Model outcome calibration / no-action comparison"]
  Broker --> Pid["Exact PID + birth / native pre-action CPU & RSS"]
  Pid --> App["5+ seconds after Applied: same-process CPU time & RSS"]
  App --> Decision
```

The new native predictor **only withholds** already planned `BoostProcess`
actions with `DecisionReason::CausalInference` when a fresh direct host CPU
reading is at least 90% busy, or a calibrated non-passive candidate forecasts
at least 90% over five seconds while the direct reading is already at least
65%. The action remains eligible for existing admission when neither condition
holds. This is a real-time process decision, but it cannot independently mint a
root action or change kernel scheduler state.

The execution context also requires the exact current daemon epoch, cycle,
hardware capability revision and workload, checked original CPU/projection
timestamps no older than 3 seconds, and a separately timestamped fresh memory
pressure reading. Current cognitive pause, kill switch, shutdown, sleep,
non-nominal or unknown thermal state, circuit breaker and critical memory
pressure all suspend the new predictive gate. It never withholds recovery,
foreground, launching, protected Apple/system/coalition targets or other action
families. The gate performs at most four extra live PID identity checks in a
tick and only while a qualified CPU headroom risk exists.

## What the records prove

- `NativeHostPrediction` in `DecisionLedger` records the original host CPU
  utilization, optional maximum sampled core, pegged-core fraction, paired
  5-second candidate (only when selected), descriptive memory forecast and
  their cycle/origin/freshness. The provenance is *host-wide*, not evidence
  about a specific application's CPU or ANE utilization.
- A blocked boost receives exactly one admission terminal and never reaches
  the broker. An allowed boost goes through the existing root/Continuity/
  process-identity/safety chain. A successful syscall is recorded as applied,
  not as an improvement.
- Existing `TelemetryMedallion` independently measures the next host-state
  window for applied actions and the corresponding no-action evidence when
  there is a valid control cohort. Overlaps, missing data and imported state
  restrict confidence.
- `native_process_response.rs` also samples the **same application process**
  through native Mach task information before an existing CausalInference boost
  and at least five seconds after its confirmed Applied receipt. It records
  per-process accumulated user+system CPU nanoseconds, RSS before/after, exact
  PID birth, interval and DecisionId in `NativeProcessResponse`. Source
  permissions, failure, identity changes, elapsed horizon (>10s), pause/wake
  and workload/capability/daemon changes censor the measurement. Up to four
  pre-issue attempts and four post-issue attempts occur per daemon cycle;
  outstanding windows are capped at 32. A sample is **descriptive**, not
  proof of app responsiveness, and does not create Gold credit.
- Existing `EffectLedger` records actual nice, task and Mach scheduling
  changes with exact birth, prior values/default semantics and bounded undo.
  Boost effects have a 12-second TTL. If no renewed justification exists,
  reconciliation attempts restoration. A failed or blocked undo remains
  unresolved for retry; it is never described as successful.

## Available and unknown Apple Silicon facts

Mach per-core CPU ticks and VM information are direct, subject to counter
validity and acquisition timestamps. IOReport GPU active residency is available
when supported and fresh; activity alone does not prove GPU contention.
The current IOReport subscription covers CPU and GPU Stats. ANE fields or
default zeros do not establish a direct ANE activity signal, process owner,
supported frequency control or free capacity. P/E scheduler assignment,
private XNU decisions, GPU/ANE clocks, package bandwidth and per-app ANE usage
are not reverse-engineered or independently controlled by this increment.
App-level CPU/RSS changes are observable, but UI frame latency, exact
scheduler dispatch and per-app ANE consumption remain unproven.

## Validation gate

```text
cargo test -p apollo-engine --lib --locked --quiet
3830 passed; 0 failed; 6 ignored

cargo test -p apollo-optimizer --bin apollo-optimizerd --locked --quiet
599 passed; 0 failed; 1 ignored

cargo fmt --all -- --check      exit 0
git diff --check                exit 0
```

These prove source-level behavior and integration. Before claiming a field
improvement, a supervised M4/Mx deployment must show fresh post-deploy
`journal.jsonl`, `runtime_metrics.json`, actual applied and reverted effect
receipts, matched CPU/presentation/pressure baselines and at least 500
comparable post-deploy events (or an equivalent controlled stress signal).
There was no daemon restart or production actuation as part of this change.

Frozen design and adversarial scope:
`.superpowers/sdd/2026-11-28-native-predictive-actuation/contract.md` and
`.superpowers/sdd/2026-11-28-native-process-response/contract.md`.

## Pre-release evidence and reproducible candidate (additional verification)

The original 3830/599 passing tests above are historical evidence. Subsequent
**material causal-ledger repairs** warranted new full checks: latest **3842**
engine tests passed, 6 ignored; **601** daemon tests passed, 1 ignored; zero
failures. Seven selected integration suites also passed 98/98 tests. The
independent pre-release task records the current source and installed service
without changing the operational daemon:

```sh
python3 scripts/analysis/native_predeploy_evidence.py baseline --interval 8
python3 scripts/analysis/native_predeploy_evidence.py snapshot --archive
CARGO_BUILD_JOBS=1 ./scripts/build-candidate-fabric.sh  # 4 deployable bins, no run
python3 scripts/analysis/native_predeploy_evidence.py seal  # also executed by builder
python3 scripts/analysis/native_predeploy_evidence.py verify
```

The evidence directory is
`target/apollo-adaptive-multicore/predeploy-evidence/`, including:

- `baseline.json`: two *read-only* status readings and PID/start/epoch
  check, progress of cycles, direct hardware core counts, installed binary
  hash. It is a point-in-time operational baseline, **not a test of the
  candidate**.
- `source.json` and `source.tar.gz`: hashes and deterministic archived bytes
  of the **dirty** tracked and untracked working tree, plus frozen contracts.
  Capturing `HEAD` alone would omit the majority of the changes.
- `candidate.json`: verified build-manifest schema 4, source snapshot digest,
  baseline digest and six release artifact SHA-256 hashes. The **build driver
  validates each archive member's bytes/mode/link, extracts a separate sealed
  source tree under `/private/tmp/apollo-sealed-build-<uid>/` (outside the
  iCloud-synced Documents tree), creates a fixed-identity Git commit, makes
  source files read-only, then builds from that tree**. It verifies both the
  staged tree and current original source before/after Cargo and atomically
  publishes the source/archive/staged-commit/`Cargo.lock` SHA-256 identities
  into the manifest before sealing. Cargo also emits a JSON artifact ledger;
  the driver requires **all four compiler-artifact executable paths** to
  match the intended release directory, refuses cached prior binaries, and
  checks that executable mtimes follow this build's start. The artifact ledger
  digest is bound to the manifest. Verification fails closed if any source,
  staged source, live baseline identity, archive member, compiler output path,
  manifest, dependency lock or binary differs. This is an input-reproducible
  build workflow, not a
  claim that independent LTO builds are bit-identical on every host. The staged
  source location is retained by the manifest while the candidate is pending;
  if temporary storage is purged, restage and rebuild before installation.
- `toolchain.json`: local Rust/Cargo/SDK/OS profile and Cargo.lock fingerprint;
  `source.json` and its validation verify **every** archived source entry
  byte-for-byte, including safe symlink targets and executable modes.

The candidate-fabric build compiles **only the four binaries the root helper
actually installs**; the remaining two inputs are the Core ML model and
context plist. It uses the same release profile/Apple Silicon target/feature
and existing schema-4 manifest as `build-release.sh`, but does **not** claim to
replace the deployment gate's full `pipeline.sh`. A separate
`cargo check --workspace --bins --release --locked --features adaptive-multicore`
has passed against the current full source tree, including auxiliary bins.
The previous all-workspace LTO build was stopped after the daemon and ctl
compiled because a newly found DecisionLedger causal-integrity defect required
a material engine rebuild; those earlier binaries are intentionally **not**
treated as the post-fix candidate.

The source must be sealed **after** final code changes; a concurrent edit
invalidates the seal and requires a new build. A Git commit in the separate
build tree does **not** commit or overwrite the dirty original tree. The
current release gate's
`--expected-*` immutable tuple additionally requires a clean worktree. A
candidate built from a dirty sealed snapshot is reproducible as a **source
archive**, but must not be presented as eligible for the gate's clean-tree
immutable verification without an independently isolated, reviewed release
tree. Avoid committing/overwriting unrelated source simply to satisfy it.

### Exact release side effects and permission boundary

`scripts/apollo-deploy-gate.sh --dry-run` is **not** a read-only inspection:
it invokes `pipeline.sh --skip-deploy`, which builds, lints, runs tests and
can start an isolated dry-run test daemon. It also calls the installed status
client via `sudo`. Do not run it under the assumption that no processes or
state can change. `pipeline.sh` E2E startup deserves separate side-effect
isolation: a socket/kill-switch override does not automatically isolate all
legacy state paths.

The actual deployment gate stages six candidate artifacts under
`/private/tmp`, ad-hoc signs the four executables, and invokes
`sudo /usr/local/sbin/apollo-deploy deploy <six SHA-256 values>`. Its root
helper backs up the previous installation and learned-state pair, stops
LaunchDaemon/LaunchAgent services, atomically replaces the binaries, Core ML
model and plist, bootstraps services, and checks readiness. The outer gate also
installs browser extension manifests and waits for post-deploy cycle progress,
failures and AIS. The helper may automatically restore the previous release
on an installation failure; the outer gate's `--auto-revert` controls the
*later post-health* rollback. These are distinct safeguards.

The scoped rollback is
`sudo /usr/local/sbin/apollo-deploy rollback /var/lib/apollo/backups/deploy-<id>`.
It is **not read-only**: it restores six artifacts and the two learned-state
files, stops/restarts services and verifies readiness. Do not guess the backup
path. Capture the machine-readable `APOLLO_BACKUP_PATH` from the actual
helper and verify it before use. Failures or missing expected state backups
must be refused before any service mutation. The repository's helper now
hashes the **copied state** rather than racing the live files, and preflights
their presence on rollback. A failed service bootout also invokes scoped
restoration rather than abandoning the transaction. The gate refuses an
installed root helper whose SHA-256 differs from the reviewed repository
helper: a source fix must not be confused with a fix already running as root.
Consistency of the two state files across a live writer still requires
supervised consideration.

**Activation dependency:** before the guarded deployment, an operator must
explicitly approve installing the reviewed helper at
`/usr/local/sbin/apollo-deploy`, for example via
`sudo install -o root -g wheel -m 0755 scripts/apollo-deploy /usr/local/sbin/apollo-deploy`,
and then verify its SHA-256. This remains a privileged, **unauthorized** step.

### Isolated vs native evidence (do not conflate)

New focused tests cover the current predictive omission decision, the exact
Applied-shaped receipt, blocked terminal non-enrollment, DecisionId receipt
join, five-second virtual observation, post sample, persistence and the
separation from `ObservedOutcome`. **The Applied test fixture is simulated.**
It does not call a privileged kernel actuator or prove an application benefited.
Separately, a macOS test calls real `libproc`/Mach process-task probes for the
current test process, verifies user/system counters and RSS, and refuses the
wrong PID birth/name. Engine tests exercise EffectLedger's 12-second TTL
expiry, stable parent DecisionId and birth-scoped lineage without invoking
reconciliation syscalls on real processes. Shell tests exercise deployment
and rollback under a disposable `/private/tmp/apollo-deploy-test.*` root,
not the actual installed paths.

An independent adversarial pass found a second-layer hole: an arbitrary
`ObservedLocal` window could previously attach to a Blocked/Failed/NoOp
`DecisionId` and enter the generic attribution cohort even though the
process-specific tracker correctly rejected it. `DecisionLedger` now
requires a matching terminal Applied or Reverted receipt with provenance for
any local observation; only a clean *local* receipt earns causal attribution.
A receipted *imported* action can still be a conservative confounding rival
but never earns local causal credit. Blocked, Failed, NoOp, unexecuted and
unattributed actions cannot create a causal result; invalid historical
observations and learning ACKs cannot resurrect one after restart. A further
mixed-copy recovery test found the need to require matching empirical ownership
**across all copies at checkpoint load**, including those later filtered out
(pending, recent, episodic and learning queue). Every retained copy must also
agree on the exact action key, target, original cycle, receipt, typed intent
and native prediction witness; copying an outcome to another application via
the same DecisionId is censored. Mixing imported and local
Applied receipts for one DecisionId, or dropping a Blocked episodic copy,
must not confer new local authority on the survivor. Restored provenance
conflicts now carry a **durable empirical-conflict flag** so later unsolicited
measurements cannot reopen their causal record after a second restart, even
without any learning ACK. Malformed deserialized outcomes are validated before
attachment, and contaminated local rollback handoffs are terminalized rather
than waiting for an attribution they cannot earn. Ordinary non-conflicting
censorship remains correctable before ACK. A contradictory **nonlocal Bronze
ACK** is now censored with its envelopes, rather than being retained as
Measured while the decision is Censored. A descriptive native CPU/RSS response
is likewise discarded and cannot reattach to a conflicted owner. The canonical
ACK and invalid local
observations are censored. Imported
or non-authoritative Applied episodes no longer wait forever for an attribution
they are forbidden to earn; their descriptive evidence remains separate. New
regressions cover those cases, legitimate local TTL recovery and nonlocal
descriptive controls. The material repairs were followed by complete engine
and daemon suites (3842 engine and 601 daemon passing), not an unsupported assertion based on
one focal test.

Read-only observations additionally captured the live browser process's
**public libproc PID+nacimiento and 2 native CPU/RSS samples** under the exact
same birth (no actuation). In contrast the installed root daemon's exact
`proc_pidinfo` birth probe failed with `EPERM`; the read-only baseline relies
on `ps` start time (seconds precision) plus daemon epoch, and must not be
misrepresented as complete kernel identity validation. The installed daemon's
`decide_native_path_us` was recorded separately as a historical hot-path
baseline, not a benchmark of the unreleased candidate.

This composition is the **maximum safe pre-install proof currently provided**:
it checks the links and failure boundaries, but is not a real actuation E2E.
Only a separately authorized operation on a disposable, nonprotected child
process can establish a real `Applied` receipt and subsequent native
response/revert in the updated daemon.

### Evidence matrix — proof level per subsystem

| Subsystem | Direct observability | Prediction | Supported authorized intervention | Application-level causal attribution |
|---|---|---|---|---|
| CPU aggregate | **Verified:** Mach host / sampled cores and timestamps | **Calibrated candidate** for 5s CPU; selection and actual error require measurement | Existing discretionary process-boost **withhold**, not a new CPU governor | **Unknown:** CPU-host variation alone cannot identify gain from one action |
| P/E clusters | **Verified:** M4 exposes 4P/6E and per-core activity | **Inferred:** cluster pressure; not private scheduler intent | Existing nice/QoS *hints* through broker; no core pinning guarantee | **Unknown:** task-to-core assignment and scheduler policy |
| RAM / VM | **Verified:** host pressure, swap, RSS per accessible exact-birth process | **Inferred:** pressure trend / candidate risk, independently calibrated | Existing policy / reversible effects, **no new memory actuator** | **Unknown** without matched no-action control and external latency |
| GPU | **Conditional:** IOReport activity counters when source available/fresh | **Exploratory:** load inference, not per-app GPU forecast authority | **None newly granted**; no GPU clocks or driver control | **Unknown:** activity does not prove contention or owner |
| ANE | **Unknown:** no proven direct per-app ANE utilization source | **Unknown**; Core ML backend is not ANE occupancy evidence | **None**; no frequencies, dispatch or allocation control | **Unknown** |
| XNU / process state | **Verified:** public process birth/task counters, libproc, allowed QoS/nice API receipt path | **Inferred:** future CPU/pressure; not XNU scheduler internals | Existing ActuationBroker/Continuity/Safety/EffectLedger only | **Unknown:** Applied + CPU-ns/RSS are not causal or UI outcomes |

**Acceptance after authorization:** preserve an independently recorded
baseline/no-action control, choose an exact-birth disposable application, run
one genuinely applied approved boost and the blocked/failed/no-op paths,
join DecisionId + kernel pre/post (>5s, <=10s) and independently measured
interaction latency, verify TTL reversion after 12s including any retry,
collect at least 500 comparable observations or an equivalent controlled
trial, and report overhead, censorship, fallbacks, benefit/harm and uncertainty.
Never award causal Gold on a synthetic receipt or on a mere counter change.

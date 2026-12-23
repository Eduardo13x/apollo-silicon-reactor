# Apollo Command Center — macOS 13+

A standalone normal-user native **SwiftUI + AppKit** Command Center, with a
real Foundation/Darwin Unix-socket client to the opt-in Rust
`apollo-companiond` broker. This is not a daemon, root console, background
collector, or simulator of results.

## App features

- **Equipo:** structured technical status, health, honest machine coverage and
  the explicitly requested `machine-evidence` view. The last is an aggregate-only
  `GetMetrics` projection showing sample freshness, counts of verified/partial/
  unavailable source statuses, optional census totals and Apollo's own-cycle
  telemetry. Empty, future, expired or inconsistent observations are treated
  as **unknown**, never 0 or 100% coverage. No source IDs, identifiable
  process names, personal content, causal benefit or action authority. The
  daemon's detailed `GetUnderstanding` API remains privileged and unavailable
  to this broker/UI.
- **Local peer boundary (E03 K01–K06 + A01–A05):** macOS broker requires
  matching `getpeereid` UID and kernel `LOCAL_PEERTOKEN` audit UID/PID, and
  matches the peer's positive audit session ID with its own kernel task audit
  session ID before hello and again before command dispatch. Hello labels this
  `kernel-audit-token-uid-and-session-only`. This does **not** authenticate
  the app's signing identity/Team ID, prove console-unlocked state, current
  writer after FD transfer, human consent, or per-operation authorization:
  another process with the same UID and audit session is still a risk. Full
  `SecCode` attestation needs real distribution signing, not the ad-hoc AppKit
  bundle. No change to daemon/root authority or personal capture.
- **E03 signed-client gate (S01–S08, local negative validation):** the broker now
  has a strict macOS13 `SecCodeCopyGuestWithAttributes` check on the **same
  kernel socket audit token**; it validates a Developer ID Application chain,
  pinned Team ID and exact bundle identifier via live `SecCodeCheckValidity`
  requirement, then independently compares signing metadata. It refuses to
  create the socket without **both real build-time release pins**. The local
  AppKit bundle remains ad-hoc signed with **no Team ID**; no trusted signed
  positive client has been validated. Local isolated debug tests explicitly
  request `--dev-unverified-peer` (unsafe, debug-build-only); an adversarial
  `--test-strict-peer` debug-only fixture proves such clients are denied before
  hello. Release builds expose neither debug bypass. This does not prove live
  user presence, console unlock, operation consent or protected storage.
- **Aprendizaje:** typed voluntary task/context/strategy demonstrations,
  user-reported feedback, provenance-tagged imitation advice and alternatives,
  explicit preference correction and clearing.
- **Metas y rutinas:** actual goal/routine preview and no-side-effect rehearsal
  requests; the E17 v2 preview carries an ephemeral `draft_id` bound to the
  exact task/context and valid for at most 60 seconds. The next rehearsal
  sends that ID when current. Grant/revoke/demonstration/correction/forget,
  context change, expiry or broker loss invalidates it. Without an ID the
  backward-compatible rehearsal is explicitly implicit/unbound. Rehearsal
  checks **structure only**, not the real environment; no execute/confirm
  route exists in this app or broker contract.
- **Reproducción sintética E17 (opcional y explícita):** a separate
  `replay-synthetic-routine` command uses **only** one of four closed fictional
  fixtures (`nominal`, `missing-evidence`, `blocked-prerequisite`,
  `forced-step-failure`), a budget of 1–8 hypothetical steps, and optional
  synthetic cancellation *before* a selected step (1–8). The client requires
  a valid **explicit** preview `draft_id` for its exact task/context, with
  live Recommend **and** independent Simulate grants for every source/revision
  that contributed to its evidence. Simulate is a volatile permission for
  fictional replay, scoped to an existing Recommend grant at the same revision.
  `grant-simulation` requires `source_id` and `source_revision`; revoking it
  needs only `source_id`. Neither grants Execute nor proves signed-client or
  human-presence authority. Unlike
  legacy structural rehearsal, it never silently creates an implicit draft.
  It displays bounded per-step synthetic receipts, rejection, cancellation or
  budget exhaustion as **fictional states**. Neither the Mac nor another app's
  environment is simulated, read or manipulated; no observed outcome, actual
  action receipt, Gold evidence, causal gain or user-benefit estimate is
  produced. Injecting cancellation is not cancellation of a real background
  task or request.
  The post-E17 `ClosedSyntheticWorld` extension retains this same command and
  exact preview/grant/TTL, but now carries a finite **fictional in-memory
  state** before and after each hypothetical step (up to eight transitions).
  Swift Foundation checks the immutable `fictional-preset` origin, bounded
  revision/counters and the whole transition chain; malformed or contradictory
  metadata is shown as invalid, not progress. This is NOT a model of the real
  operating system, an application sandbox, real execution or an observation
  of user improvement. Its `external_effects` and `real_environment_observed`
  fields must be false. The UI does not add an execution affordance.
- **Resultados:** typed preregistered outcome trials and user-entered manual /
  advisory measurements, then a separate descriptive comparison with uncertainty.
  These trial contracts and outcomes are saved **privately and atomically
  together with the behavior model** in one canonical composite v2 state file.
  They survive broker restarts until their source is forgotten. Runtime grants
  do **not** survive restart: Learn must be granted again to register/record and
  Recommend must be granted again for evaluation of the exact source/revision.
  Durability does not independently verify outcomes, prove causality, or
  authorize actions.
- **Permisos y olvido:** Learn, Recommend and Simulate are separate broker grants,
  initially absent and never restored after restart. The controls request
  typed grants/revocations; they never show an unverified local checkbox as live
  consent. In development, Simulate is labeled **permiso local de simulación
  ficticia** and is revoked independently without erasing Learn/Recommend.
  Revocation invalidates bound previews, and forgetting deletes examples,
  corrections, trials and outcomes. Destructive forget is rejected in the
  signed-release path until verified OS presence and protected-store authority
  exist; the visual confirmation dialog is a usability step only.
- **Auditoría de operaciones:** `operation-audit {}` returns at most 32
  metadata-only receipts from the current broker process, newest first. Each
  eligible broker decision includes an envelope `operation_receipt` describing
  its command, decision, effect class and commit outcome (`committed`,
  `not-committed`, `not-applicable`, `unknown`). The app exposes these receipts
  and identifies them as volatile, without verified human presence, real
  actions, causal claims, tamper-evident guarantees or restart persistence.

The legacy `apollo-behavior-lab --persist` import endpoint is deliberately
disabled in the hardened contract: importing an old exported model after
`forget-source` / `forget-all` must not revive records. An entirely
nonpersistent development Lab may still import a v1 fixture into temporary
memory. This application does not expose an import endpoint. Forgetting from
Apollo's own private store does not erase independent user backups or manually
copied external snapshots.

No automatic sensor, keyboard monitor, global hotkey, status item, menu polling,
login item, Cloud API, root command, or cross-user memory. The app only launches
when opened; the existing `apollo-menubar` owns the menu icon until separately
migrated. The broker is not auto-started.

### Runnable AppKit edition on Command Line Tools

The SwiftUI UI needs full Xcode to expand SwiftUIMacros on this host, so an
additional **fully functional native AppKit-only window** is provided in
`Sources/ApolloCompanionAppKitFallback/main.swift`. It is not a screenshot,
mock UI or separate model. It imports the exact same
`ApolloCompanionCore.CompanionClient` and provides native editable controls
and actual response display for every frozen broker command: status, coverage,
health, scoped Learn/Recommend/Simulate grant/revoke, read-only operation audit,
demonstration, imitation/alternative, correct/clear, forget/forget-all, goal/routine preview, no-effects rehearsal, and
typed preregistered trial/outcome/evaluation, plus an explicit evidence/provenance
button with the same Foundation validation as SwiftUI. Neither UI starts
background monitoring or captures any personal data.

The AppKit **Preguntar** field accepts short Spanish questions about swap,
system status and evidence. The separate view search still only navigates.
Swap uses a one-shot macOS measurement without the broker; it cannot explain
a past change or attribute swap to an application. Status and evidence require
the existing authenticated broker. Question text is not sent or persisted;
only the matched read-only broker command can leave the window.

```sh
apps/apollo-companion/Scripts/build-fallback.sh
# Safe transport-only check, no GUI or daemon:
apps/apollo-companion/.build/dist/ApolloCompanionAppKit.app/Contents/MacOS/ApolloCompanionAppKit --self-check
# To open the actual native window on your desktop:
open apps/apollo-companion/.build/dist/ApolloCompanionAppKit.app
```

This bundle contains the Foundation core dylib and local ad-hoc signatures.
It is neither installed nor launched automatically. The AppKit variant runs
on macOS 13+ without SwiftUI macros, XCTest, Cloud services, or Xcode.
The build also creates an AppKit ZIP without resource forks. Some synchronized
File Provider workspaces can reattach `com.apple.FinderInfo` to an unpacked
`.app` *after* successful signing, causing a later strict `codesign --verify`
to fail on that mount. Build outside the synchronized workspace to avoid
that race. The bundle loads its own core library via `@rpath`:

```sh
out="$HOME/Library/Application Support/ApolloCommandCenter"
APOLLO_COMPANION_BUILD_DIR="$out" apps/apollo-companion/Scripts/build-fallback.sh
# In a logged-in macOS session, construct the layout without showing a window:
"$out/dist/ApolloCompanionAppKit.app/Contents/MacOS/ApolloCompanionAppKit" --window-check
open "$out/dist/ApolloCompanionAppKit.app"
```

You can also extract the portable ZIP into a normal local folder. This
File Provider behavior is separate from the Swift compiler and code logic.

## IPC

`~/Library/Application Support/Apollo/companion-v1.sock`.
The parent must be a directory owned by the current UID and inaccessible to
group/other (0700); the socket must be a same-UID socket without group/other
access (0600). The client additionally checks OS peer UID. It never connects
to the root daemon or an insecure `/tmp` fallback.

Each command uses a fresh socket and the frozen JSON-lines schema:

```json
{"schema_version":1,"request_id":101,"session":0,"command":{"type":"hello"}}
{"schema_version":1,"request_id":102,"session":123456789,"command":{"type":"health"}}
```

The second request's session is the unpredictable full 64-bit token returned
from the hello reply on the same connection, **not** the example number above.
The transport rejects wrong reply IDs, wrong schema, broken/truncated frames,
unsafe socket paths, expired overall 2s deadline, over-64KiB requests, and
over-32KiB responses. A source grant cannot be imported from a snapshot.
All zero-parameter commands (`hello`, `health`, `system-status`,
`machine-coverage`, `machine-evidence`, `operation-audit`, `forget-all`) are **strictly closed**:
`{"type":"forget-all","dry_run":true}` is rejected, not executed as a real
forget operation. A legitimate `{"type":"forget-all"}` is available only
in explicitly isolated development mode and is denied under strict signed
release without trustworthy OS presence and protected storage. Same-UID peer
verification alone cannot establish those guarantees.

## Build and test

Using **full Xcode** with SwiftUI macro and XCTest support:

```sh
swift test --package-path apps/apollo-companion
apps/apollo-companion/Scripts/build-app.sh
```

The latter creates `apps/apollo-companion/.build/dist/ApolloCompanion.app`,
without installing or launching it. It can then be opened explicitly by the
user after the broker is started separately. macOS 13.0 is the deployment
target; optional modern OS APIs are not required.

For Command Line Tools-only hosts, a separate real Unix-socket Foundation smoke
test works without Xcode, Cargo or a production broker:

```sh
apps/apollo-companion/Scripts/test-core.sh

# Full local client-to-real-Rust-broker integration after building apollo-companiond:
apps/apollo-companion/Scripts/test-real-broker.sh
```

The real Unix E2E launcher uses the explicitly unverified **debug** flag and
disposable HOME. A normal strict launch without a pinned Developer ID and
bundle identifier fails closed; do not use the local development flag as an
app trust bypass for personal production use.

**Current local toolchain gate (2026-11-09):** Swift 6.4 CLT exists, but
`xcodebuild -version` reports that the active developer directory
`/Library/Developer/CommandLineTools` is not full Xcode. On that host
`swift build` fails at ManifestAPI linking, `XCTest` is unavailable and
SwiftUI's `SwiftUIMacros.StateMacro` is unavailable. Therefore the app UI
cannot be claimed compiled or tested there. The Foundation client compiles
directly with `swiftc -target arm64-apple-macosx13.0`, and its socket
integration smoke test passes. Those outcomes must not be confused.

The integrated real-broker test runs an unprivileged Rust broker only with a
disposable HOME and synthetic manual examples, then invokes the actual Swift
client to grant, demonstrate, advise, revoke, and forget through the private
Unix socket. It checks startup/restart, missing authority, concurrency and
simulated-outcome rejection, without touching the installed Apollo daemon.

## Security and lifecycle limits

The broker is the owner of authorization, personal state and validation. The
Swift UI only sends typed voluntary input and displays actual broker responses.
The broker checks same-UID audit sessions and enforces signed-client policy in
strict release. A genuinely signed, pinned, distributable client remains
unverified locally. OS-verified human presence, automatic collection and
execution remain unavailable.
The broker's trial measurements are user reports, not independently observed
effects. Its private composite snapshot durably stores behavior and outcome
records together until forget, but never restores runtime Learn/Recommend
permissions. Health reports `trial_outcomes_persisted=true` and counts
`recommend_visible_trials` / `recommend_visible_outcomes` scoped to active
Recommend grants only. Zero visible after restart/revoke does not imply
an empty private store. No result proves human benefit or causal effects.

If the broker is missing, the app still opens and presents controls plus an
explicit disconnected/error state; no invented coverage, suggestions, results
or implicit grants appear.

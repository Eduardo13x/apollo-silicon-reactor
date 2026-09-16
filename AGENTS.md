# AGENTS.md

This file provides guidance to Codex (Codex.ai/code) when working with code in this repository.

## Development execution protocol — scenario-first, single-pass (active 2026-08-11)

This section is the highest-priority development workflow for Apollo. It overrides any older
process guidance that would cause requirements to be discovered late, repeated broad builds,
or open-ended review/fix rounds. Safety, deployment, and production-evidence rules elsewhere in
this file still apply.

### 1. Discover the whole task before editing

Before changing production source for a task:

1. Read the plan, current implementation, persistence schema, production call sites, and tests.
2. Query `graphify-out/` when available to map callers, consumers, fanout, and bypass paths.
3. Enumerate the complete scenario matrix up front, including:
   - every enum/action/family variant and no-op/reject/error outcome;
   - startup, shutdown, restart, pause/kill-switch, timeout, and concurrent completion;
   - legacy/imported state, schema migration, corrupt/non-finite/oversized input, and origin changes;
   - capacity limits, deduplication, eviction/decay, ordering, and complexity bounds;
   - all actuation bypasses, safety gates, protected processes, and root/non-root behavior.
4. Read-only agents may audit independent dimensions in parallel, but they must write disjoint
   reports, must not edit production source, and must not run Cargo.

Do not begin implementation until these findings are consolidated into one frozen contract and
one acceptance-test matrix for the task.

### 2. Freeze the contract once

The frozen contract is the task's single source of truth. It must specify ownership, data flow,
bounds, compatibility, failure behavior, exact tests, and explicitly deferred scope. Resolve
conflicts between audits before coding.

After implementation starts, do not casually expand the task. Newly noticed cosmetic or optional
work goes to a later task. Amend the frozen contract only for a mechanically demonstrated safety
or correctness gap that would make the current implementation invalid.

### 3. Implement in one coherent pass

- Keep one active production-code owner for shared APIs and persistence types.
- Parallel work is allowed only for genuinely disjoint write sets.
- Finish the complete task contract on the same branch/worktree before starting source edits for
  the next task. The next task may be audited and frozen in parallel.
- Batch related implementation and tests into a coherent change. Do not compile every small edit
  or create a chain of speculative fix commits.
- Preserve existing architecture and safety behavior unless the frozen contract explicitly changes
  it. No opportunistic refactors.

### 4. One Cargo lane, staged verification

The repository has one shared `target/`. Never run Cargo concurrently, including from agents.
Reuse that target directory and follow this verification budget:

1. **During implementation:** run only focused tests for the module or named behavior being changed.
   Prefer one filtered invocation covering a batch of cases over one invocation per case.
2. **At task end:** run one affected-crate/binary test pass, then `cargo fmt --all -- --check` and
   `git diff --check` once.
3. **At integration Task 7:** run the workspace release suite, Clippy, release build, E2E, and
   benchmarks once after all feature tasks are integrated.
4. Do not repeat an unchanged broad command to obtain reassurance. Re-run it only when a subsequent
   edit can affect its result.

### 5. One batched adversarial review

After the task implementation and focused tests are complete, perform one comprehensive review
against the frozen scenario matrix. Ask, in the same pass:

- Which variants or call sites are missing?
- Which lifecycle event invalidates this state?
- Which path bypasses this guard or attribution?
- Can restore, concurrency, capacity, or failure handling violate an invariant?

Batch all findings into one fix pass, then run the task-end verification once. Do not start
round 2/3/4 review loops for style, speculation, or already-covered scenarios. An additional review
is justified only by a new P0/P1 safety or correctness defect demonstrated by code or a failing test.

### 6. Keep progress observable without interrupting work

Maintain the task ledger under `.superpowers/sdd/<plan>/progress.md` with the current task, phase,
active write scope, last completed verification, and next gate. Update it at phase transitions, not
through repeated status polling. Do not interrupt an active implementation agent merely to ask what
it is doing; inspect at the agreed checkpoint.

Commits should represent complete task-level behavior or one necessary correctness fix, not every
intermediate compile. Deployment remains a separate final phase after the integrated verification
gate and explicit user approval.

## Critical lesson — NotebookLM is NOT a final gatekeeper (2026-05-07)

NotebookLM peer-review (notebook `8344b94c-a014-4803-abea-076a55753cfd`) is a research librarian, not a senior engineer. It paraphrases and elaborates with confidence; it does NOT catch logic gaps in your diff, calibrate severity honestly, or push back when you're wrong.

**Observed failure (Sprint 3)**: Sprint declared "closed" with NotebookLM verdict citing Hellerstein 130ms and 3 severity-ranked gaps. Empirical re-verification 7h later found **5 real bugs** that NotebookLM missed despite having full source access:
1. Cache only cached 2/6 RootAction variants (start_sec=0 path skipped)
2. ABA window introduced by my own lookup_by_pid fix without invalidate_pid wire
3. SetSysctl no-op writes (clamp emitted, write succeeded but `before == after`)
4. network-optimizer raw emit at main.rs:3577 bypassing Phase C clamp
5. Dashboard verdict using sticky `survival_mode_activations > 0` as live state flag

**Mandatory adversarial pass before declaring any sprint "closed":**
1. Mechanical re-verification in production — read live `runtime_metrics.json` + `journal.jsonl` post-deploy with fresh-only timestamp filter. Classify entries by actual outcome. Compare against pre-deploy baseline.
2. Re-read your own diff with adversarial lens — for each modified file ask "what variants does this miss?", "what lifecycle event invalidates this state?", "what call site bypasses this guard?".
3. Sample size sanity — anything <500 events post-deploy is preliminary, not closed. NotebookLM treats N=8 as conclusive; do not.

If any of those 3 passes find an issue, sprint is **not** closed regardless of NotebookLM verdict.

**Inflation pattern**: NotebookLM defaults to severity-ranked tables with ≥1 🔴 Critical entry per debrief. Discount one severity level mentally — if everything is Critical, nothing is.

**What NotebookLM is good for**: surfacing forgotten cross-session context, structured debrief templates, paper citation lookup, ideation for Phase 1 brainstorming. Use as research aid, never as validation gate.

See `~/.Codex/skills/apollo-evolve/SKILL.md` for full discipline.

## Supervision mode (active 2026-05-07 onward)

User explicitly opted into supervision over autopilot. Rules:

1. **NEVER declare work complete without mechanical verification AND raw output shown to user.** "Tests pass" is not proof — paste the test runner output. "Deploy succeeded" is not proof — paste `launchctl print` state. "Bug closed" is not proof — paste the journal/runtime_metrics diff that demonstrates the fix.
2. **User is the gatekeeper, not the AI, not NotebookLM.** Present evidence, let the user draw conclusions. Do not pre-conclude on the user's behalf.
3. **Show commands before running them on irreversible/shared state** (deploy, restart daemon, modify production config). Wait for explicit go-ahead.
4. **Prefer "preliminary" over "closed"** when sample size is small or evidence indirect. Reserve "closed" for outcomes verified in production with N≥500 events or equivalent stress signal.
5. **Surface discrepancies, don't paper over them.** If NotebookLM says X and prod metrics say Y, report both — don't pick the prettier one.
6. **No celebratory summaries.** End-of-task message lists what was changed and what remains uncertain. Skip the victory lap.

## Project Overview

**apollo-silicon-reactor** (formerly `apollo-optimizer`) is a macOS system optimization daemon written in Rust (edition 2021) for Apple Silicon M1 8GB baseline. See `README.md` for full description, qualities, and academic foundation.

### Three Binaries

1. **apollo-optimizer** (CLI) — `src/main.rs`. One-off commands: `snapshot`, `optimize`, `clean`, `turbo`, `daemon`, `startup`, `llm`, `restore`.
2. **apollo-optimizerd** (Daemon) — `src/bin/apollo-optimizerd/main.rs`. Long-running. Unix socket: `/var/run/apollo-optimizer.sock` (root) or `/tmp/apollo-optimizer.sock`. State under `/var/lib/apollo/` (root) or `/tmp/`.
3. **apollo-optimizerctl** (Client) — `src/bin/apollo-optimizerctl/main.rs`. CLI + TUI dashboard.

## Build & Development Commands

```bash
# Build — ALWAYS through the hardware profile, never bare `cargo build --release`
source scripts/hardware-build-profile.sh
cargo build --workspace --bins --release "${APOLLO_CARGO_FEATURE_ARGS[@]}"
# binaries land in $APOLLO_RELEASE_DIR, not target/release
```

**Why this matters:** `Cargo.toml` has `default = []`, and
`scripts/hardware-build-profile.sh` adds `--features adaptive-multicore` on
every arm64 Darwin host plus its own `CARGO_TARGET_DIR`. A bare
`cargo build --release` produces a **sequential** binary with no rayon and no
worker QoS. Deploying it to a host that expects `adaptive-multicore` makes
`parallel_expected_profile != parallel_compiled_profile`, which fails
`profile_matches` and blocks the Value scheduler, Reflex and WebFlow with
`expected-profile-mismatch` — Apollo observes but refuses to act. It also
costs cycle p95, so a wrongly built binary silently invalidates any
before/after performance comparison. Observed 2026-08-17: several manual
deploys shipped `sequential` and the resulting p95 delta was mistaken for a
regression in application code.

Prefer `./scripts/apollo-deploy-gate.sh`, which sources the profile itself.

```bash
# Run from source
cargo run -- snapshot --output system_snapshot.json
cargo run --bin apollo-optimizerd -- daemon --profile balanced-root
cargo run --bin apollo-optimizerctl -- status

# Code style
cargo fmt --all
cargo clippy --all-targets

# Tests
cargo test                                    # All tests
cargo test --doc                              # Doctests only
cargo test my_test_name                       # Filter by substring
cargo test --lib                              # Library only
cargo test --bin apollo-optimizerd            # Specific binary
```

**Notes:**
- `.cargo/config.toml` enables `-C target-cpu=apple-a14` (portable M1/M4) and LTO for release builds
- Avoid running multiple `cargo` commands concurrently (shared `target/` directory)
- Release builds use `panic=abort`

## Installation & Deployment

```bash
# Install as root daemon
sudo ./scripts/install-root-daemon.sh

# Guarded deploy (3-gate: test-diff, pre-snap, post-90s sanity ≥87 AIS)
./scripts/apollo-deploy-gate.sh

# Uninstall + restore
sudo ./scripts/uninstall-root-daemon.sh
```

**Best practice:** Build as your user, then run produced binaries as root (via launchd or `sudo`) rather than compiling as root.

**Deployment gotcha:** `sudo cp` preserves the linker-signed codesign. Do NOT use `python3 open().write()` — it strips the linker-signed flag and triggers Launch Constraint Violation. After replacing the binary, do `sudo launchctl bootout system/com.eduardocortez.systemoptimizerd && sudo launchctl bootstrap system /Library/LaunchDaemons/com.eduardocortez.systemoptimizerd.plist`. The deploy gate script does this correctly.

**launchctl label**: `com.eduardocortez.systemoptimizerd`. **Binary path**: `/usr/local/libexec/apollo-optimizerd`.

## Architecture

### Workspace layout

```
src/                              # Top-level CLI binary (apollo-optimizer)
src/bin/apollo-optimizerd/        # Root daemon — ~30 independent `tick` modules (Strangler Fig)
src/bin/apollo-optimizerctl/      # CLI client + TUI dashboard (4-10Hz differential rendering)
crates/apollo-engine/             # Cognitive engine library
  src/engine/                     # Decision logic, NARS, causal graph, scorer, ~150 modules
  tests/                          # Integration tests (level3_*)
scripts/                          # install/uninstall/deploy-gate
```

### Key engine modules (in `crates/apollo-engine/src/engine/`)

- **`safety.rs`** — Validates and enforces optimization constraints. Single source of truth for protected processes.
- **`decide_actions.rs`** — Decision logic. Wires PolicyScorer + Gate Tower + asymmetric override.
- **`execute_actions.rs`** — Applies optimizations (SIGSTOP, sysctl, jetsam tier). Attaches Rationale to journal.
- **`action_policy.rs`** — `PolicyScorer`, `PolicyFeature` trait, `Contribution { benefit, cost, uncertainty, hard_veto }`.
- **`shadow_evaluator.rs`** — Asymmetric scorer/gate cutover (±0.30 threshold, REJECT-only override).
- **`nars_belief.rs`** — Non-Axiomatic Reasoning (Pei Wang 2013) with adaptive drift threshold.
- **`causal_graph.rs`** — Causal honesty: external_blame discounts impact score by 0.30 (Pearl 2009).
- **`learned_state.rs`** — `LearnedState` unified persistence + `PolicyRollbackGuard` (Sutton 2018 §11.7).
- **`user_presence.rs`** — 3-tier idle/HID/sleep modulator with `CRITICAL_PRESSURE_BYPASS = 0.65`.
- **`lse_counters.rs`** — `pub static LSE_COUNTERS: LockFreeMetrics` (ARMv8.1 atomics, single instance — never construct local copies).
- **`audit_types.rs`** — `Rationale { action_class, trigger, evidence, expected_outcome }`.
- **`shadow_signals.rs`** — Lock-free static atomics for cross-module signal handoff.

### Data & State Files (root install)

Under `/var/lib/apollo/`:
- `runtime_metrics.json` — Current system + cognitive metrics (11 LSE counters end-to-end)
- `journal.jsonl` — Audit log of optimizations (every action carries a Rationale)
- `learned_state.json` — Unified persistence (hazard model, Kalman, NARS, OutcomeTracker, RollbackGuard)
- `governor_state.json` — Profile configuration state
- `profile_timeline.jsonl` — History of profile switches
- `wake_state.json` — Wake/sleep event tracking
- `frozen_state.json` — Currently frozen processes

Non-root instances use `/tmp` equivalents. Kill switch: `/var/run/apollo.disable` (presence pauses optimization).

## Code Style & Patterns

### Imports & Naming
- **Import grouping:** `std` → external crates → local crate (`crate::...` / `apollo_engine::...`)
- **Naming:** Types/traits/enums → `PascalCase`; functions/vars/modules → `snake_case`; constants → `UPPER_SNAKE_CASE`
- **Serialized strings:** explicit `kebab-case` (use `#[serde(rename_all = "kebab-case")]`)

### Error Handling
- Binaries: `fn main() -> anyhow::Result<()>` with `?` propagation
- Add context at boundaries: `anyhow::Context` (files, sockets, commands)
- In the daemon loop: best-effort handling — record/log error, keep system safe, continue
- Avoid `unwrap()`/`expect()` except for impossible invariants
- Mutex poisoning: recover via `lock().unwrap_or_else(|e| e.into_inner())`

### Types & Ownership
- Borrow (`&str`, `&[T]`) in hot paths; allocate only at boundaries (I/O, protocol, logs)
- Mutex-guarded sections must be short; drop guards before any syscall

### External Commands & Privilege
- Use `std::process::Command` (no shell)
- Never introduce interactive prompts in daemon code (if `sudo` is needed, use `sudo -n`)
- Be conservative with global state changes (Spotlight, sysctls, process signals)

### Unsafe & FFI
- Keep `unsafe` blocks small and localized; wrap behind safe helpers where possible
- Document non-obvious invariants (pointer ownership, sizes, lifetimes)

### Daemon Specifics
- No blocking I/O on the hot path; keep per-cycle work bounded
- Defensive cleanup on startup: if Apollo froze processes and crashed/restarted, unfreeze them
- Avoid high-frequency logging in tight loops (output ends up in launchd logs)
- Use structured JSON for machine-readable data where appropriate

## Key Safety Constraints

This code can: freeze/throttle processes (SIGSTOP/SIGCONT), toggle Spotlight (mdutil), write to `/var/*` as root, tune sysctls.

**Behavior must remain conservative.** Always validate actions against `safety.rs` before execution.

**Hard rules:**
- **Never freeze**: `kernel_task`, `launchd`, `WindowServer`, `Spotlight (mds)`, `configd`, `Antigravity`, `Codex`, `Brave/Chromium*` (breaks Brave IPC contract — 3 regression cycles), `rustc` / `cargo` during active builds
- **Build mode**: ≥2 active compilers → thresholds shift -8pp (more conservative)
- **Cascade bypass**: `user_presence_modulator` returns `1.0×` when `memory_pressure ≥ 0.65` — survival beats UX politeness
- **Asymmetric scorer**: PolicyScorer may BLOCK a gate-accept but NEVER override a gate-reject

## Unified Persistence Layer

All learned state persists in `learned_state.json` via `LearnedState` in `crates/apollo-engine/src/engine/learned_state.rs`.

**What's persisted:**
- Signal intelligence: hazard model, MPC, Kalman filters, learned zones, utility EMAs
- Outcome tracker: Bayesian weights, experience memory, co-occurrence graph, HRPO groups
- Specialist accuracy tracker: per-specialist EMA weights
- Policy rollback guard: shift records for auto-revert on quality drop

**Self-improvement:** Before each persist, `self_improve()` prunes stale co-occurrence entries, noisy weights, and caps experience memory at 300 records. Evaluates `PolicyRollbackGuard` and auto-restores `pre_value` for ZoneAlpha + RlBandUpper when quality < 0.35. After each restore, `validate()` clamps out-of-range values.

**Restore quality monitoring:** `RestoreQualityMonitor` tracks effectiveness for 50 cycles post-restore. If restored state is stale (quality < 0.55, warmup 60 cycles), zones reset to defaults.

**Adding a new component:** Add a `#[serde(default)]` field to `LearnedState`, populate in `collect()`, restore in `apply()`.

## LSE Counter Discipline

11 lock-free counters live in `pub static LSE_COUNTERS: LockFreeMetrics`. Producer = engine module bumps via `LSE_COUNTERS.inc_*()`. Consumer = `daemon_state.rs::sync_from_lockfree` copies into `RuntimeMetrics` for `runtime_metrics.json`.

**Silent telemetry-death pattern (Sprint 9 fix `4b13a39`):** Never construct local `LockFreeMetrics` instances. Always reference the global static: `let lf_metrics: &'static LockFreeMetrics = &LSE_COUNTERS;`. Local Arc copies silently increment forever but never reach `runtime_metrics.json`.

**Adding a new counter:** Add `AtomicU64` field to `LockFreeMetrics` + `inc_*` helper, mirror as `#[serde(default)] pub u64` field on `RuntimeMetrics`, wire copy in `sync_from_lockfree`, then bump from producer.

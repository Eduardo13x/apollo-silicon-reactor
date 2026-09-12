# Closed learning loop — execution spec

Base: `f1660bd` on `main`. Deployed daemon carries `eacd33b`, so the two newest
commits are not live yet.

This is an execution document. Phases 1 and 2 of
`2026-09-11-closed-learning-loop.md` are done and wired; what follows is what
remains, in dependency order. Read that spec first for the component map.

---

## How to work here

These are not style preferences. Each one is a mistake that was made in this
campaign and cost real time.

**Build only through the hardware profile, and only from bash.**

```bash
bash -lc 'export PATH="$HOME/.cargo/bin:$PATH"; export CARGO_INCREMENTAL=0
  cd <repo>; source scripts/hardware-build-profile.sh
  cargo test --workspace "${APOLLO_CARGO_FEATURE_ARGS[@]}"'
```

`scripts/hardware-build-profile.sh:5` derives its own location from
`${BASH_SOURCE[0]}`, which is empty in zsh. Sourced from zsh it resolves one
directory too high and builds into a sibling `target/` the deploy never reads.
`CARGO_INCREMENTAL=0` is required because the repo lives under `~/Documents`,
which is an iCloud Drive FileProvider domain; cargo's incremental session
directories get moved under `rustc` and the build dies with `failed to create
dependency graph`. Both are known and unfixed — see "Tooling" below.

**A function with no caller is not a fix.** This was the single most common
failure here: correct code, complete unit tests, zero consumers, production
unchanged. Before claiming any phase complete:

```bash
grep -rn "<NewSymbol>" --include="*.rs" src crates | grep -v "<its own file>" | wc -l
```

If that is `0`, the work is not done. Every new type also needs a **seam test**
— one that exercises the path from producer to consumer, not the unit in
isolation.

**Mutation-check every new test.** Revert the production change, confirm the
test fails with the message you wrote, restore. A test that passes both ways
is decoration. Do this only on committed work so a bad revert cannot destroy
anything.

**Verify and commit as separate commands.** Never chain
`cargo test && git commit`. Two commits in this campaign claimed passing
suites that had not passed.

**Do not trust a dashboard label.** `markov_prewarm_blocker` reported
`resource-gate` while `markov_resource_gate_detail` said `continuity`. Read
the detail field and the producing code, not the rendered string.

**Never widen a test bound to silence a flake.** If a wall-clock assertion
fails under parallel load, change the statistic (a floor over N attempts), not
the threshold. Production thresholds get pinned behaviourally in their own
test so a test-side change can never drift them.

**Deploys are run by the operator.** Never run `apollo-deploy-gate.sh`
yourself. Hand back a clean tree and say what to run.

---

## Phase 3 — bind canary arms to receipts that exist

**This blocks phases 4 and 5.** Causal credit computed on an inferred receipt
measures the inference.

### The defect, measured

`src/bin/apollo-optimizerd/main.rs:9246` (the `if is_treatment` block opens at `:9239`):

```rust
let terminal = if is_treatment {
    if family == ActuatorFamily::InteractionQos {
        ArmTerminalState::AppliedAndReverted
    } else {
        ArmTerminalState::AppliedNoRevertNeeded
    }
} else {
    ArmTerminalState::WithheldByHoldout
};
```

The terminal state of a treatment arm is derived from the **kind of action**,
not from anything observed. If a QoS lease was blocked downstream, failed, or
was never released, the pair still closes as a clean applied-and-reverted
treatment, and that becomes causal evidence.

### What makes it small

The real receipt already travels with the episode. It is one field away:

- `decision_ledger.rs:281` — `DecisionEnvelope.receipt: Option<ExecutionReceipt>`
- `decision_ledger.rs:235` — `ExecutionReceipt { receipt_id, disposition, observed_cycle, attribution, detail }`
- `decision_ledger.rs:224` — `ExecutionDisposition { Applied, Blocked, Failed, NoOp, Reverted }`
- `decision_ledger.rs:286` — `ResolvedDecisionEpisode { id, lifecycle, settled_cycle, authority_eligible, envelope }`

The canary reaches the arm through `canary.arm_for_ledger_id(sample.decision_id)`
at `main.rs:9219`. The sample is a resolved episode; its envelope carries the
receipt. Nobody reads it.

### Contract

Derive the terminal state from observed dispositions. Nothing else may produce
one.

| Observed | Terminal state |
| --- | --- |
| `Applied`, then a later `Reverted` for the same decision | `AppliedAndReverted` |
| `Applied`, and the catalog says the action needs no revert | `AppliedNoRevertNeeded` |
| `Blocked`, `Failed`, `NoOp` | **censored** — not a treatment arm, no credit |
| receipt absent | **censored** |
| control arm with any applied receipt | **censored** — the holdout did not hold |

Censoring is not failure. A censored arm leaves the hypothesis and its evidence
intact, exactly as `PairDisposition::Defer` does — see
`microexperiment_lab.rs`, `penalizes_candidate()`. Add a counter for censored
arms by cause and publish it; a silent censor is indistinguishable from a
machine with no opportunities.

`AppliedNoRevertNeeded` needs a real basis, not a family check. Either the
action catalog declares reversibility per action, or the arm waits for a
`Reverted` receipt. Do not keep "InteractionQos means it reverted" under a new
name.

### Tests (RED first, then the fix)

- Treatment with `Applied` + `Reverted` → `AppliedAndReverted`.
- Treatment with `Applied` only, action needs revert, revert never observed →
  censored, not credited.
- Treatment with `Blocked` / `Failed` / `NoOp` → censored, distinct counter each.
- Missing receipt → censored; no terminal is fabricated.
- Control arm that turns out to carry an applied receipt → censored.
- A censored arm does not decrement or penalize its candidate.
- Seam test: drive a resolved episode through the real daemon path and assert
  the terminal state came from the receipt. A unit test on the mapping function
  does not prove the daemon calls it.

### Files

`src/bin/apollo-optimizerd/main.rs` (the `~9219-9256` region only),
`crates/apollo-engine/src/engine/exploration_pair.rs`,
`crates/apollo-engine/src/engine/micro_canary.rs`,
`crates/apollo-engine/src/engine/decision_ledger.rs` if a lookup helper is
genuinely missing, plus their tests.

---

## Phase 4 — ClosedLoopRate

Do not start before phase 3 is green and wired.

### Definition

```
denominator = settled experiments with sufficient causal confidence,
              each linked to a real receipt
numerator   = those same experiment ids for which a later decision
              provably ranked differently because of that evidence
```

Rules that are not negotiable:

- **No eligible episodes means `undefined`, never `0`.** A machine with nothing
  to learn from has not failed to learn.
- The numerator is proven by linking a **later `DecisionId`** whose ranking
  changed, not by querying whether a bias exists. Record which model revision
  changed and which decision consumed it.
- Nothing here may raise AIS.

### Required counters

`HypothesesGenerated`, `HypothesesEligible`, `ExperimentsOpened`,
`ExperimentsSettled`, `CausalCreditsIssued`, `PolicyUpdates`,
`FutureDecisionsChanged` — each derived from the ledger, each reconciling the
way `OpportunityAudit::reconciles()` does. Add the equivalent assertion where
they are published.

---

## Phase 5 — replay before any activation

Reuse or build a Decision Ledger replay. Run historical decisions under old and
new policy and report: additional actions, vetoes, deferrals, regressions,
estimated utility, false positives, CPU cost, decision p95.

**Do not enable real actuation if there is a significant regression.** The
canary intent stays as the operator set it; an explicit `Off` must survive a
restart. No new destructive actuators.

The success criterion for the whole campaign is one reconstructible path:
observation → hypothesis → eligible candidate → micro-canary → actuation →
measured outcome → settled experiment → causal credit → model update → a later
decision that differs — all of it rebuildable from the ledger by id.

---

## Secondary work

### C7 — media evidence (blocked, do not guess)

`continuity.rs:164` — `media_active_from_signals` currently ignores
`_output_device_running` and trusts `playback_moving`
(`coreaudiod` CPU ≥ 1.0%). That threshold was measured on **`BuiltInSpeakerDevice`
only** (2.5–3.3% playing, 0.00% idle, 2026-08-23). Nobody has measured
Bluetooth or USB output, where mixing work may sit elsewhere.

The operator was asked for that measurement and has not supplied it. **Do not
implement `MediaEvidence { Active, Quiet, Unknown }` without it.** Applying the
conservative rule blindly returns everything to `Unknown` → protected → the
original bug, in which a Brave tab holding an idle audio device parked
continuity in `Protected` for 98 consecutive cycles and switched off the
speculation that Markov prewarm needs.

### Tooling

Both are real and unfixed:

1. `scripts/hardware-build-profile.sh:5` is not zsh-safe (see above). Fall back
   to `$0` when `BASH_SOURCE` is unset, without changing the bash path the
   deploy gate depends on.
2. `CARGO_TARGET_DIR` resolves inside `~/Documents`, which iCloud syncs. Moving
   it outside is the operator's call — it changes the script the gate depends
   on and costs a full rebuild. Ask before doing it.

### Open question — 1833 boosts pushed, 0 applied

Measured over 1544 cycles on a 14-minute-old daemon. Every action emits through
`ActionAccumulator::push_raw` (`actions_pushed_raw_total 1906` = 1833 boost + 56
throttle + 17 sysctl; the typed constructors have no callers). What accounts
for the rest is unknown: `hard_protected_boost_skipped_total 72`,
`qos_blocked_count 251`, `reflex_protected_blocked_total 147`,
`world_model_utility_vetoes_total 49` do not come close. Needs
`/var/lib/apollo/journal.jsonl`, which needs sudo, which means the operator.

### Rest of C8 — deliberately not done

The 10 s checkpoint coalescing window, `CheckpointAck`, and the dashboard
fields have no counterexample behind them. Delaying a terminal write on a hunch
is not an improvement. Leave them until something measured asks for them.

---

## Non-goals

No dashboard counter, simulated outcome, GPU usage or source-volume change may
move AIS. Do not lower a maturity or trust threshold to make a number look
better; if models stay `immature`, find out why. Do not relax Continuity to
raise the action count. Where the evidence is ambiguous the order is
`shadow > defer > act`.

`CLAUDE.md` supervision rules apply throughout: mechanical verification with
raw output shown, "preliminary" over "closed" below N≥500 events, and
discrepancies surfaced rather than reconciled.

## Definition of done per phase

Compile, full suite, clippy, `cargo fmt`, consumer count > 0 for every new
symbol, mutation check on every new test, raw output pasted. Then hand back a
clean tree for the operator to deploy.

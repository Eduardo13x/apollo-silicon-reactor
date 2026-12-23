//! The documented "Never freeze" list is a contract, not a comment.
//!
//! `CLAUDE.md` states, under Key Safety Constraints:
//!
//! > **Never freeze**: `kernel_task`, `launchd`, `WindowServer`,
//! > `Spotlight (mds)`, `configd`, `Antigravity`, `Claude`,
//! > `Brave/Chromium*`, `rustc` / `cargo` during active builds
//!
//! Nothing enforced it. Measured 2026-09-05 against
//! `classify_protection_canonical` with the real embedded seed policy and
//! `is_interactive = false` — the state of a CLI inside a terminal, where the
//! window belongs to the terminal and not to the process:
//!
//! ```text
//! claude       -> Unprotected      Antigravity -> Unprotected
//! rustc        -> Unprotected      cargo       -> Unprotected
//! WindowServer -> Unconditional
//! ```
//!
//! Four of the documented entries were unprotected. The seed carried
//! `claude.exe` — a Windows binary name in a macOS policy — and no
//! `Antigravity` at all.
//!
//! This file exists so documentation and code cannot diverge in silence
//! again. If a name is removed from the seed or from the hard list, a test
//! here fails and names the entry.

use apollo_engine::engine::safety::{classify_protection_canonical, ProtectionLevel};

/// `build_active` is process-global. Integration tests in one binary share a
/// process and run in parallel, so the two tests that move the flag take turns.
/// Poisoning is irrelevant here — the guard protects a flag, not an invariant.
static BUILD_FLAG: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The seed the daemon actually embeds — not a fixture, the real file.
fn seed_protected_patterns() -> Vec<String> {
    let seed: serde_json::Value =
        serde_json::from_str(include_str!("../policy_clean.json")).expect("seed policy parses");
    seed["protected_patterns"]
        .as_array()
        .expect("protected_patterns is an array")
        .iter()
        .map(|v| v.as_str().expect("pattern is a string").to_string())
        .collect()
}

/// Process names as they appear in the kernel's process table on macOS, for
/// each entry of the documented list. `Spotlight (mds)` is documented by its
/// human name and runs as `mds`; `Claude` runs lowercase as `claude`.
const NEVER_FREEZE: &[(&str, &str)] = &[
    ("kernel_task", "kernel_task"),
    ("launchd", "launchd"),
    ("WindowServer", "WindowServer"),
    ("Spotlight (mds)", "mds"),
    ("configd", "configd"),
    ("Antigravity", "Antigravity"),
    ("Claude", "claude"),
];

#[test]
fn every_documented_never_freeze_entry_is_unconditionally_protected() {
    let patterns = seed_protected_patterns();
    let mut unprotected = Vec::new();
    for (documented, process_name) in NEVER_FREEZE {
        let level = classify_protection_canonical(process_name, &patterns, None, false);
        if level != ProtectionLevel::Unconditional {
            unprotected.push(format!(
                "{documented} (runs as {process_name:?}) -> {level:?}"
            ));
        }
    }
    assert!(
        unprotected.is_empty(),
        "CLAUDE.md lists these as \"Never freeze\" and the classifier disagrees:\n  {}",
        unprotected.join("\n  ")
    );
}

/// The documented protection must not depend on the process owning a window.
/// A CLI in a terminal never does, which is exactly how `claude` slipped
/// through: with `is_interactive = true` it reached only
/// `ConditionalForeground`, protected solely while in the foreground.
#[test]
fn never_freeze_protection_does_not_depend_on_having_a_window() {
    let patterns = seed_protected_patterns();
    for (documented, process_name) in NEVER_FREEZE {
        for is_interactive in [false, true] {
            assert_eq!(
                classify_protection_canonical(process_name, &patterns, None, is_interactive),
                ProtectionLevel::Unconditional,
                "{documented} lost unconditional protection at is_interactive={is_interactive}"
            );
        }
    }
}

/// A Windows binary name cannot protect a macOS process. `claude.exe` was in
/// the seed for as long as the entry existed, and matched nothing.
#[test]
fn the_seed_carries_no_windows_binary_names() {
    let patterns = seed_protected_patterns();
    let offenders: Vec<&String> = patterns
        .iter()
        .filter(|p| p.to_ascii_lowercase().ends_with(".exe"))
        .collect();
    assert!(
        offenders.is_empty(),
        "seed contains Windows binary names, which can never match a macOS process: {offenders:?}"
    );
}

/// The last clause of the documented list — `rustc` / `cargo` **during active
/// builds** — had no representation in code at all. `BuildTool` carried the
/// exact seven capabilities of `Normal`, so the class was a label.
///
/// The flag is process-global, so this test owns it: it is the only test in
/// this file that touches `shadow_signals`, and it restores the default before
/// returning.
#[test]
fn the_toolchain_cannot_be_frozen_while_a_build_runs() {
    use apollo_engine::engine::safety::can_freeze;
    use apollo_engine::engine::shadow_signals;

    let _serialized = BUILD_FLAG.lock().unwrap_or_else(|e| e.into_inner());

    // Names `build_tracker` counts as a build, and one that only looks like it.
    let toolchain = ["cargo", "rustc", "cargo-clippy", "rustc-1.77"];

    shadow_signals::set_build_active(false);
    for name in toolchain {
        assert!(
            can_freeze(name),
            "{name} must stay freezable when no build is running — the rule is \
             conditional, and an unconditional one would keep a stale cargo \
             daemon protected forever"
        );
    }

    shadow_signals::set_build_active(true);
    for name in toolchain {
        assert!(
            !can_freeze(name),
            "{name} is CLAUDE.md \"Never freeze ... during active builds\" and \
             the capability matrix still allows it"
        );
    }
    assert!(
        can_freeze("supercargo"),
        "the toolchain predicate must be exact, not a substring — a build must \
         not confer protection on every process whose name contains \"cargo\""
    );

    shadow_signals::set_build_active(false);
}

/// The trigger and the rule must agree: every process name that makes the
/// tracker declare a build must be a name the freeze rule protects. Otherwise
/// the daemon can enter "build active" because of a process it will happily
/// SIGSTOP a moment later.
#[test]
fn whatever_declares_a_build_is_a_process_the_build_rule_protects() {
    use apollo_engine::engine::build_tracker::BuildTracker;
    use apollo_engine::engine::safety::{can_freeze, is_build_toolchain};
    use apollo_engine::engine::shadow_signals;

    let _serialized = BUILD_FLAG.lock().unwrap_or_else(|e| e.into_inner());

    for name in [
        "cargo",
        "rustc",
        "cargo-nextest",
        "rustc-1.77",
        "supercargo",
        "Antigravity",
        "zsh",
    ] {
        let mut tracker = BuildTracker::new();
        tracker.tick(&[(70_001, name)]);
        if !tracker.build_active {
            continue;
        }
        assert!(
            is_build_toolchain(name),
            "{name} put the tracker into build_active but the freeze rule does \
             not recognise it as toolchain"
        );
        assert!(
            !can_freeze(name),
            "{name} declared the build and is still freezable during it"
        );
    }

    shadow_signals::set_build_active(false);
}

/// A throttle that changes nothing must say which nothing it was.
///
/// `MachQoSManager::set_tier` converts a task-policy syscall failure into
/// `success: true, mutated: false` to preserve a legacy contract, which makes
/// it indistinguishable from "the process was already in this tier". The
/// throttle arm of `execute_actions` used that wrapper, and three weeks of
/// production shows the cost: 1535 of 2854 journal entries were
/// `success:false, before:null, after:null` — 635 on one pid, 560 on another —
/// with no way to tell a re-issued loop from a broken syscall.
///
/// The audited call keeps the four cases apart. The guarded variant also
/// revalidates the process identity before the syscall, closing the PID-reuse
/// window between the throttle arm's initial check and actuation.
#[test]
fn the_throttle_path_records_which_outcome_it_hit() {
    let src = include_str!("../src/engine/execute_actions.rs");
    // Anchored on a line unique to the execution arm; the bare pattern
    // `RootAction::ThrottleProcess {` also appears in earlier match arms that
    // only classify actions.
    let arm = src
        .find("let mut throttle_disposition = None;")
        .expect("the throttle arm must track its disposition");
    let tail = &src[arm..];
    let audited = tail
        .find("set_tier_audited_if(")
        .expect("the throttle arm must use the identity-guarded audited call");
    let end = tail.find("RootAction::FreezeProcess").unwrap_or(tail.len());
    assert!(
        audited < end,
        "set_tier_audited_if must sit inside the throttle arm"
    );
    assert!(
        tail[audited..end].contains("ProcessIdentity::verify(*pid, None, *start_sec, *start_usec)"),
        "the audited throttle call must revalidate the PID birth before the syscall"
    );
    assert!(
        !tail[..end].contains("mgr.set_tier("),
        "the throttle arm must not use the legacy wrapper that hides syscall failures"
    );
    for detail in [
        "already-in-tier",
        "task-policy-blocked",
        "task-policy-failed",
    ] {
        assert!(
            tail[..end].contains(detail),
            "the throttle arm must be able to report {detail}"
        );
    }
}

/// All four binaries of the atomic deploy circuit protect themselves.
///
/// `apollo-web-bridge` and `apollo-context-agent` are neither superstrings nor
/// substrings of the names the hard list carried, so neither was covered. It
/// stayed invisible because the throttle actuator was broken: 560 of the 1535
/// throttles in three weeks of journal targeted `apollo-web-bridge` and every
/// one of them failed. Repairing the actuator without this turns those 560
/// into 560 successful self-inflicted demotions.
#[test]
fn every_binary_of_the_deploy_circuit_protects_itself() {
    use apollo_engine::engine::safety::freeze_is_permitted;
    for name in [
        "apollo-optimizerd",
        "apollo-optimizerctl",
        "apollo-web-bridge",
        "apollo-context-agent",
    ] {
        assert!(
            freeze_is_permitted(name, &[], None).is_err(),
            "{name} ships in the same atomic deploy and must not be actionable"
        );
    }
}

/// The canary's persisted intent has to be read at boot and written at the
/// switch, or the module is a file nobody consults.
///
/// The daemon builds the canary with `new_disabled` every boot — correctly, so
/// that a binary merely containing the micro-canary is indistinguishable from
/// the baseline. Nothing recorded the operator's decision to lift that, so a
/// restart withdrew it, and a deploy is a restart: shipping the code the
/// experiment was meant to measure turned the experiment off.
#[test]
fn the_canary_intent_is_read_at_boot_and_written_at_the_switch() {
    let boot = include_str!("../../../src/bin/apollo-optimizerd/main.rs");
    assert!(
        boot.contains("canary_intent::load_intent"),
        "startup must consult the recorded intent"
    );
    assert!(
        boot.contains("enables_at_boot"),
        "only an explicit On may lift the disabled default"
    );

    let switch = include_str!("../../../src/bin/apollo-optimizerd/socket_handler.rs");
    let toggle = switch
        .find("DaemonRequest::SetCanaryEnabled")
        .expect("the switch exists");
    let store = switch[toggle..]
        .find("canary_intent::store_intent")
        .expect("the switch must record the instruction");
    let next_arm = switch[toggle..]
        .find("DaemonRequest::ArmCanaryBurst")
        .unwrap_or(switch.len() - toggle);
    assert!(
        store < next_arm,
        "the write must sit inside the SetCanaryEnabled arm"
    );

    // And both routes that start the canary have to hand it a declared
    // experiment, or `offer_with_stratum` refuses every opportunity and the
    // operator's `on` is a switch wired to nothing.
    assert!(
        boot.contains("canary_intent::ensure_experiment"),
        "startup must restore the declared experiment"
    );
    assert!(
        boot.contains("canary.declare_intent"),
        "and hand it to the producer"
    );
    let declared = switch[toggle..]
        .find("canary_intent::ensure_experiment")
        .expect("the switch must declare an experiment before enabling");
    assert!(
        declared < next_arm,
        "the declaration must sit inside the SetCanaryEnabled arm"
    );
}

/// The Survival counters must reach an operator, and the canary must publish
/// what was asked of it next to what it is doing.
///
/// `submitted_total`, `dropped_total`, `stale_total` and `pending_simulation`
/// were computed on every tick and read by nobody — they carried a dead-code
/// warning rather than answering the one question this branch is about, which
/// is whether a closed scar ever produces a result. And `canary_enabled` said
/// what the canary is doing without ever saying what was asked of it, so an
/// instruction withdrawn by a restart looked identical to one never given.
#[test]
fn survival_and_canary_state_reach_the_metrics() {
    let published = include_str!("../src/engine/types.rs");
    for field in [
        "survival_simulations_submitted_total",
        "survival_simulations_dropped_total",
        "survival_simulations_stale_total",
        "survival_simulation_pending",
        "canary_intent",
        "canary_operator_intent",
    ] {
        assert!(
            published.contains(field),
            "{field} must exist on RuntimeMetrics"
        );
    }

    let daemon = include_str!("../../../src/bin/apollo-optimizerd/main.rs");
    for wiring in [
        "m.metrics.survival_simulations_submitted_total",
        "m.metrics.survival_simulations_stale_total",
        "m.metrics.survival_simulation_pending",
        // The operator's switch. The experiment's own identity is published by
        // the canary, asserted below: publishing one string for both is what
        // made `intent unset` mean either "nobody enabled it" or "it never
        // said what it was for".
        "m.metrics.canary_operator_intent",
    ] {
        assert!(
            daemon.contains(wiring),
            "{wiring} must be populated, or the field is a declaration"
        );
    }

    let canary = include_str!("../src/engine/micro_canary.rs");
    assert!(
        canary.contains("out.canary_intent ="),
        "the experiment's identity must travel with the counters it produced"
    );
}

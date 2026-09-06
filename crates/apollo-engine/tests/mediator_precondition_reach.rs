//! `PreCondition::require_not_protected` promises a protection veto. Three
//! production call sites set it — `daemon_chromium_tick` twice and
//! `daemon_resource_interrupt_tick` once — and not one of them is a SigStop:
//!
//! ```text
//! daemon_chromium_tick.rs:472          Effect::SetMachPolicy { Background }
//! daemon_chromium_tick.rs:652          Effect::PurgeHint
//! daemon_resource_interrupt_tick:229   Effect::SetMachPolicy { Background }
//! ```
//!
//! F0 taught `mediate()` to read the field but only inside
//! `if let Effect::SigStop`. The only production producer of a SigStop effect
//! (`execute_actions.rs:1188`) builds its PreCondition with
//! `..Default::default()`, so `require_not_protected` is false there. The
//! branch therefore never runs, and the three callers that ask for the veto
//! are exactly as unprotected as before the fix.
//!
//! Demotion and purge are the *sanctioned* actions for a Chromium renderer —
//! containment is "observe, attribute, demote, hint" — so the freeze oracle is
//! the wrong question for them. `InterventionPolicy` already carries
//! `allow_priority_demote` and `allow_purge_hint`, both of which had zero
//! callers.

use apollo_engine::engine::mediator::{effect_is_denied_for, Effect, MachPolicyKind};

fn demote(pid: u32) -> Effect {
    Effect::SetMachPolicy {
        pid,
        start_sec: 0,
        policy: MachPolicyKind::Background,
    }
}

fn promote(pid: u32) -> Effect {
    Effect::SetMachPolicy {
        pid,
        start_sec: 0,
        policy: MachPolicyKind::UserInteractive,
    }
}

fn purge(pid: u32) -> Effect {
    Effect::PurgeHint {
        pid,
        start_sec: 0,
        target_bytes: 0,
    }
}

/// The shapes the three real callers send. Before this contract the veto ran
/// only for SigStop, so all three passed unchecked.
#[test]
fn the_veto_covers_the_shapes_the_callers_actually_send() {
    for (label, effect) in [("demote", demote(70_010)), ("purge", purge(70_010))] {
        assert!(
            effect_is_denied_for(&effect, "WindowServer"),
            "{label} on a ProtectedSystem target must be vetoed"
        );
    }
}

/// B.6 containment depends on demote and hint staying available for Chromium.
/// A veto built on the freeze oracle would ban the sanctioned action along
/// with the forbidden one.
#[test]
fn containment_actions_survive_the_veto_for_chromium() {
    for name in ["Brave Helper (Renderer)", "Helium Helper"] {
        assert!(
            !effect_is_denied_for(&demote(70_011), name),
            "{name}: demotion is the sanctioned containment action"
        );
        assert!(
            !effect_is_denied_for(&purge(70_011), name),
            "{name}: purge hint is the sanctioned containment action"
        );
        assert!(
            effect_is_denied_for(
                &Effect::SigStop {
                    pid: 70_011,
                    start_sec: 0
                },
                name
            ),
            "{name}: SIGSTOP breaks the IPC contract and must stay vetoed"
        );
    }
}

/// Acceleration can only help, so promotion is never a damaging effect.
#[test]
fn promotion_is_not_a_damaging_effect() {
    assert!(!effect_is_denied_for(&promote(70_012), "WindowServer"));
    assert!(!effect_is_denied_for(&promote(70_012), "coreaudiod"));
}

/// The seam: `mediate` must route through the function these tests exercise,
/// or the contract holds only for the tests. Same shape as
/// `freeze_mediation_contract`.
#[test]
fn mediate_routes_through_the_veto() {
    let src = include_str!("../src/engine/mediator.rs");
    let guard = src
        .find("if precondition.require_not_protected")
        .expect("mediate must read the flag");
    let call = src
        .find("damaging_effect_veto(effect)")
        .expect("mediate must ask damaging_effect_veto");
    assert!(
        call > guard,
        "the veto call must sit inside the require_not_protected branch"
    );
    let dispatch = src
        .find("let result = effector.apply(effect);")
        .expect("mediate must dispatch");
    assert!(call < dispatch, "the veto must run before dispatch");
}

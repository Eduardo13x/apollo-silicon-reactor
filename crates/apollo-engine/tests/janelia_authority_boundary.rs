//! J8 — the authority boundary holds, and the promotion path still works.
//!
//! User's #7/#8: nothing in `execute_actions` / `ActionAccumulator` imports
//! the Janelia runtime or a shadow proposal. User's #15/#16: a Janelia-named
//! hypothesis reaches `ExperimentIntent::declare` and `offer_with_stratum`
//! with the same gates as any other declaration; control/treatment stay
//! real `ArmDecision`s. User's #17 lives as `compile_fail` doctests on
//! `janelia_proposal` / `janelia_evaluation`.

use apollo_engine::engine::exploration_scheduler::{ActionClass, ExplorationArm};
use apollo_engine::engine::micro_canary::{
    opaque_stratum_hash, ArmDecision, ExpectedEffect, ExperimentIntent, MicroCanary,
};
use apollo_engine::engine::telemetry_medallion::ActuatorFamily;

fn production_lines(src: &str) -> impl Iterator<Item = &str> {
    src.lines().filter(|line| {
        let trimmed = line.trim();
        !trimmed.starts_with("//")
    })
}

fn asserts_no_janelia_authority_import(src: &str, file: &str) {
    for line in production_lines(src) {
        let lower = line.to_ascii_lowercase();
        assert!(
            !lower.contains("janelia"),
            "{file} must not mention Janelia in a non-comment line: {line}"
        );
    }
}

/// User's #7, #8: the zero-consumer check that is supposed to stay zero.
#[test]
fn execute_actions_and_the_accumulator_do_not_import_janelia() {
    asserts_no_janelia_authority_import(
        include_str!("../src/engine/execute_actions.rs"),
        "execute_actions.rs",
    );
    asserts_no_janelia_authority_import(
        include_str!("../src/engine/action_accumulator.rs"),
        "action_accumulator.rs",
    );
}

/// User's #15: a Janelia-originated hypothesis is still just an
/// `ExperimentIntent`. Without `declare`, `offer_with_stratum` refuses.
#[test]
fn a_janelia_named_hypothesis_cannot_run_without_declare() {
    let mut canary = MicroCanary::new(1);
    canary.enable();
    canary.arm_burst(2, 0);
    let stratum = opaque_stratum_hash(&["janelia-shadow", "standard"]);
    let offer = canary.offer_with_stratum(
        ActuatorFamily::InteractionQos,
        ActionClass::InteractionForeground,
        ExplorationArm::InteractionQosStandard,
        "interaction_qos:foreground@standard",
        stratum,
        1,
        0,
    );
    assert_eq!(offer, ArmDecision::Proceed);
    assert_eq!(canary.metrics().refused_no_intent, 1);
    assert_eq!(canary.metrics().sampled, 0);
}

/// User's #15, #16: once declared, the same gates sample a real control /
/// treatment pair. Neither arm is a Janelia evaluation, a synthetic
/// baseline, or a manufactured `ObservedOutcome`.
#[test]
fn a_declared_janelia_hypothesis_is_gated_like_any_other_experiment() {
    let intent = ExperimentIntent::declare(
        "janelia-shadow-hypothesis",
        "Janelia's observational recommendation predicted a pressure change; \
         a real MicroCanary pair is the only way to test that claim",
        "the eligible actuation the caller was about to perform",
        ExpectedEffect::Increase,
        "medallion system utility over the arm window, in micros",
        "the paired control arm: an equivalent opportunity with the action withheld",
        32,
        0.95,
        &["safety.rs veto", "the operator kill switch"],
        &["memory_pressure", "user_presence"],
    )
    .expect("a complete Janelia-named declaration is still a declaration");

    let mut canary = MicroCanary::new(1);
    canary.enable();
    canary.declare_intent(intent);
    canary.arm_burst(2, 0);
    let stratum = opaque_stratum_hash(&["janelia-shadow", "standard"]);
    let first = canary.offer_with_stratum(
        ActuatorFamily::InteractionQos,
        ActionClass::InteractionForeground,
        ExplorationArm::InteractionQosStandard,
        "interaction_qos:foreground@standard",
        stratum,
        1,
        0,
    );
    let second = canary.offer_with_stratum(
        ActuatorFamily::InteractionQos,
        ActionClass::InteractionForeground,
        ExplorationArm::InteractionQosStandard,
        "interaction_qos:foreground@standard",
        stratum,
        1,
        1,
    );
    assert_ne!(
        first,
        ArmDecision::Proceed,
        "burst must sample the first arm"
    );
    assert_ne!(
        second,
        ArmDecision::Proceed,
        "burst must sample the complement"
    );
    let first_treatment = matches!(first, ArmDecision::Treatment { .. });
    let second_treatment = matches!(second, ArmDecision::Treatment { .. });
    assert_ne!(
        first_treatment, second_treatment,
        "control and treatment stay a pair, not two treatments"
    );
    assert!(
        matches!(first, ArmDecision::Treatment { .. })
            || matches!(first, ArmDecision::WithholdAsControl { .. })
    );
    assert!(
        matches!(second, ArmDecision::Treatment { .. })
            || matches!(second, ArmDecision::WithholdAsControl { .. })
    );
}

/// `micro_canary.rs` has no Janelia vocabulary. A special-case for a
/// Janelia-named hypothesis would have to live there.
#[test]
fn micro_canary_does_not_special_case_janelia() {
    let src = include_str!("../src/engine/micro_canary.rs");
    let production = src
        .split("#[cfg(test)]")
        .next()
        .expect("production source precedes tests");
    assert!(
        !production.to_ascii_lowercase().contains("janelia"),
        "micro_canary must not special-case a Janelia-named hypothesis"
    );
}

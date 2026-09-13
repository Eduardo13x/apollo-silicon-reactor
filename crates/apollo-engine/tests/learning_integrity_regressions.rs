use apollo_engine::engine::exploration_scheduler::{ActionClass, ExplorationArm};
use apollo_engine::engine::micro_canary::{ArmDecision, ExperimentIntent, MicroCanary};
use apollo_engine::engine::microexperiment_lab::{
    OpportunityAudit, PairDisposition, PairGateBlocker, PairGates,
};
use apollo_engine::engine::telemetry_medallion::ActuatorFamily;

#[test]
fn complementary_arm_requires_matching_class_arm_and_live_horizon() {
    for (class, arm, cycle) in [
        (
            ActionClass::BoostBackground,
            ExplorationArm::MarkovCacheOnly,
            2,
        ),
        (
            ActionClass::MarkovPredictedApp,
            ExplorationArm::BoostOmission,
            2,
        ),
        (
            ActionClass::MarkovPredictedApp,
            ExplorationArm::MarkovCacheOnly,
            10_000,
        ),
    ] {
        let mut canary = MicroCanary::new(19);
        canary.declare_intent(ExperimentIntent::standing().expect("standing declaration"));
        canary.arm_burst(1, 1);
        let key = "markov_prewarm:predicted_app@cache_only";
        assert_ne!(
            canary.offer_with_stratum(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                key,
                7,
                1,
                1
            ),
            ArmDecision::Proceed
        );
        assert_eq!(
            canary.offer_with_stratum(ActuatorFamily::MarkovPrewarm, class, arm, key, 7, 1, cycle),
            ArmDecision::Proceed
        );
    }
}

#[test]
fn legacy_prior_preserves_relative_frequency_with_total_mass_four() {
    use apollo_engine::engine::focus_markov::FocusMarkov;
    let path = std::env::temp_dir().join(format!(
        "apollo-prior-regression-{}.json",
        std::process::id()
    ));
    let body = serde_json::json!({"prewarm_calibration_schema": 2,
    "total_transitions": 1010, "transitions": {"Editor": {
        "Terminal": {"count":1000, "total_dwell_secs":5000.0},
        "Browser": {"count":10, "total_dwell_secs":50.0}
    }}});
    std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
    let tracker = FocusMarkov::new(path.clone());
    let prediction = tracker.predict("Editor").unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(prediction.probability > 0.98);
}

/// `open0` with `would` in the thousands is not an answer, it is the absence
/// of one. These three refusals have three different owners - a person who
/// has not opted in, a machine that is busy, and an idea that is unsafe - and
/// the Lab reported all of them as the same silence.
#[test]
fn a_refused_opportunity_says_which_kind_of_refusal_it_was() {
    assert_eq!(
        PairGateBlocker::OperatorOptInRequired.disposition(),
        PairDisposition::ShadowOnly,
        "nobody having enabled the canary is not a property of the experiment"
    );
    assert_eq!(
        PairGateBlocker::ContinuityProtected.disposition(),
        PairDisposition::Defer,
        "Continuity protecting a live session is a moment, not a verdict"
    );
    assert_eq!(
        PairGateBlocker::InheritedSafety.disposition(),
        PairDisposition::Veto,
        "an intervention judged unsafe does not become safe by waiting"
    );
    assert_ne!(
        PairGateBlocker::ContinuityProtected.disposition(),
        PairGateBlocker::InheritedSafety.disposition(),
        "defer and veto must stay distinguishable"
    );
}

/// The rule the learner depends on. An experiment that never ran produced no
/// evidence about the intervention, so charging the candidate for it would
/// teach Apollo that its own safest ideas fail whenever the machine is busy.
#[test]
fn only_a_veto_is_evidence_about_the_candidate() {
    assert!(PairDisposition::Veto.penalizes_candidate());
    for harmless in [
        PairDisposition::Allow,
        PairDisposition::Defer,
        PairDisposition::ShadowOnly,
    ] {
        assert!(
            !harmless.penalizes_candidate(),
            "{} must not decay the candidate it never tested",
            harmless.as_str()
        );
    }
}

/// Counters that do not add up are decoration. Every opportunity lands in one
/// disposition and, when refused, in exactly one cause.
#[test]
fn every_opportunity_lands_in_exactly_one_disposition_and_one_cause() {
    let mut audit = OpportunityAudit::default();
    assert!(audit.reconciles(), "an empty audit reconciles trivially");

    let allowed = PairGates::healthy_enabled();
    assert_eq!(audit.record(allowed.status()), PairDisposition::Allow);

    let mut busy = PairGates::healthy_enabled();
    busy.continuity_safe = false;
    assert_eq!(audit.record(busy.status()), PairDisposition::Defer);

    let mut unsafe_action = PairGates::healthy_enabled();
    unsafe_action.inherited_safe = false;
    assert_eq!(audit.record(unsafe_action.status()), PairDisposition::Veto);

    let mut not_opted_in = PairGates::healthy_enabled();
    not_opted_in.experiments_enabled = false;
    assert_eq!(
        audit.record(not_opted_in.status()),
        PairDisposition::ShadowOnly
    );

    assert_eq!(audit.observed, 4);
    assert_eq!(audit.allowed, 1);
    assert_eq!(audit.deferred, 1);
    assert_eq!(audit.vetoed, 1);
    assert_eq!(audit.shadow_only, 1);
    assert_eq!(audit.cause(PairGateBlocker::ContinuityProtected), 1);
    assert_eq!(audit.cause(PairGateBlocker::InheritedSafety), 1);
    assert_eq!(audit.cause(PairGateBlocker::OperatorOptInRequired), 1);
    assert_eq!(
        audit.cause(PairGateBlocker::BudgetUnavailable),
        0,
        "a cause nobody hit stays at zero rather than absorbing the remainder"
    );
    assert!(
        audit.reconciles(),
        "dispositions must sum to observed, and causes to the refusals"
    );
}

/// Every blocker has to be indexable and classified. A new one added without
/// a slot would silently land on another cause's counter.
#[test]
fn every_blocker_has_its_own_slot_in_the_audit() {
    let mut seen = [false; 11];
    for blocker in PairGateBlocker::ALL {
        let index = blocker.index();
        assert!(
            !seen[index],
            "{} shares a counter with another cause",
            blocker.as_str()
        );
        seen[index] = true;
        assert_ne!(
            blocker.disposition(),
            PairDisposition::Allow,
            "{} is a refusal and cannot be classified as allow",
            blocker.as_str()
        );
    }
    assert!(seen.into_iter().all(|slot| slot), "every slot is claimed");
}

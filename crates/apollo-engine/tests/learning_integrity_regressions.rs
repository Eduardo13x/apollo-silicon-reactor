use apollo_engine::engine::exploration_scheduler::{ActionClass, ExplorationArm};
use apollo_engine::engine::micro_canary::{ArmDecision, MicroCanary};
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

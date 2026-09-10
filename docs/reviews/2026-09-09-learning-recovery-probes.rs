// Audit-only reproductions. Not registered as production Cargo tests.
// To run with rustc, set CARGO_MANIFEST_DIR to crates/apollo-engine.
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/survival_evolution_contract.rs"
));

#[test]
fn adversarial_restored_backlog_is_visible_before_a_permit() {
    let snapshot = world(5);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let origin = InstallationId(77);
    let archived = engine.persisted_state_for(origin, snapshot.identity.capability_revision);
    let mut restored = SurvivalEvolutionEngine::from_persisted_for_context(
        archived,
        origin,
        snapshot.identity.capability_revision,
        1,
    )
    .unwrap();
    restored.observe(&snapshot, RECOVERY_MS + 2, &[], 30.0);
    assert!(
        restored.pending_simulation_episode_id().is_some(),
        "the scheduler must see pending work BEFORE it grants a permit"
    );
}

#[test]
fn adversarial_fresh_permission_can_process_an_old_local_scar() {
    let closing = world(40);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &closing);
    let granting = world(60);
    engine.observe(&granting, RECOVERY_MS + 2, &[], 30.0);
    assert!(
        engine
            .take_simulation_request(
                &granting,
                RECOVERY_MS + 3,
                RECOVERY_MS + 1_003,
                &[safe_step(SafeActionClass::ReduceSpeculation)]
            )
            .is_some(),
        "archived evidence age is not the freshness of its execution permission"
    );
}

#[test]
fn adversarial_historical_advice_is_not_discarded_at_n_plus_one() {
    let (mut engine, snapshot) = active_engine_with_advice_window();
    let mut advice = active_model_advice(&engine, &snapshot, 10, 10);
    advice.available_source_mask = SURVIVAL_MODEL_SOURCE_WORLD | SURVIVAL_MODEL_SOURCE_CAUSAL;
    let mask = advice.available_source_mask;
    let slot = advice.action_mut(SafeActionClass::InteractionQos);
    slot.source_mask = mask;
    slot.world_exact = true;
    slot.world_quality_q = 9_000;
    slot.world_utility_q = 10_000;
    slot.causal_confidence_q = 10_000;
    assert!(engine.attach_model_advice(advice));
    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 30_011, &[]);
    let next = world(snapshot.identity.revision + 1);
    observe_at_cycle(&mut engine, &next, 13, 30_012, &[]);
    let request = engine
        .take_simulation_request(
            &next,
            30_012,
            31_012,
            &[
                StrategyStep::new(
                    SafeActionClass::InteractionQos,
                    StrategyTiming::Onset,
                    6_000,
                    2_000,
                ),
                safe_step(SafeActionClass::ReduceSpeculation),
            ],
        )
        .unwrap();
    assert_ne!(request.available_source_mask, 0);
    let result = simulate_request(&request);
    assert_ne!(
        result.consumed_source_mask, 0,
        "Bronze historical advice must be validated against its episode, not the live revision"
    );
}

#[test]
fn adversarial_worker_finishes_in_budget_but_receipt_is_delayed() {
    let snapshot = world(9);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let now = RECOVERY_MS + 2;
    let request = engine
        .take_simulation_request(
            &snapshot,
            now,
            now + 1_000,
            &[safe_step(SafeActionClass::ReduceSpeculation)],
        )
        .unwrap();
    let started = std::time::Instant::now();
    let result = simulate_request(&request);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    let next = world(10);
    assert!(
        engine.accept_simulation_result(&next, now + 1_500, result),
        "receive delay must not masquerade as worker execution duration"
    );
}

fn markov_from_fixture(
    name: &str,
    body: serde_json::Value,
) -> apollo_engine::engine::focus_markov::FocusMarkov {
    let path = std::path::PathBuf::from(std::env::temp_dir().join(format!(
        "apollo-learning-audit-{}-{name}.json",
        std::process::id()
    )));
    std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
    apollo_engine::engine::focus_markov::FocusMarkov::new(path)
}

#[test]
fn adversarial_schema_two_mixed_evidence_does_not_keep_authority() {
    use apollo_engine::engine::focus_markov::PrewarmAdmission;
    let tracker = markov_from_fixture(
        "mixed-schema",
        serde_json::json!({
            "prewarm_calibration_schema": 2, "total_transitions": 1000,
            "transitions": {"Editor": {"Terminal": {
                "count": 1000, "total_dwell_secs": 5000.0,
                "prewarm_trials": 500, "prewarm_hits": 500, "prewarm_reliability": 1.0
            }}}
        }),
    );
    assert_eq!(
        tracker.prewarm_admission("Editor", "Terminal"),
        PrewarmAdmission::Probe,
        "schema 2 mixed passive/action counters must not authorize acceleration"
    );
}

#[test]
fn adversarial_recent_habit_beats_a_large_historical_prior() {
    let mut tracker = markov_from_fixture(
        "old-habit",
        serde_json::json!({
            "prewarm_calibration_schema": 2, "total_transitions": 1000,
            "transitions": {"Editor": {"Terminal": {
                "count": 1000, "total_dwell_secs": 5000.0
            }}}
        }),
    );
    tracker.observe(Some("Editor"));
    for _ in 0..48 {
        tracker.observe(Some("Browser"));
        tracker.observe(Some("Editor"));
    }
    assert_eq!(
        tracker.predict("Editor").unwrap().app_name,
        "Browser",
        "48 recent transitions should beat a historical prior capped at four observations"
    );
}

#[test]
fn adversarial_canary_complement_cannot_cross_policy_versions() {
    use apollo_engine::engine::exploration_scheduler::ExplorationArm;
    use apollo_engine::engine::micro_canary::{ArmDecision, MicroCanary};
    let mut canary = MicroCanary::new(19);
    assert_eq!(canary.arm_burst(1, 1), 1);
    let first = canary.offer_with_stratum(
        ActuatorFamily::MarkovPrewarm,
        ActionClass::MarkovPredictedApp,
        ExplorationArm::MarkovCacheOnly,
        "markov_prewarm:predicted_app@cache_only",
        7,
        1,
        1,
    );
    assert_ne!(first, ArmDecision::Proceed);
    let other_policy = canary.offer_with_stratum(
        ActuatorFamily::MarkovPrewarm,
        ActionClass::MarkovPredictedApp,
        ExplorationArm::MarkovCacheOnly,
        "markov_prewarm:predicted_app@cache_only",
        7,
        2,
        2,
    );
    assert_eq!(
        other_policy,
        ArmDecision::Proceed,
        "a complementary arm must match the original policy version"
    );
}

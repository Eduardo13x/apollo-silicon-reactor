use apollo_engine::engine::behavior_evaluation::{
    MetricDirection, ObservedArm, OutcomeMetric, OutcomeOrigin, TrialContract, TrialError,
    TrialLedger, TrialOutcome, TrialVerdict, MAX_TRIAL_CONTRACTS, MAX_TRIAL_OUTCOMES,
    MAX_TRIAL_STATE_BYTES,
};
use apollo_engine::engine::personal_behavior::{WorkContext, WorkTask};

fn trial(id: u64, source_id: &str, registered_at_ns: u64) -> TrialContract {
    TrialContract {
        trial_id: id,
        source_id: source_id.into(),
        source_revision: 1,
        task: WorkTask::Debug,
        context: WorkContext::Ambiguous,
        metric: OutcomeMetric::DurationMs,
        direction: MetricDirection::LowerIsBetter,
        minimum_practical_gain: 10.0,
        registered_at_ns,
    }
}

fn report(id: u64, trial: &TrialContract, arm: ObservedArm, value: f64) -> TrialOutcome {
    TrialOutcome {
        outcome_id: id,
        episode_id: id + 1000,
        trial_id: trial.trial_id,
        source_id: trial.source_id.clone(),
        source_revision: trial.source_revision,
        sequence: id,
        observed_at_ns: trial.registered_at_ns + id,
        task: trial.task,
        context: trial.context,
        arm,
        origin: OutcomeOrigin::UserReported,
        value,
    }
}

fn populated() -> (TrialLedger, TrialContract) {
    let contract = trial(1, "user-work", 100);
    let mut ledger = TrialLedger::default();
    ledger.register(contract.clone()).unwrap();
    (ledger, contract)
}

#[test]
fn i08_missing_trial_and_single_arm_have_no_improvement_claim() {
    let (mut ledger, contract) = populated();
    let missing = ledger.evaluate(999);
    assert_eq!(missing.verdict, TrialVerdict::UnknownTrial);
    assert!(missing.insufficient_support);
    assert_eq!(missing.descriptive_gain, None);
    assert!(!missing.causal_proof);
    assert!(!missing.action_authorized);

    ledger
        .record(report(1, &contract, ObservedArm::Manual, 110.0))
        .unwrap();
    ledger
        .record(report(2, &contract, ObservedArm::Advisory, 70.0))
        .unwrap();
    let outcome = ledger.evaluate(1);
    assert_eq!(outcome.verdict, TrialVerdict::InsufficientEvidence);
    assert_eq!(outcome.manual.count, 1);
    assert_eq!(outcome.advisory.count, 1);
    assert_eq!(outcome.descriptive_gain, None);
    assert_eq!(outcome.uncertainty, None);
    assert!(!outcome.causal_proof);
    assert!(!outcome.action_authorized);
}

#[test]
fn i08_preregistered_lower_is_better_reports_only_descriptive_benefit() {
    let (mut ledger, contract) = populated();
    for (id, arm, value) in [
        (1, ObservedArm::Manual, 100.0),
        (2, ObservedArm::Manual, 120.0),
        (3, ObservedArm::Advisory, 80.0),
        (4, ObservedArm::Advisory, 90.0),
    ] {
        ledger.record(report(id, &contract, arm, value)).unwrap();
    }
    let evaluation = ledger.evaluate(1);
    assert_eq!(evaluation.verdict, TrialVerdict::DescriptivePracticalGain);
    assert_eq!(evaluation.manual.mean, Some(110.0));
    assert_eq!(evaluation.advisory.mean, Some(85.0));
    assert_eq!(evaluation.descriptive_gain, Some(25.0));
    assert!(evaluation.uncertainty.unwrap().standard_error_of_difference > 0.0);
    assert!(!evaluation.uncertainty.unwrap().observed_ranges_overlap);
    assert!(!evaluation.insufficient_support);
    assert!(!evaluation.potential_harm);
    assert!(!evaluation.causal_proof);
    assert!(!evaluation.action_authorized);
}

#[test]
fn i08_higher_is_better_and_potential_harm_keep_direction() {
    let mut ledger = TrialLedger::default();
    let mut contract = trial(3, "user", 10);
    contract.metric = OutcomeMetric::QualityPercent;
    contract.direction = MetricDirection::HigherIsBetter;
    contract.minimum_practical_gain = 5.0;
    ledger.register(contract.clone()).unwrap();
    for (id, arm, value) in [
        (1, ObservedArm::Manual, 80.0),
        (2, ObservedArm::Manual, 90.0),
        (3, ObservedArm::Advisory, 50.0),
        (4, ObservedArm::Advisory, 60.0),
    ] {
        ledger.record(report(id, &contract, arm, value)).unwrap();
    }
    let eval = ledger.evaluate(contract.trial_id);
    assert_eq!(eval.manual.mean, Some(85.0));
    assert_eq!(eval.advisory.mean, Some(55.0));
    assert_eq!(eval.descriptive_gain, Some(-30.0));
    assert!(eval.potential_harm);
    assert_eq!(eval.verdict, TrialVerdict::PotentialHarm);
    assert!(!eval.causal_proof);
}

#[test]
fn i08_small_or_uncertain_mean_difference_does_not_claim_gain() {
    let (mut ledger, contract) = populated();
    for (id, arm, value) in [
        (1, ObservedArm::Manual, 100.0),
        (2, ObservedArm::Manual, 90.0),
        (3, ObservedArm::Advisory, 95.0),
        (4, ObservedArm::Advisory, 90.0),
    ] {
        ledger.record(report(id, &contract, arm, value)).unwrap();
    }
    let eval = ledger.evaluate(1);
    assert_eq!(eval.descriptive_gain, Some(2.5));
    assert_eq!(eval.verdict, TrialVerdict::Inconclusive);
    assert!(!eval.potential_harm);
    assert!(eval.uncertainty.unwrap().observed_ranges_overlap);
}

#[test]
fn i08_rejects_simulated_and_apollo_induced_without_changing_state() {
    let (mut ledger, contract) = populated();
    let mut synthetic = report(1, &contract, ObservedArm::Advisory, 0.0);
    synthetic.origin = OutcomeOrigin::Simulated;
    let before = ledger.clone();
    assert_eq!(ledger.record(synthetic), Err(TrialError::InvalidOutcome));
    assert_eq!(ledger, before);
    let mut generated = report(1, &contract, ObservedArm::Advisory, 0.0);
    generated.origin = OutcomeOrigin::ApolloInduced;
    assert_eq!(ledger.record(generated), Err(TrialError::InvalidOutcome));
    assert_eq!(ledger, before);

    // A user reporting the advisory arm is not a spontaneous demonstration,
    // even when the report is accepted as an observation of the task.
    ledger
        .record(report(1, &contract, ObservedArm::Advisory, 0.0))
        .unwrap();
    assert_eq!(ledger.evaluate(1).advisory.count, 1);
    assert_eq!(
        ledger.evaluate(1).verdict,
        TrialVerdict::InsufficientEvidence
    );
}

#[test]
fn i08_requires_frozen_criterion_source_and_order_before_any_results() {
    let mut ledger = TrialLedger::default();
    let mut invalid = trial(1, "user", 100);
    invalid.minimum_practical_gain = 0.0;
    assert_eq!(ledger.register(invalid), Err(TrialError::InvalidContract));
    let mut invalid = trial(1, "user", 100);
    invalid.minimum_practical_gain = f64::NAN;
    assert_eq!(ledger.register(invalid), Err(TrialError::InvalidContract));
    let mut invalid = trial(1, "../private", 100);
    assert_eq!(
        ledger.register(invalid.clone()),
        Err(TrialError::InvalidContract)
    );
    invalid.source_id = "x".repeat(65);
    assert_eq!(ledger.register(invalid), Err(TrialError::InvalidContract));
    let mut invalid = trial(1, "user", 100);
    invalid.direction = MetricDirection::HigherIsBetter;
    assert_eq!(ledger.register(invalid), Err(TrialError::InvalidContract));
    let contract = trial(1, "user", 100);
    ledger.register(contract.clone()).unwrap();
    assert_eq!(
        ledger.register(contract.clone()),
        Err(TrialError::DuplicateTrial)
    );
    assert_eq!(
        ledger.register(trial(2, "user", 100)),
        Err(TrialError::InvalidContract)
    );

    let mut wrong_source = report(1, &contract, ObservedArm::Manual, 20.0);
    wrong_source.source_id = "another-source".into();
    assert_eq!(ledger.record(wrong_source), Err(TrialError::SourceMismatch));
    let mut wrong_context = report(1, &contract, ObservedArm::Manual, 20.0);
    wrong_context.context = WorkContext::Normal;
    assert_eq!(
        ledger.record(wrong_context),
        Err(TrialError::SourceMismatch)
    );
    let mut wrong_revision = report(1, &contract, ObservedArm::Manual, 20.0);
    wrong_revision.source_revision = 2;
    assert_eq!(
        ledger.record(wrong_revision),
        Err(TrialError::SourceMismatch)
    );
    let mut premature = report(1, &contract, ObservedArm::Manual, 20.0);
    premature.observed_at_ns = 100;
    assert_eq!(ledger.record(premature), Err(TrialError::InvalidOutcome));
    assert_eq!(ledger.outcome_count(), 0);
}

#[test]
fn i08_duplicate_outcome_id_episode_and_regressed_time_sequence_are_terminal() {
    let (mut ledger, contract) = populated();
    let first = report(10, &contract, ObservedArm::Manual, 50.0);
    ledger.record(first.clone()).unwrap();
    let snapshot = ledger.clone();
    assert_eq!(ledger.record(first), Err(TrialError::ReplayedOutcome));
    let mut reused_id = report(11, &contract, ObservedArm::Manual, 50.0);
    reused_id.outcome_id = 10;
    assert_eq!(ledger.record(reused_id), Err(TrialError::ReplayedOutcome));
    let mut reused_episode = report(11, &contract, ObservedArm::Manual, 50.0);
    reused_episode.episode_id = 1010;
    assert_eq!(
        ledger.record(reused_episode),
        Err(TrialError::ReplayedOutcome)
    );
    let mut old_sequence = report(11, &contract, ObservedArm::Manual, 50.0);
    old_sequence.sequence = 9;
    assert_eq!(
        ledger.record(old_sequence),
        Err(TrialError::ReplayedOutcome)
    );
    let mut old_clock = report(11, &contract, ObservedArm::Manual, 50.0);
    old_clock.observed_at_ns = 109;
    assert_eq!(ledger.record(old_clock), Err(TrialError::ReplayedOutcome));
    assert_eq!(ledger, snapshot);
}

#[test]
fn i08_nonfinite_negative_out_of_range_or_fractional_counts_rejected() {
    let (mut ledger, contract) = populated();
    let before = ledger.clone();
    for number in [f64::NAN, f64::INFINITY, -1.0, 1.0e13] {
        assert_eq!(
            ledger.record(report(1, &contract, ObservedArm::Manual, number)),
            Err(TrialError::InvalidOutcome)
        );
    }
    assert_eq!(ledger, before);

    let mut counting = trial(2, "user-work", 200);
    counting.metric = OutcomeMetric::ErrorCount;
    counting.minimum_practical_gain = 1.0;
    ledger.register(counting.clone()).unwrap();
    assert_eq!(
        ledger.record(report(1, &counting, ObservedArm::Manual, 1.5)),
        Err(TrialError::InvalidOutcome)
    );
    let mut quality = trial(3, "user-work", 300);
    quality.metric = OutcomeMetric::QualityPercent;
    quality.direction = MetricDirection::HigherIsBetter;
    ledger.register(quality.clone()).unwrap();
    assert_eq!(
        ledger.record(report(1, &quality, ObservedArm::Manual, 100.1)),
        Err(TrialError::InvalidOutcome)
    );
}

#[test]
fn i08_forgetting_one_source_withdraws_only_its_trial_and_evidence() {
    let mut ledger = TrialLedger::default();
    let a = trial(1, "source-a", 100);
    let b = trial(2, "source-b", 200);
    ledger.register(a.clone()).unwrap();
    ledger.register(b.clone()).unwrap();
    ledger
        .record(report(1, &a, ObservedArm::Manual, 100.0))
        .unwrap();
    ledger
        .record(report(2, &b, ObservedArm::Manual, 100.0))
        .unwrap();
    assert_eq!(ledger.forget_source("source-a"), 1);
    assert_eq!(ledger.trial_count(), 1);
    assert_eq!(ledger.outcome_count(), 1);
    assert_eq!(ledger.evaluate(1).verdict, TrialVerdict::UnknownTrial);
    assert_eq!(ledger.evaluate(2).manual.evidence_outcome_ids, vec![2]);
    assert_eq!(
        ledger.record(report(3, &a, ObservedArm::Manual, 50.0)),
        Err(TrialError::UnknownTrial)
    );
    assert_eq!(ledger.forget_source("source-a"), 0);
    let restored = TrialLedger::from_json(&ledger.to_json().unwrap()).unwrap();
    assert_eq!(restored.evaluate(1).verdict, TrialVerdict::UnknownTrial);
    assert_eq!(restored.evaluate(2).manual.count, 1);
    ledger.forget_all();
    assert_eq!(ledger.trial_count(), 0);
    assert_eq!(ledger.outcome_count(), 0);
}

#[test]
fn i08_roundtrip_rejects_imported_authority_and_invalid_schema() {
    let (mut ledger, contract) = populated();
    ledger
        .record(report(1, &contract, ObservedArm::Manual, 100.0))
        .unwrap();
    let encoded = ledger.to_json().unwrap();
    assert!(!encoded.contains("grant"));
    let restored = TrialLedger::from_json(&encoded).unwrap();
    assert_eq!(restored, ledger);
    assert!(!restored.evaluate(1).action_authorized);
    assert!(!restored.evaluate(1).causal_proof);

    let mut payload: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    payload["schema_version"] = serde_json::json!(9);
    assert_eq!(
        TrialLedger::from_json(&payload.to_string()),
        Err(TrialError::UnsupportedSchema)
    );
    let mut payload: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    payload["runtime_grants"] = serde_json::json!({"source": true});
    assert_eq!(
        TrialLedger::from_json(&payload.to_string()),
        Err(TrialError::InvalidState)
    );
    let mut payload: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    payload["outcomes"][0]["origin"] = serde_json::json!("simulated");
    assert_eq!(
        TrialLedger::from_json(&payload.to_string()),
        Err(TrialError::InvalidState)
    );
    assert_eq!(
        TrialLedger::from_json(&"x".repeat(MAX_TRIAL_STATE_BYTES + 1)),
        Err(TrialError::CapacityExceeded)
    );
}

#[test]
fn i08_restore_validates_duplicates_order_and_matching_scope() {
    let (mut ledger, contract) = populated();
    ledger
        .record(report(1, &contract, ObservedArm::Manual, 10.0))
        .unwrap();
    ledger
        .record(report(2, &contract, ObservedArm::Advisory, 8.0))
        .unwrap();
    let encoded: serde_json::Value = serde_json::from_str(&ledger.to_json().unwrap()).unwrap();

    let mut value = encoded.clone();
    let duplicated = value["outcomes"][0].clone();
    value["outcomes"].as_array_mut().unwrap().push(duplicated);
    assert_eq!(
        TrialLedger::from_json(&value.to_string()),
        Err(TrialError::InvalidState)
    );

    let mut value = encoded.clone();
    let first_episode = value["outcomes"][0]["episode_id"].clone();
    value["outcomes"][1]["episode_id"] = first_episode;
    assert_eq!(
        TrialLedger::from_json(&value.to_string()),
        Err(TrialError::InvalidState)
    );

    let mut value = encoded.clone();
    let first_time = value["outcomes"][0]["observed_at_ns"].clone();
    value["outcomes"][1]["observed_at_ns"] = first_time;
    assert_eq!(
        TrialLedger::from_json(&value.to_string()),
        Err(TrialError::InvalidState)
    );

    let mut value = encoded.clone();
    value["outcomes"][1]["context"] = serde_json::json!("normal");
    assert_eq!(
        TrialLedger::from_json(&value.to_string()),
        Err(TrialError::InvalidState)
    );
    let mut value = encoded;
    value["trials"][0]["trial_id"] = serde_json::json!(0);
    assert_eq!(
        TrialLedger::from_json(&value.to_string()),
        Err(TrialError::InvalidState)
    );
}

#[test]
fn i08_capacity_caps_and_evidence_output_are_bounded() {
    let (mut ledger, contract) = populated();
    for id in 1..=(MAX_TRIAL_OUTCOMES as u64) {
        ledger
            .record(report(
                id,
                &contract,
                if id % 2 == 0 {
                    ObservedArm::Advisory
                } else {
                    ObservedArm::Manual
                },
                100.0 - (id % 4) as f64,
            ))
            .unwrap();
    }
    let evaluated = ledger.evaluate(1);
    assert_eq!(evaluated.manual.count, 64);
    assert_eq!(evaluated.advisory.count, 64);
    assert_eq!(evaluated.manual.evidence_outcome_ids.len(), 8);
    assert_eq!(evaluated.advisory.evidence_outcome_ids.len(), 8);
    assert_eq!(
        ledger.record(report(129, &contract, ObservedArm::Manual, 90.0)),
        Err(TrialError::CapacityExceeded)
    );
    for id in 2..=(MAX_TRIAL_CONTRACTS as u64) {
        ledger
            .register(trial(id, &format!("source-{id}"), 200 + id))
            .unwrap();
    }
    assert_eq!(ledger.trial_count(), MAX_TRIAL_CONTRACTS);
    assert_eq!(
        ledger.register(trial(17, "source-17", 400)),
        Err(TrialError::CapacityExceeded)
    );
    assert!(TrialLedger::from_json(&ledger.to_json().unwrap()).is_ok());
}

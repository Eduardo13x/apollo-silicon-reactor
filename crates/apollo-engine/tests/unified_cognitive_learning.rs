use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::cognitive_contract::{
    ActionNomination, BoundedProbability, BoundedSupportSet, CognitiveIdentity,
    CognitiveProcessTarget, EvidenceOrigin, ExpectedOutcome, ExpertId, IntentRationale,
    NominationSource, OutcomeDirection, ProcessIntent, SignalFamily, UnifiedIntent,
};
use apollo_engine::engine::decision_ledger::{
    DecisionEnvelope, DecisionId, DecisionLifecycle, ResolvedDecisionEpisode,
};
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use apollo_engine::engine::types::RootAction;
use apollo_engine::engine::unified_cognitive_learning::{
    AttributionQuality, GateOutcome, LearningEpisode, MeasuredEffect, RlcdOutcomeFeedback,
    UnifiedLearner, UnifiedLearningState, MAX_RLCD_MEMORY_RECORDS,
};
use apollo_engine::engine::world_state::WorldIdentity;

fn identity() -> CognitiveIdentity {
    identity_at_revision(2)
}

fn identity_at_revision(revision: u64) -> CognitiveIdentity {
    CognitiveIdentity::try_new(
        WorldIdentity {
            daemon_epoch: 1,
            revision,
            capability_revision: 3,
            ..WorldIdentity::default()
        },
        GenerationId(4),
    )
    .unwrap()
}

#[test]
fn negative_local_gold_reduces_authority_transactionally() {
    let episode = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(10),
        proposed: intent(),
        gate: GateOutcome::Admitted,
        terminal_reason: String::new(),
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: -0.5,
            confidence: 0.9,
        }),
        predicted_effectiveness: None,
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    };
    let mut state = UnifiedLearningState::default();
    let before = state.action_authority();
    let update = UnifiedLearner::default()
        .apply(&mut state, episode)
        .unwrap();
    assert!(update.authority_delta < 0.0);
    assert!(state.action_authority() < before);
}

#[test]
fn positive_local_gold_without_counterfactual_feedback_does_not_raise_authority() {
    let episode = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(13),
        proposed: intent(),
        gate: GateOutcome::Admitted,
        terminal_reason: String::new(),
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: 0.8,
            confidence: 0.9,
        }),
        predicted_effectiveness: Some(0.9),
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    };
    let mut state = UnifiedLearningState::default();
    let before = state.action_authority();
    let update = UnifiedLearner::default()
        .apply(&mut state, episode)
        .unwrap();
    assert_eq!(update.authority_delta, 0.0);
    assert_eq!(state.action_authority(), before);
    assert_eq!(state.rlcd_summary().observations, 0);
}

#[test]
fn invalid_effect_rejects_the_whole_update_without_mutating_state() {
    let episode = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(11),
        proposed: intent(),
        gate: GateOutcome::Admitted,
        terminal_reason: String::new(),
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: f32::NAN,
            confidence: 0.9,
        }),
        predicted_effectiveness: None,
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    };
    let mut state = UnifiedLearningState::default();
    let before = state.clone();
    assert!(UnifiedLearner::default()
        .apply(&mut state, episode)
        .is_err());
    assert_eq!(state, before);
}

fn intent() -> UnifiedIntent {
    UnifiedIntent::ProcessBoost(ProcessIntent {
        target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
        rationale: IntentRationale {
            reason: "interactive".into(),
            decision_reason: DecisionReason::InteractiveFocus,
        },
    })
}

fn nomination(probability: f32, confidence: f32) -> ActionNomination {
    nomination_for(
        probability,
        confidence,
        ActuatorObjective::Responsiveness,
        5,
    )
}

fn nomination_for(
    probability: f32,
    confidence: f32,
    objective: ActuatorObjective,
    horizon_cycles: u16,
) -> ActionNomination {
    ActionNomination::try_new_scored(
        identity(),
        NominationSource::NativeTargeting,
        EvidenceOrigin::try_new(1, SignalFamily::Planning, ExpertId::Native, 1).unwrap(),
        intent(),
        ExpectedOutcome {
            objective,
            direction: OutcomeDirection::Improve,
            horizon_cycles,
        },
        BoundedProbability::try_new(probability).unwrap(),
        BoundedProbability::try_new(confidence).unwrap(),
        BoundedProbability::try_new(0.05).unwrap(),
        EvidenceTier::Gold,
    )
    .unwrap()
}

fn rlcd_episode(
    decision_id: u64,
    predicted_effectiveness: f32,
    effective: bool,
    utility: f32,
) -> LearningEpisode {
    rlcd_episode_for(
        intent(),
        decision_id,
        predicted_effectiveness,
        effective,
        utility,
        ActuatorObjective::Responsiveness,
        5,
        0.30,
    )
}

#[allow(clippy::too_many_arguments)]
fn rlcd_episode_for(
    proposed: UnifiedIntent,
    decision_id: u64,
    predicted_effectiveness: f32,
    effective: bool,
    utility: f32,
    objective: ActuatorObjective,
    horizon_cycles: u64,
    pressure_before: f32,
) -> LearningEpisode {
    LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(decision_id),
        proposed,
        gate: GateOutcome::Admitted,
        terminal_reason: String::new(),
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: utility,
            confidence: 0.95,
        }),
        predicted_effectiveness: Some(predicted_effectiveness),
        rlcd_feedback: Some(RlcdOutcomeFeedback {
            objective,
            horizon_cycles,
            pressure_before,
            effective,
            utility,
            quality: 0.90,
        }),
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    }
}

#[test]
fn blocked_action_trains_gate_context_not_actuator_effect() {
    let resolved = ResolvedDecisionEpisode {
        id: DecisionId(9),
        lifecycle: DecisionLifecycle::Settled,
        envelope: DecisionEnvelope {
            lifecycle: DecisionLifecycle::Blocked,
            ..DecisionEnvelope::default()
        },
        ..ResolvedDecisionEpisode::default()
    };
    let episode =
        LearningEpisode::from_resolved(identity(), intent(), BoundedSupportSet::new(), &resolved)
            .unwrap();
    let update = UnifiedLearner::default().close(episode).unwrap();
    assert_eq!(update.gate_context, Some(GateOutcome::Blocked));
    assert!(update.actuator_effect.is_none());
}

#[test]
fn repeated_predictable_block_feeds_future_selection_without_reward() {
    let learner = UnifiedLearner::default();
    let mut state = UnifiedLearningState::default();
    let authority_before = state.action_authority();

    for offset in 0..3 {
        let episode = LearningEpisode {
            identity: identity(),
            decision_id: DecisionId(100 + offset),
            proposed: intent(),
            gate: GateOutcome::Blocked,
            terminal_reason: "resource-gate: kern.maxvnodes unavailable".into(),
            evidence: BoundedSupportSet::new(),
            tier: EvidenceTier::Bronze,
            attribution: AttributionQuality::ImportedOrUnknown,
            effect: None,
            predicted_effectiveness: Some(0.95),
            rlcd_feedback: None,
            materialization_id: None,
            admission_id: None,
            execution_id: None,
            execution_result: String::new(),
        };
        let update = learner.apply(&mut state, episode).unwrap();
        assert_eq!(update.gate_context, Some(GateOutcome::Blocked));
        assert!(update.actuator_effect.is_none());
        assert_eq!(update.authority_delta, 0.0);
    }

    let mut next = nomination(0.95, 0.95);
    let audit = state.calibrate_nomination_with_audit(&mut next, None);
    assert!(audit.gate_memory_capped);
    assert!(!audit.rlcd_record_matched);
    assert!(!audit.rlcd_probability_capped);
    assert_eq!(next.probability.get(), 0.50);
    assert!(next.probability.get() <= 0.50 + f32::EPSILON);
    assert_eq!(state.action_authority(), authority_before);
    assert_eq!(state.rlcd_summary().observations, 0);
}

#[test]
fn predictable_block_suppression_expires_from_first_block_not_last_refresh() {
    let learner = UnifiedLearner::default();
    let mut state = UnifiedLearningState::default();

    for revision in 2..=67 {
        let episode = LearningEpisode {
            identity: identity_at_revision(revision),
            decision_id: DecisionId(10_000 + revision),
            proposed: intent(),
            gate: GateOutcome::Blocked,
            terminal_reason: "resource-gate: unavailable".into(),
            evidence: BoundedSupportSet::new(),
            tier: EvidenceTier::Bronze,
            attribution: AttributionQuality::ImportedOrUnknown,
            effect: None,
            predicted_effectiveness: Some(0.95),
            rlcd_feedback: None,
            materialization_id: None,
            admission_id: None,
            execution_id: None,
            execution_result: String::new(),
        };
        learner.apply(&mut state, episode).unwrap();
    }

    let mut next = nomination(0.95, 0.95);
    next.identity = identity_at_revision(67);
    assert!(
        !state.calibrate_nomination(&mut next, None),
        "repeated blocked outcomes must not refresh their own suppression window"
    );
    assert!(next.probability.get() > 0.50);
}

#[test]
fn imported_episode_is_demoted_to_bronze_until_local_revalidation() {
    let resolved = ResolvedDecisionEpisode {
        id: DecisionId(9),
        lifecycle: DecisionLifecycle::Settled,
        envelope: DecisionEnvelope {
            lifecycle: DecisionLifecycle::Applied,
            ..DecisionEnvelope::default()
        },
        ..ResolvedDecisionEpisode::default()
    };
    let episode =
        LearningEpisode::from_resolved(identity(), intent(), BoundedSupportSet::new(), &resolved)
            .unwrap();
    assert_eq!(episode.tier, EvidenceTier::Bronze);
    assert_eq!(episode.attribution, AttributionQuality::ImportedOrUnknown);
}

#[test]
fn applied_receipt_without_a_measured_attributed_outcome_is_not_gold() {
    let resolved = ResolvedDecisionEpisode {
        id: DecisionId(9),
        lifecycle: DecisionLifecycle::Settled,
        authority_eligible: true,
        envelope: DecisionEnvelope {
            lifecycle: DecisionLifecycle::Applied,
            ..DecisionEnvelope::default()
        },
        ..ResolvedDecisionEpisode::default()
    };
    let episode =
        LearningEpisode::from_resolved(identity(), intent(), BoundedSupportSet::new(), &resolved)
            .unwrap();
    assert_eq!(episode.tier, EvidenceTier::Bronze);
    assert_eq!(episode.attribution, AttributionQuality::ImportedOrUnknown);
}

#[test]
fn bronze_local_episode_cannot_change_action_authority() {
    let episode = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(12),
        proposed: intent(),
        gate: GateOutcome::Admitted,
        terminal_reason: String::new(),
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Bronze,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: 0.8,
            confidence: 0.9,
        }),
        predicted_effectiveness: None,
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    };
    let mut state = UnifiedLearningState::default();
    let before = state.action_authority();
    let update = UnifiedLearner::default()
        .apply(&mut state, episode)
        .unwrap();
    assert!(update.actuator_effect.is_none());
    assert_eq!(state.action_authority(), before);
}

#[test]
fn rlcd_harmful_gold_history_down_calibrates_the_same_context() {
    let mut state = UnifiedLearningState::default();
    for decision_id in 100..108 {
        // Even though the narrow actuator objective says "effective", negative
        // counterfactual Apollo utility means the decision was not useful.
        UnifiedLearner::default()
            .apply(&mut state, rlcd_episode(decision_id, 0.90, true, -0.20))
            .unwrap();
    }

    let summary = state.rlcd_summary();
    assert_eq!(summary.observations, 8);
    assert_eq!(summary.useful_observations, 0);
    assert_eq!(summary.harmful_observations, 8);
    assert_eq!(summary.mature_records, 1);
    assert!(summary.mean_brier > 0.75);
    assert!(summary.mean_utility < 0.0);

    let mut candidate = nomination(0.90, 0.90);
    let audit = state.calibrate_nomination_with_audit(&mut candidate, Some(0.30));
    assert!(audit.rlcd_record_matched && audit.rlcd_record_mature);
    assert!(!audit.gate_memory_capped);
    assert!(audit.rlcd_probability_capped && audit.rlcd_confidence_capped);
    assert!(candidate.probability.get() < 0.35);
    assert_eq!(candidate.confidence.get(), 0.50);
    assert_eq!(candidate.producer_probability.get(), 0.90);
    assert_eq!(candidate.producer_confidence.get(), 0.90);
}

#[test]
fn rlcd_good_history_never_inflates_the_current_producer_score() {
    let mut state = UnifiedLearningState::default();
    for decision_id in 200..208 {
        UnifiedLearner::default()
            .apply(&mut state, rlcd_episode(decision_id, 0.60, true, 0.20))
            .unwrap();
    }
    let summary = state.rlcd_summary();
    assert_eq!(summary.useful_observations, 8);
    assert_eq!(summary.harmful_observations, 0);
    assert_eq!(summary.mature_records, 1);

    let mut candidate = nomination(0.55, 0.55);
    let before_probability = candidate.probability.get();
    let before_confidence = candidate.confidence.get();
    let audit = state.calibrate_nomination_with_audit(&mut candidate, Some(0.30));
    assert!(audit.rlcd_record_matched && audit.rlcd_record_mature);
    assert!(!audit.changed());
    assert_eq!(candidate.probability.get(), before_probability);
    assert_eq!(candidate.confidence.get(), before_confidence);
}

#[test]
fn rlcd_uses_positive_counterfactual_host_utility_even_if_narrow_objective_misses() {
    let mut state = UnifiedLearningState::default();
    for decision_id in 250..258 {
        UnifiedLearner::default()
            .apply(&mut state, rlcd_episode(decision_id, 0.55, false, 0.15))
            .unwrap();
    }
    let summary = state.rlcd_summary();
    assert_eq!(summary.useful_observations, 8);
    assert_eq!(summary.harmful_observations, 0);
    assert_eq!(summary.mature_records, 1);
    assert!(summary.mean_utility > 0.0);
}

#[test]
fn rlcd_insufficient_or_unrelated_context_is_neutral() {
    let mut state = UnifiedLearningState::default();
    for decision_id in 300..307 {
        UnifiedLearner::default()
            .apply(&mut state, rlcd_episode(decision_id, 0.90, false, -0.20))
            .unwrap();
    }
    let mut sparse = nomination(0.90, 0.90);
    assert!(!state.calibrate_nomination(&mut sparse, Some(0.30)));
    assert_eq!(sparse.probability.get(), 0.90);

    UnifiedLearner::default()
        .apply(&mut state, rlcd_episode(307, 0.90, false, -0.20))
        .unwrap();
    let mut different_pressure = nomination(0.90, 0.90);
    assert!(!state.calibrate_nomination(&mut different_pressure, Some(0.80)));
    assert_eq!(different_pressure.probability.get(), 0.90);
    assert_eq!(different_pressure.confidence.get(), 0.90);
}

#[test]
fn rlcd_feedback_cannot_mutate_an_ineligible_episode() {
    let mut episode = rlcd_episode(400, 0.90, false, -0.20);
    episode.tier = EvidenceTier::Bronze;
    let mut state = UnifiedLearningState::default();
    let before = state.clone();
    assert_eq!(
        UnifiedLearner::default().apply(&mut state, episode),
        Err("rlcd feedback cannot train an ineligible actuator effect")
    );
    assert_eq!(state, before);
}

#[test]
fn rlcd_capacity_evicts_the_stalest_record_and_oversized_restore_fails_closed() {
    let mut state = UnifiedLearningState::default();
    for decision_id in 500..508 {
        UnifiedLearner::default()
            .apply(
                &mut state,
                rlcd_episode_for(
                    intent(),
                    decision_id,
                    0.90,
                    false,
                    -0.10,
                    ActuatorObjective::PressureRelief,
                    1,
                    0.20,
                ),
            )
            .unwrap();
    }
    assert_eq!(state.rlcd_summary().mature_records, 1);

    let objectives = [
        ActuatorObjective::PressureRelief,
        ActuatorObjective::Responsiveness,
        ActuatorObjective::Efficiency,
        ActuatorObjective::Recovery,
        ActuatorObjective::NetworkHealth,
        ActuatorObjective::Availability,
        ActuatorObjective::Prediction,
        ActuatorObjective::BalancedUtility,
    ];
    let horizons = [1_u64, 11, 61, 241];
    let pressures = [0.20_f32, 0.40, 0.60, 0.80];
    let mut decision_id = 600_u64;
    for objective in objectives {
        for horizon in horizons {
            for pressure in pressures {
                if objective == ActuatorObjective::PressureRelief
                    && horizon == 1
                    && pressure == 0.20
                {
                    continue;
                }
                UnifiedLearner::default()
                    .apply(
                        &mut state,
                        rlcd_episode_for(
                            intent(),
                            decision_id,
                            0.60,
                            true,
                            0.10,
                            objective,
                            horizon,
                            pressure,
                        ),
                    )
                    .unwrap();
                decision_id += 1;
            }
        }
    }
    assert_eq!(state.rlcd_summary().record_count, MAX_RLCD_MEMORY_RECORDS);

    let throttle = UnifiedIntent::from_root_action(&RootAction::ThrottleProcess {
        pid: 8,
        name: "Helper".into(),
        aggressive: false,
        reason: "capacity".into(),
        decision_reason: DecisionReason::PressureContext,
        start_sec: 9,
        start_usec: 0,
    })
    .unwrap();
    UnifiedLearner::default()
        .apply(
            &mut state,
            rlcd_episode_for(
                throttle,
                decision_id,
                0.60,
                true,
                0.10,
                ActuatorObjective::PressureRelief,
                1,
                0.20,
            ),
        )
        .unwrap();
    let summary = state.rlcd_summary();
    assert_eq!(summary.record_count, MAX_RLCD_MEMORY_RECORDS);
    assert_eq!(summary.mature_records, 0);

    let mut evicted = nomination_for(0.90, 0.90, ActuatorObjective::PressureRelief, 1);
    assert!(!state.calibrate_nomination(&mut evicted, Some(0.20)));

    let valid_json = serde_json::to_value(&state).unwrap();
    let mut oversized = valid_json.clone();
    let records = oversized["rlcd_memory"].as_array_mut().unwrap();
    records.push(records[0].clone());
    assert!(serde_json::from_value::<UnifiedLearningState>(oversized).is_err());

    let mut invalid = valid_json;
    invalid["rlcd_memory"][0]["utility_ema"] = serde_json::json!(2.0);
    let invalid: UnifiedLearningState = serde_json::from_value(invalid).unwrap();
    assert!(invalid.validate().is_err());
}

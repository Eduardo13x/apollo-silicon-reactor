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
    AttributionQuality, GateOutcome, LearningEpisode, MeasuredEffect, RlcdLookupOutcome,
    RlcdLookupStatus, RlcdOutcomeFeedback, UnifiedLearner, UnifiedLearningState,
    MAX_RLCD_MEMORY_RECORDS,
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
fn decision_hot_path_does_not_rebuild_statistics_or_serialize_gate_keys() {
    let source = include_str!("../src/engine/unified_cognitive_learning.rs");
    let calibration = source
        .split_once("pub fn calibrate_nomination_with_audit(")
        .unwrap()
        .1
        .split_once("fn apply_predictable_block_feedback(")
        .unwrap()
        .0;
    assert!(
        !calibration.contains("effectiveness_ceiling(record)"),
        "unchanged evidence must not rebuild its statistical bound each cycle"
    );
    let gates = source
        .split_once("fn apply_predictable_block_feedback(")
        .unwrap()
        .1
        .split_once("pub fn validate(")
        .unwrap()
        .0;
    assert!(
        !gates.contains("intent_gate_key("),
        "canonical JSON belongs at learning/restore, not in every decision"
    );
}

#[test]
fn repeated_calibration_matches_uncached_statistics_and_does_not_mutate_learning() {
    let mut state = UnifiedLearningState::default();
    for id in 1..=16 {
        UnifiedLearner
            .apply(&mut state, rlcd_episode(id, 0.9, false, -0.2))
            .unwrap();
    }
    let persisted = serde_json::to_value(&state).unwrap();
    let record = &persisted["rlcd_memory"][0];
    let alpha = record["effective_mass"].as_f64().unwrap() as f32 + 1.0;
    let beta = record["ineffective_mass"].as_f64().unwrap() as f32 + 1.0;
    let total = alpha + beta;
    let variance = alpha * beta / (total * total * (total + 1.0));
    let ceiling = (alpha / total + 1.645 * variance.sqrt()).clamp(0.0, 1.0);
    let before = state.clone();
    for _ in 0..1_000 {
        let mut candidate = nomination(0.95, 0.95);
        state.calibrate_nomination_with_audit(&mut candidate, Some(0.30));
        assert!((candidate.probability.get() - ceiling).abs() < 0.001);
    }
    assert_eq!(state, before);
    assert_eq!(serde_json::to_value(&state).unwrap(), persisted);
}

fn learning_intents() -> Vec<UnifiedIntent> {
    use apollo_engine::engine::cognitive_contract::*;
    let UnifiedIntent::ProcessBoost(process) = intent() else {
        unreachable!()
    };
    let qos = ThreadQosIntent {
        process: process.clone(),
        thread_id: 0,
        tier: "user-initiated".into(),
        affinity_tag: None,
    };
    let prewarm = PrewarmIntent {
        application_class: "browser".into(),
        target: None,
        ttl_cycles: 5,
    };
    vec![
        intent(),
        UnifiedIntent::ProcessThrottle(ThrottleIntent {
            process: process.clone(),
            aggressive: false,
        }),
        UnifiedIntent::ProcessFreeze(process.clone()),
        UnifiedIntent::ProcessUnfreeze(process.clone()),
        UnifiedIntent::ThreadQos(qos.clone()),
        UnifiedIntent::ThreadQos(ThreadQosIntent {
            affinity_tag: Some(3),
            ..qos.clone()
        }),
        UnifiedIntent::KernelTuning(KernelTuningIntent {
            key: "test.key".into(),
            value: "1".into(),
            rationale: process.rationale.clone(),
        }),
        UnifiedIntent::MemoryPolicy(MemoryPolicyIntent {
            target: Some(process.target.clone()),
            priority: 1,
            rationale: process.rationale.clone(),
        }),
        UnifiedIntent::Spotlight(SpotlightIntent {
            enabled: false,
            rationale: process.rationale.clone(),
        }),
        UnifiedIntent::Quarantine(QuarantineIntent {
            daemon: "test.agent".into(),
            active: true,
            rationale: process.rationale.clone(),
        }),
        UnifiedIntent::Prewarm(prewarm.clone()),
        UnifiedIntent::IoPolicy(IoPolicyIntent {
            target: process.target,
            policy: IoPolicyKind::Interactive,
            ttl_cycles: 5,
        }),
        UnifiedIntent::NetworkPolicy(NetworkPolicyIntent {
            policy: NetworkPolicyKind::ProtectRealtime,
            ttl_cycles: 5,
        }),
        UnifiedIntent::EnergyPolicy(EnergyPolicyIntent {
            policy: EnergyPolicyKind::FavorResponsiveness,
            ttl_cycles: 5,
        }),
        UnifiedIntent::Coordinated(
            CoordinatedIntent::try_new(vec![
                CoordinatedStep::ThreadQos(qos),
                CoordinatedStep::Prewarm(prewarm),
            ])
            .unwrap(),
        ),
    ]
}

#[test]
fn compiled_gate_keys_restore_every_intent_without_changing_suppression() {
    for proposed in learning_intents() {
        let mut state = UnifiedLearningState::default();
        for id in 1..=3 {
            let mut episode = veto_episode(id, "world-model-utility-veto");
            episode.proposed = proposed.clone();
            UnifiedLearner.apply(&mut state, episode).unwrap();
        }
        let json = serde_json::to_value(&state).unwrap();
        let restored: UnifiedLearningState = serde_json::from_value(json).unwrap();
        assert_eq!(restored, state, "{proposed:?}");
        let mut candidate = nomination(0.95, 0.95);
        candidate.intent = proposed;
        assert!(
            restored
                .calibrate_nomination_with_audit(&mut candidate, None)
                .gate_memory_capped
        );
        assert_eq!(candidate.probability.get(), 0.5);
        candidate.identity.world.revision += 65;
        candidate.probability = BoundedProbability::try_new(0.95).unwrap();
        assert!(
            !restored
                .calibrate_nomination_with_audit(&mut candidate, None)
                .gate_memory_capped
        );
    }
}

#[test]
fn typed_process_kinds_preserve_the_existing_wire_strings() {
    for (intent, expected) in learning_intents().into_iter().take(6).zip([
        "boost",
        "throttle",
        "freeze",
        "unfreeze",
        "thread-qos",
        "thread-qos",
    ]) {
        let key = serde_json::to_value(intent.semantic_key()).unwrap();
        assert_eq!(key["Process"]["kind"], expected);
    }
}

#[test]
fn compiled_bounds_are_rebuilt_from_evidence_not_from_injected_cache_fields() {
    let mut state = UnifiedLearningState::default();
    for id in 1..=16 {
        UnifiedLearner
            .apply(&mut state, rlcd_episode(id, 0.9, false, -0.2))
            .unwrap();
    }
    let mut json = serde_json::to_value(&state).unwrap();
    assert!(json["rlcd_memory"][0].get("compiled").is_none());
    json["rlcd_memory"][0]["compiled"] =
        serde_json::json!({"probability_ceiling": 1.0, "confidence_ceiling": 1.0});
    let restored: UnifiedLearningState = serde_json::from_value(json).unwrap();
    assert_eq!(restored, state);
    let mut candidate = nomination(0.95, 0.95);
    let audit = restored.calibrate_nomination_with_audit(&mut candidate, Some(0.30));
    assert!(audit.rlcd_compiled_bounds_used);
    assert!(candidate.probability.get() < 0.60);
}

#[test]
fn one_new_outcome_refreshes_its_bounds_without_changing_another_family() {
    let mut state = UnifiedLearningState::default();
    let other_intent = learning_intents().remove(1);
    for id in 1..=16 {
        UnifiedLearner
            .apply(&mut state, rlcd_episode(id, 0.9, false, -0.2))
            .unwrap();
        UnifiedLearner
            .apply(
                &mut state,
                rlcd_episode_for(
                    other_intent.clone(),
                    100 + id,
                    0.9,
                    false,
                    -0.2,
                    ActuatorObjective::Responsiveness,
                    5,
                    0.30,
                ),
            )
            .unwrap();
    }
    let mut before = nomination(0.95, 0.95);
    state.calibrate_nomination(&mut before, Some(0.30));
    let mut other_before = nomination(0.95, 0.95);
    other_before.intent = other_intent.clone();
    state.calibrate_nomination(&mut other_before, Some(0.30));
    UnifiedLearner
        .apply(&mut state, rlcd_episode(999, 0.9, true, 0.2))
        .unwrap();
    let mut after = nomination(0.95, 0.95);
    state.calibrate_nomination(&mut after, Some(0.30));
    assert!(after.probability.get() > before.probability.get());
    let mut other_after = nomination(0.95, 0.95);
    other_after.intent = other_intent;
    state.calibrate_nomination(&mut other_after, Some(0.30));
    assert_eq!(other_before, other_after);
}

#[test]
fn malformed_or_noncanonical_gate_keys_cannot_gain_suppression_on_restore() {
    let mut state = UnifiedLearningState::default();
    for id in 1..=3 {
        UnifiedLearner
            .apply(&mut state, veto_episode(id, "world-model-utility-veto"))
            .unwrap();
    }
    let json = serde_json::to_value(&state).unwrap();
    assert!(json["gate_memory"][0].get("compiled_key").is_none());
    let key = json["gate_memory"][0]["key"].as_str().unwrap();
    assert!(
        key.bytes().all(|b| b.is_ascii_hexdigit()),
        "gate keys must be canonical binary hex, not JSON"
    );
    for changed in [
        format!("{key} "),
        format!("00{key}"),
        "{".to_string(),
        serde_json::to_string(&intent().semantic_key()).unwrap(),
    ] {
        let mut corrupt = json.clone();
        corrupt["gate_memory"][0]["key"] = serde_json::json!(changed);
        corrupt["gate_memory"][0]["compiled_key"] =
            serde_json::to_value(intent().semantic_key()).unwrap();
        let restored: UnifiedLearningState = serde_json::from_value(corrupt).unwrap();
        let mut candidate = nomination(0.95, 0.95);
        assert!(
            !restored
                .calibrate_nomination_with_audit(&mut candidate, None)
                .gate_memory_capped
        );
    }
    let mut oversized = json.clone();
    oversized["gate_memory"][0]["key"] = serde_json::json!("x".repeat(4097));
    let restored: UnifiedLearningState = serde_json::from_value(oversized).unwrap();
    assert!(restored.validate().is_err());
    let mut injected = json;
    injected["gate_memory"][0]["compiled_key"] = serde_json::Value::Null;
    assert_eq!(
        serde_json::from_value::<UnifiedLearningState>(injected).unwrap(),
        state
    );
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
        materialization_id: Some(1),
        admission_id: Some(2),
        execution_id: Some(3),
        execution_result: String::new(),
    };
    let mut state = UnifiedLearningState::default();
    let before = state.action_authority();
    let update = UnifiedLearner.apply(&mut state, episode).unwrap();
    assert!(update.authority_delta < 0.0);
    assert!(state.action_authority() < before);
}

#[test]
fn admitted_effect_without_lineage_does_not_train() {
    let episode = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(14),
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
    let before = state.clone();
    assert_eq!(
        UnifiedLearner.apply(&mut state, episode),
        Err("actuator learning requires materialization, admission, and execution lineage")
    );
    assert_eq!(state, before);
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
        materialization_id: Some(1),
        admission_id: Some(2),
        execution_id: Some(3),
        execution_result: String::new(),
    };
    let mut state = UnifiedLearningState::default();
    let before = state.action_authority();
    let update = UnifiedLearner.apply(&mut state, episode).unwrap();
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
        materialization_id: Some(1),
        admission_id: Some(2),
        execution_id: Some(3),
        execution_result: String::new(),
    };
    let mut state = UnifiedLearningState::default();
    let before = state.clone();
    assert!(UnifiedLearner.apply(&mut state, episode).is_err());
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

#[test]
fn rlcd_lookup_diagnoses_each_nonmatching_stratum_without_calibrating() {
    let mut learning = UnifiedLearningState::default();
    for id in 1..=16 {
        UnifiedLearner
            .apply(&mut learning, rlcd_episode(id, 0.9, false, -0.2))
            .unwrap();
    }
    let original = nomination(0.95, 0.95);
    let mut diagnostics = Vec::new();
    let mut scenarios = Vec::new();
    let mut family = original.clone();
    let UnifiedIntent::ProcessBoost(process) = family.intent.clone() else {
        unreachable!()
    };
    family.intent = UnifiedIntent::ProcessFreeze(process);
    scenarios.push((RlcdLookupOutcome::FamilyMismatch, family, Some(0.30)));
    let mut objective = original.clone();
    objective.expected.objective = ActuatorObjective::Efficiency;
    scenarios.push((RlcdLookupOutcome::ObjectiveMismatch, objective, Some(0.30)));
    scenarios.push((
        RlcdLookupOutcome::PressureMismatch,
        original.clone(),
        Some(0.60),
    ));
    let mut horizon = original.clone();
    horizon.expected.horizon_cycles = 30;
    scenarios.push((RlcdLookupOutcome::HorizonMismatch, horizon, Some(0.30)));
    let mut scope = original.clone();
    scope.identity.world.capability_revision += 1;
    scenarios.push((RlcdLookupOutcome::ScopeMismatch, scope, Some(0.30)));
    let mut stale = original.clone();
    stale.identity.world.revision += 65;
    scenarios.push((RlcdLookupOutcome::Stale, stale, Some(0.30)));

    let before = learning.clone();
    for (reason, mut candidate, pressure) in scenarios {
        let unchanged = candidate.clone();
        let audit = learning.calibrate_nomination_with_audit(&mut candidate, pressure);
        assert_eq!(candidate, unchanged, "{reason:?} must not change authority");
        assert!(!audit.rlcd_record_matched);
        assert_eq!(audit.rlcd_lookup, reason);
        for (prior_reason, prior) in &diagnostics {
            assert_ne!(&audit, prior, "{reason:?} is hidden as {prior_reason:?}");
        }
        assert_ne!(
            audit,
            Default::default(),
            "{reason:?} is silently discarded"
        );
        diagnostics.push((reason, audit));
    }
    assert_eq!(learning, before);
}

#[test]
fn negative_rlcd_survives_restore_and_ordinary_cycle_advance() {
    let mut learning = UnifiedLearningState::default();
    for id in 1..=16 {
        let mut episode = rlcd_episode(id, 0.95, false, -0.4);
        episode.identity = identity_at_revision(2 + id);
        UnifiedLearner.apply(&mut learning, episode).unwrap();
    }
    let serialized = serde_json::to_vec(&learning).unwrap();
    let restored: UnifiedLearningState = serde_json::from_slice(&serialized).unwrap();
    let mut later = nomination(0.95, 0.95);
    later.identity = identity_at_revision(20);
    let audit = restored.calibrate_nomination_with_audit(&mut later, Some(0.30));
    assert!(audit.rlcd_record_mature && audit.rlcd_probability_capped);
    assert_eq!(audit.rlcd_lookup, RlcdLookupOutcome::Ready);
    assert!(later.probability.get() < 0.60);
    assert_eq!(restored.rlcd_summary().harmful_observations, 16);
    assert_eq!(serde_json::to_vec(&restored).unwrap(), serialized);
}

#[test]
fn rlcd_lookup_preserves_every_scope_boundary_and_age_limit() {
    let mut learning = UnifiedLearningState::default();
    for id in 1..=16 {
        UnifiedLearner
            .apply(&mut learning, rlcd_episode(id, 0.9, false, -0.2))
            .unwrap();
    }
    for dimension in 0..9 {
        let mut candidate = nomination(0.95, 0.95);
        match dimension {
            0 => candidate.identity.generation.0 += 1,
            1 => candidate.identity.world.daemon_epoch += 1,
            2 => candidate.identity.world.session_revision += 1,
            3 => candidate.identity.world.capability_revision += 1,
            4 => candidate.identity.world.thermal_revision += 1,
            5 => candidate.identity.world.process_revision += 1,
            6 => candidate.identity.world.workload_id += 1,
            7 => candidate.identity.world.sleeping = true,
            _ => candidate.identity.world.kill_switch = true,
        }
        let before = candidate.clone();
        let audit = learning.calibrate_nomination_with_audit(&mut candidate, Some(0.30));
        let field = [
            "generation",
            "daemon_epoch",
            "session",
            "capabilities",
            "thermal",
            "processes",
            "workload",
            "sleeping",
            "kill_switch",
        ][dimension];
        if matches!(dimension, 0 | 3) {
            assert_eq!(audit.rlcd_lookup, RlcdLookupOutcome::ScopeMismatch);
            let detail = serde_json::to_value(audit.rlcd_scope_mismatch).unwrap();
            assert_eq!(detail[field], true, "missing detail for {field}");
            assert_eq!(candidate, before);
        } else if audit.rlcd_lookup == RlcdLookupOutcome::Ready {
            assert!(audit.rlcd_record_matched);
            assert!(candidate.probability.get() + f32::EPSILON >= 0.60);
            assert!(candidate.probability.get() <= before.probability.get());
        } else {
            assert_eq!(audit.rlcd_lookup, RlcdLookupOutcome::ScopeMismatch);
            assert_eq!(candidate, before);
        }
    }
    for (revision, expected) in [
        (1, RlcdLookupOutcome::Stale),
        (66, RlcdLookupOutcome::Ready),
        (67, RlcdLookupOutcome::Stale),
    ] {
        let mut candidate = nomination(0.95, 0.95);
        candidate.identity = identity_at_revision(revision);
        let audit = learning.calibrate_nomination_with_audit(&mut candidate, Some(0.30));
        assert_eq!(audit.rlcd_lookup, expected);
        assert!(
            audit.rlcd_scope_mismatch.is_empty(),
            "age is not an authority boundary"
        );
        assert_eq!(
            audit.rlcd_probability_capped,
            expected == RlcdLookupOutcome::Ready
        );
    }
    let mut legacy = serde_json::to_value(&learning).unwrap();
    legacy["rlcd_memory"][0]
        .as_object_mut()
        .unwrap()
        .remove("evidence_identity");
    let restored: UnifiedLearningState = serde_json::from_value(legacy).unwrap();
    let mut candidate = nomination(0.95, 0.95);
    let audit = restored.calibrate_nomination_with_audit(&mut candidate, Some(0.30));
    assert_eq!(audit.rlcd_lookup, RlcdLookupOutcome::Legacy);
    assert!(audit.rlcd_legacy_ignored);
    assert_eq!(candidate.probability.get(), 0.95);
}

#[test]
fn single_lookup_preserves_caps_and_authority_across_scopes() {
    let mut learning = UnifiedLearningState::default();
    for n in 0..=32 {
        if n != 0 {
            UnifiedLearner
                .apply(&mut learning, rlcd_episode(n, 0.9, false, -0.2))
                .unwrap();
        }
        for foreign in [false, true] {
            let mut original = nomination(0.95, 0.95);
            if foreign {
                original.identity.world.session_revision += 1;
            }
            let mut joint = original.clone();
            let audit = learning.calibrate_nomination_with_audit(&mut original, Some(0.30));
            let authority = learning.authority_for_nomination(&original, Some(0.30));
            assert_eq!(
                learning.calibrate_and_authorize(&mut joint, Some(0.30)),
                (audit, authority)
            );
            assert_eq!(joint, original);
            if foreign {
                assert!(!audit.rlcd_record_matched);
            }
        }
    }
}

#[test]
fn rlcd_lookup_distinguishes_no_evidence_and_immature_without_granting_authority() {
    let mut learning = UnifiedLearningState::default();
    let mut candidate = nomination(0.95, 0.95);
    let empty = learning.calibrate_nomination_with_audit(&mut candidate, Some(0.30));
    assert_eq!(empty.rlcd_lookup, RlcdLookupOutcome::NoEvidence);
    UnifiedLearner
        .apply(&mut learning, rlcd_episode(1, 0.9, false, -0.2))
        .unwrap();
    let immature = learning.calibrate_nomination_with_audit(&mut candidate, Some(0.30));
    assert_eq!(immature.rlcd_lookup, RlcdLookupOutcome::Immature);
    assert!(immature.rlcd_record_matched);
    assert!(!immature.rlcd_record_mature);
    assert_eq!(candidate.probability.get(), 0.95);
}

#[test]
fn rlcd_scope_diagnostics_saturate_and_old_payloads_do_not_invent_detail() {
    use apollo_engine::engine::unified_cognitive_learning::{
        LearningScopeMismatch, LearningScopeStatus,
    };
    let mut status: LearningScopeStatus = serde_json::from_value(serde_json::json!({
        "schema_version": 1, "total": u64::MAX, "daemon_epoch": u64::MAX,
        "session": u64::MAX,
    }))
    .unwrap();
    let detail = LearningScopeMismatch {
        daemon_epoch: true,
        session: true,
        ..Default::default()
    };
    status.record(detail);
    assert_eq!(status.total, u64::MAX);
    assert_eq!(status.daemon_epoch, u64::MAX);
    assert_eq!(status.session, u64::MAX);
    assert_eq!(status.unknown, 0);
    assert_eq!(status.last, detail);

    let legacy: RlcdLookupStatus = serde_json::from_value(serde_json::json!({
        "schema_version": 1, "evaluated": 17, "scope_mismatch": 17,
        "last": "scope-mismatch",
    }))
    .unwrap();
    assert_eq!(legacy.scope, LearningScopeStatus::default());
    assert_eq!(legacy.scope_mismatch, 17);
    let mut current = legacy;
    current.record_with_scope(RlcdLookupOutcome::ScopeMismatch, detail);
    assert_eq!(current.evaluated, 18);
    assert_eq!(current.scope_mismatch, 18);
    assert_eq!(
        current.scope.total, 1,
        "do not reclassify historical mismatches"
    );
    let json = serde_json::to_value(current).unwrap();
    assert_eq!(
        serde_json::from_value::<RlcdLookupStatus>(json).unwrap(),
        current
    );
}

#[test]
fn rlcd_lookup_terminals_conserve_and_round_trip_with_old_metrics() {
    use apollo_engine::engine::types::RuntimeMetrics;
    let outcomes = [
        RlcdLookupOutcome::NoEvidence,
        RlcdLookupOutcome::FamilyMismatch,
        RlcdLookupOutcome::ObjectiveMismatch,
        RlcdLookupOutcome::PressureMismatch,
        RlcdLookupOutcome::HorizonMismatch,
        RlcdLookupOutcome::Legacy,
        RlcdLookupOutcome::ScopeMismatch,
        RlcdLookupOutcome::Stale,
        RlcdLookupOutcome::Immature,
        RlcdLookupOutcome::Ready,
    ];
    let mut status = RlcdLookupStatus::default();
    for outcome in outcomes {
        status.record(outcome);
    }
    assert_eq!(status.evaluated, 10);
    assert_eq!(status.last, RlcdLookupOutcome::Ready);
    assert_eq!(
        status.evaluated,
        status.no_evidence
            + status.family_mismatch
            + status.objective_mismatch
            + status.pressure_mismatch
            + status.horizon_mismatch
            + status.legacy
            + status.scope_mismatch
            + status.stale
            + status.immature
            + status.ready
    );
    let metrics = RuntimeMetrics {
        cognitive_rlcd_lookup: status,
        ..Default::default()
    };
    let mut json = serde_json::to_value(&metrics).unwrap();
    let restored: RuntimeMetrics = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(restored.cognitive_rlcd_lookup, status);
    json.as_object_mut()
        .unwrap()
        .remove("cognitive_rlcd_lookup");
    let old: RuntimeMetrics = serde_json::from_value(json).unwrap();
    assert_eq!(old.cognitive_rlcd_lookup, RlcdLookupStatus::default());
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
        materialization_id: Some(1),
        admission_id: Some(2),
        execution_id: Some(3),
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
    let update = UnifiedLearner.close(episode).unwrap();
    assert_eq!(update.gate_context, Some(GateOutcome::Blocked));
    assert!(update.actuator_effect.is_none());
}

#[test]
fn planner_conflict_does_not_cap_the_next_nomination() {
    let learner = UnifiedLearner;
    let mut state = UnifiedLearningState::default();
    let authority_before = state.action_authority();

    for offset in 0..3 {
        let episode = LearningEpisode {
            identity: identity(),
            decision_id: DecisionId(400 + offset),
            proposed: intent(),
            gate: GateOutcome::Blocked,
            terminal_reason: "planner-conflict".into(),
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
    let audit = state.calibrate_nomination_with_audit(&mut next, None);
    assert!(!audit.gate_memory_capped);
    assert!((next.probability.get() - 0.95).abs() < f32::EPSILON);
    assert!(next.probability.get() > 0.60);
    assert_eq!(state.action_authority(), authority_before);
    assert_eq!(state.rlcd_summary().observations, 0);
}

#[test]
fn repeated_predictable_block_feeds_future_selection_without_reward() {
    let learner = UnifiedLearner;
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
fn repeated_world_model_veto_caps_the_next_nomination_without_reward() {
    use apollo_engine::engine::unified_cognitive_heads::SOFT_APPLY_PROBABILITY_FLOOR;

    let learner = UnifiedLearner;
    let mut state = UnifiedLearningState::default();
    let authority_before = state.action_authority();
    for offset in 0..2 {
        learner
            .apply(
                &mut state,
                veto_episode(200 + offset, "world-model-utility-veto"),
            )
            .unwrap();
    }
    let mut early = nomination(0.95, 0.95);
    assert!(!state.calibrate_nomination(&mut early, None));
    assert!((early.probability.get() - 0.95).abs() < f32::EPSILON);

    learner
        .apply(&mut state, veto_episode(202, "world-model-utility-veto"))
        .unwrap();
    let mut next = nomination(0.95, 0.95);
    let audit = state.calibrate_nomination_with_audit(&mut next, None);
    assert!(audit.gate_memory_capped);
    assert!(!audit.rlcd_record_matched);
    assert_eq!(next.probability.get(), 0.50);
    assert!(next.probability.get() < SOFT_APPLY_PROBABILITY_FLOOR);
    assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
    assert_eq!(state.action_authority(), authority_before);
    assert_eq!(state.rlcd_summary().observations, 0);

    let mut other = UnifiedLearningState::default();
    for offset in 0..3 {
        learner
            .apply(&mut other, veto_episode(300 + offset, "safety-veto"))
            .unwrap();
    }
    let mut untouched = nomination(0.95, 0.95);
    assert!(!other.calibrate_nomination(&mut untouched, None));
    assert!((untouched.probability.get() - 0.95).abs() < f32::EPSILON);
}

#[test]
fn dispatched_world_model_veto_reaches_the_next_nomination() {
    use apollo_engine::engine::cognitive_contract::CognitiveDecisionContext;
    use apollo_engine::engine::decision_ledger::{
        ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
    };
    use apollo_engine::engine::execute_actions::decision_event_for_root_action;
    use apollo_engine::engine::unified_cognitive_heads::SOFT_APPLY_PROBABILITY_FLOOR;

    let action = RootAction::set_sysctl(
        "vm.compressor_eval_period_in_msecs",
        "500",
        "governor",
        DecisionReason::PressureContext,
    );
    let intent = UnifiedIntent::from_root_action(&action).unwrap();
    let mut ledger = DecisionLedger::new();
    for cycle in 1..=3_u64 {
        let mut events = CycleDecisionEvents::default();
        let mut event = decision_event_for_root_action(
            &action,
            ActuatorDecisionOutcome::Vetoed,
            "world-model-utility-veto".to_string(),
        );
        event.set_cycle(cycle);
        events.push(event);
        let context = CognitiveDecisionContext::try_new(
            identity(),
            intent.clone(),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Efficiency,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
        )
        .unwrap();
        assert_eq!(events.attach_cognitive_contexts(&[context]), 1);
        let settled = ledger.ingest_cycle_events(&mut events);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].envelope.lifecycle, DecisionLifecycle::Vetoed);
        assert_eq!(
            settled[0].envelope.terminal_reason,
            "world-model-utility-veto"
        );
    }
    let ready = ledger.learning_ready(3);
    assert_eq!(ready.len(), 3);
    let mut state = UnifiedLearningState::default();
    let authority = state.action_authority();
    for episode in ready {
        assert_eq!(episode.gate, GateOutcome::Vetoed);
        assert_eq!(episode.terminal_reason, "world-model-utility-veto");
        assert_eq!(episode.proposed, intent);
        assert!(episode.effect.is_none());
        UnifiedLearner.apply(&mut state, episode).unwrap();
    }
    let mut next = ActionNomination::try_new_scored(
        identity(),
        NominationSource::NativeTargeting,
        EvidenceOrigin::try_new(1, SignalFamily::Planning, ExpertId::Native, 1).unwrap(),
        intent,
        ExpectedOutcome {
            objective: ActuatorObjective::Efficiency,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        BoundedProbability::try_new(0.95).unwrap(),
        BoundedProbability::try_new(0.95).unwrap(),
        BoundedProbability::try_new(0.05).unwrap(),
        EvidenceTier::Bronze,
    )
    .unwrap();
    assert!(state.calibrate_nomination(&mut next, None));
    assert_eq!(next.probability.get(), 0.50);
    assert!(next.probability.get() < SOFT_APPLY_PROBABILITY_FLOOR);
    assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
    assert_eq!(state.action_authority(), authority);
    assert_eq!(state.rlcd_summary().observations, 0);
}

fn veto_episode(id: u64, reason: &str) -> LearningEpisode {
    LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(id),
        proposed: intent(),
        gate: GateOutcome::Vetoed,
        terminal_reason: reason.to_string(),
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Bronze,
        attribution: AttributionQuality::ImportedOrUnknown,
        effect: None,
        predicted_effectiveness: None,
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    }
}

#[test]
fn predictable_block_suppression_expires_from_first_block_not_last_refresh() {
    let learner = UnifiedLearner;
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
        materialization_id: Some(1),
        admission_id: Some(2),
        execution_id: Some(3),
        execution_result: String::new(),
    };
    let mut state = UnifiedLearningState::default();
    let before = state.action_authority();
    let update = UnifiedLearner.apply(&mut state, episode).unwrap();
    assert!(update.actuator_effect.is_none());
    assert_eq!(state.action_authority(), before);
}

#[test]
fn rlcd_harmful_gold_history_down_calibrates_the_same_context() {
    let mut state = UnifiedLearningState::default();
    for decision_id in 100..108 {
        // Even though the narrow actuator objective says "effective", negative
        // counterfactual Apollo utility means the decision was not useful.
        UnifiedLearner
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
fn rlcd_legacy_history_is_not_certified_by_one_local_sample() {
    for missing_identity in [false, true] {
        let mut state = UnifiedLearningState::default();
        for id in 100..108 {
            UnifiedLearner
                .apply(&mut state, rlcd_episode(id, 0.9, true, 0.2))
                .unwrap();
        }
        let mut encoded = serde_json::to_value(&state).unwrap();
        for record in encoded["rlcd_memory"].as_array_mut().unwrap() {
            if missing_identity {
                record.as_object_mut().unwrap().remove("evidence_identity");
            } else {
                record["evidence_identity"] = serde_json::Value::Null;
            }
        }
        let mut restored: UnifiedLearningState = serde_json::from_value(encoded).unwrap();
        UnifiedLearner
            .apply(&mut restored, rlcd_episode(999, 0.9, false, -0.5))
            .unwrap();
        let summary = restored.rlcd_summary();
        assert_eq!(summary.observations, 1);
        assert_eq!(summary.mature_records, 0);
        assert!(summary.mean_utility < 0.0);
        assert_eq!(
            restored.authority_for_nomination(&nomination(0.9, 0.9), Some(0.3)),
            restored.action_authority()
        );
    }
}

#[test]
fn unscoped_history_is_preserved_but_cannot_permanently_cap_live_boosts() {
    for missing_identity in [false, true] {
        let mut state = UnifiedLearningState::default();
        for id in 1..=32 {
            UnifiedLearner
                .apply(&mut state, rlcd_episode(id, 0.9, false, -1.0))
                .unwrap();
        }
        let mut json = serde_json::to_value(&state).unwrap();
        for record in json["rlcd_memory"].as_array_mut().unwrap() {
            if missing_identity {
                record.as_object_mut().unwrap().remove("evidence_identity");
            } else {
                record["evidence_identity"] = serde_json::Value::Null;
            }
        }
        let restored: UnifiedLearningState = serde_json::from_value(json).unwrap();
        let before = restored.clone();
        let mut candidate = nomination(0.9, 0.9);
        let audit = restored.calibrate_nomination_with_audit(&mut candidate, Some(0.3));
        assert!(
            !audit.rlcd_probability_capped,
            "unscoped history is not a live veto"
        );
        assert_eq!(candidate.probability.get(), 0.9);
        assert_eq!(
            restored.authority_for_nomination(&candidate, Some(0.3)),
            0.5
        );
        assert_eq!(restored, before);
        assert_eq!(restored.rlcd_summary().observations, 32);
        assert!(restored.action_authority() < 0.01, "history was not reset");
    }
}

#[test]
fn expired_or_foreign_penalties_cannot_stall_a_reversible_family_forever() {
    let mut state = UnifiedLearningState::default();
    for id in 1..=32 {
        UnifiedLearner
            .apply(&mut state, rlcd_episode(id, 0.9, false, -1.0))
            .unwrap();
    }
    for boundary in 0..7 {
        let mut candidate = nomination(0.9, 0.9);
        match boundary {
            0 => candidate.identity.world.revision += 65,
            1 => candidate.identity.world.daemon_epoch += 1,
            2 => candidate.identity.world.session_revision += 1,
            3 => candidate.identity.world.process_revision += 1,
            4 => candidate.identity.world.capability_revision += 1,
            5 => candidate.identity.generation.0 += 1,
            _ => candidate.identity.world.workload_id += 1,
        }
        let changed = state.calibrate_nomination(&mut candidate, Some(0.3));
        if matches!(boundary, 4 | 5) {
            assert!(!changed);
        } else {
            assert!(candidate.probability.get() + f32::EPSILON >= 0.60);
        }
        assert_eq!(
            state.authority_for_nomination(&candidate, Some(0.3)),
            0.5,
            "global penalties must not bypass scope invalidation: {boundary}"
        );
    }
    let mut current = nomination(0.9, 0.9);
    assert!(state.calibrate_nomination(&mut current, Some(0.3)));
    assert!(
        current.probability.get() < 0.6,
        "current measured harm still stops Apply"
    );
}

#[test]
fn fresh_positive_evidence_does_not_restore_an_unrelated_global_penalty() {
    let mut state = UnifiedLearningState::default();
    for id in 1..=32 {
        let mut harmful = rlcd_episode(id, 0.9, false, -1.0);
        harmful.rlcd_feedback.as_mut().unwrap().pressure_before = 0.8;
        UnifiedLearner.apply(&mut state, harmful).unwrap();
    }
    UnifiedLearner
        .apply(&mut state, rlcd_episode(999, 0.9, true, 0.2))
        .unwrap();
    let candidate = nomination(0.9, 0.9);
    assert_eq!(state.authority_for_nomination(&candidate, Some(0.3)), 0.5);
    assert!(
        state.action_authority() < 0.01,
        "historical penalty remains recorded"
    );
    let mut disruptive = candidate;
    disruptive.intent = learning_intents().remove(2);
    assert_eq!(
        state.authority_for_nomination(&disruptive, Some(0.3)),
        state.action_authority()
    );
}

#[test]
fn current_uncalibrated_harm_remains_scoped_and_survives_restore() {
    let mut state = UnifiedLearningState::default();
    for id in 1..=32 {
        let mut episode = rlcd_episode(id, 0.9, false, -1.0);
        episode.rlcd_feedback = None;
        UnifiedLearner.apply(&mut state, episode).unwrap();
    }
    let restored: UnifiedLearningState =
        serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
    let mut candidate = nomination(0.9, 0.9);
    assert_eq!(
        restored.authority_for_nomination(&candidate, Some(0.3)),
        restored.action_authority(),
        "a recent real harm is not the legacy penalty being retired"
    );
    candidate.intent = learning_intents().remove(4);
    assert_eq!(
        restored.authority_for_nomination(&candidate, Some(0.3)),
        0.5,
        "boost harm cannot suppress a different reversible family"
    );
    candidate.intent = intent();
    candidate.identity.world.revision += 65;
    assert_eq!(
        restored.authority_for_nomination(&candidate, Some(0.3)),
        0.5
    );
    candidate.identity = identity();
    candidate.identity.world.daemon_epoch += 1;
    assert_eq!(
        restored.authority_for_nomination(&candidate, Some(0.3)),
        0.5
    );
    let mut transferred = nomination(0.9, 0.9);
    transferred.identity.world.daemon_epoch += 1;
    let audit = restored.calibrate_nomination_with_audit(&mut transferred, Some(0.3));
    assert!(transferred.probability.get() + f32::EPSILON >= 0.60);
    assert!(transferred.probability.get() <= 0.9);
    assert!(
        !audit.rlcd_record_matched
            || audit.rlcd_lookup == RlcdLookupOutcome::Ready
            || audit.rlcd_lookup == RlcdLookupOutcome::Immature
    );
}

#[test]
fn calibrated_history_can_transfer_across_a_restart_without_granting_authority() {
    let mut state = UnifiedLearningState::default();
    for id in 1..=16 {
        UnifiedLearner
            .apply(&mut state, rlcd_episode(id, 0.85, true, 0.3))
            .unwrap();
    }
    let mut same_boot = nomination(0.9, 0.9);
    let current = state.calibrate_nomination_with_audit(&mut same_boot, Some(0.30));
    assert_eq!(current.rlcd_lookup, RlcdLookupOutcome::Ready);

    let mut restarted = nomination(0.9, 0.9);
    restarted.identity.world.daemon_epoch += 1;
    restarted.identity.world.process_revision += 1;
    let audit = state.calibrate_nomination_with_audit(&mut restarted, Some(0.30));
    assert_eq!(audit.rlcd_lookup, RlcdLookupOutcome::Ready);
    assert!(audit.rlcd_record_matched);
    assert!(restarted.probability.get() + f32::EPSILON >= 0.60);
    assert!(restarted.probability.get() <= 0.9);
    assert_eq!(state.authority_for_nomination(&restarted, Some(0.30)), 0.5);

    let mut other_generation = restarted.clone();
    other_generation.identity.generation.0 += 1;
    let before = other_generation.clone();
    let rejected = state.calibrate_nomination_with_audit(&mut other_generation, Some(0.30));
    assert_eq!(rejected.rlcd_lookup, RlcdLookupOutcome::ScopeMismatch);
    assert_eq!(other_generation, before);
}

#[test]
fn rlcd_out_of_order_feedback_preserves_newer_statistics_and_stamp() {
    let mut state = UnifiedLearningState::default();
    for id in 100..108 {
        let mut episode = rlcd_episode(id, 0.9, false, -0.2);
        episode.identity = identity_at_revision(10);
        UnifiedLearner.apply(&mut state, episode).unwrap();
    }
    let mut late = rlcd_episode(999, 0.9, true, 0.2);
    late.identity = identity_at_revision(9);
    UnifiedLearner.apply(&mut state, late).unwrap();
    assert_eq!(state.rlcd_summary().observations, 9);
    assert_eq!(state.rlcd_summary().mature_records, 1);
    let encoded = serde_json::to_value(&state).unwrap();
    assert_eq!(
        encoded["rlcd_memory"][0]["evidence_identity"]["world"]["revision"],
        10
    );
}

#[test]
fn rlcd_fresh_feedback_renews_stable_scope_after_inactivity_but_not_a_boundary() {
    for boundary in 0..4 {
        let mut state = UnifiedLearningState::default();
        for id in 100..108 {
            UnifiedLearner
                .apply(&mut state, rlcd_episode(id, 0.9, true, 0.2))
                .unwrap();
        }
        let mut next = rlcd_episode(999, 0.9, false, -0.2);
        next.identity = identity_at_revision(100);
        match boundary {
            1 => next.identity.world.daemon_epoch += 1,
            2 => next.identity.world.session_revision += 1,
            3 => next.identity.generation = GenerationId(5),
            _ => {}
        }
        UnifiedLearner.apply(&mut state, next).unwrap();
        assert_eq!(
            state.rlcd_summary().observations,
            if boundary == 0 { 9 } else { 1 }
        );
    }
}

#[test]
fn rlcd_good_history_never_inflates_the_current_producer_score() {
    let mut state = UnifiedLearningState::default();
    for decision_id in 200..208 {
        UnifiedLearner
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
        UnifiedLearner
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
        UnifiedLearner
            .apply(&mut state, rlcd_episode(decision_id, 0.90, false, -0.20))
            .unwrap();
    }
    let mut sparse = nomination(0.90, 0.90);
    assert!(!state.calibrate_nomination(&mut sparse, Some(0.30)));
    assert_eq!(sparse.probability.get(), 0.90);

    UnifiedLearner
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
        UnifiedLearner.apply(&mut state, episode),
        Err("rlcd feedback cannot train an ineligible actuator effect")
    );
    assert_eq!(state, before);
}

#[test]
fn rlcd_capacity_evicts_the_stalest_record_and_oversized_restore_fails_closed() {
    let mut state = UnifiedLearningState::default();
    for decision_id in 500..508 {
        UnifiedLearner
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
                UnifiedLearner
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
    UnifiedLearner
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

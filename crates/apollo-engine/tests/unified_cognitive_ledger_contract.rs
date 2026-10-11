use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::cognitive_contract::{
    BoundedProbability, BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity,
    CognitiveProcessTarget, ExpectedOutcome, IntentRationale, OutcomeDirection, ProcessIntent,
    UnifiedIntent,
};
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionEnvelope,
    DecisionId, DecisionLedger, DecisionLifecycle, ResolvedDecisionEpisode,
};
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use apollo_engine::engine::unified_cognitive_learning::GateOutcome;
use apollo_engine::engine::world_state::WorldIdentity;

#[test]
fn materialization_stamp_survives_sanitize_restore_and_ledger_ingest() {
    let mut stamped = context(3);
    assert!(stamped.materialization_id().is_none());
    stamped.stamp_materialization(0, "materialized");
    assert!(stamped.materialization_id().is_none());
    stamped.stamp_materialization(41, "materialized");
    let sanitized = stamped.clone().sanitized().expect("context stays valid");
    assert_eq!(sanitized.materialization_id(), Some(41));
    assert_eq!(sanitized.materialization_reason(), "materialized");
    let mut scored = CognitiveDecisionContext::try_new_scored(
        identity(),
        intent(),
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 3,
        },
        BoundedProbability::try_new(0.70).unwrap(),
        BoundedProbability::try_new(0.70).unwrap(),
    )
    .unwrap();
    scored.stamp_materialization(41, "materialized");
    let admission_id = apollo_engine::engine::cognitive_contract::admission_id_for(41, "admitted");
    assert_ne!(admission_id, 41);
    assert_ne!(
        admission_id,
        apollo_engine::engine::cognitive_contract::admission_id_for(41, "safety:protected")
    );
    scored.stamp_admission(0, "admitted");
    assert!(scored.admission_id().is_none());
    scored.stamp_admission(admission_id, "admitted");
    let execution_id =
        apollo_engine::engine::cognitive_contract::execution_id_for(admission_id, "applied");
    assert_ne!(
        execution_id,
        apollo_engine::engine::cognitive_contract::execution_id_for(admission_id, "failed")
    );
    scored.stamp_execution(execution_id, "applied");
    scored.stamp_execution(
        apollo_engine::engine::cognitive_contract::execution_id_for(admission_id, "failed"),
        "failed",
    );
    assert_eq!(scored.execution_result(), "applied");
    scored.stamp_admission(
        apollo_engine::engine::cognitive_contract::admission_id_for(41, "safety:protected"),
        "safety:protected",
    );
    assert_eq!(scored.admission_reason(), "admitted");
    let sanitized = scored.sanitized().expect("scored context stays valid");
    assert_eq!(sanitized.proposal_probability().unwrap().get(), 0.70);
    assert_eq!(sanitized.admission_id(), Some(admission_id));
    assert_eq!(sanitized.admission_reason(), "admitted");
    assert_eq!(sanitized.execution_id(), Some(execution_id));
    assert_eq!(sanitized.execution_result(), "applied");

    let encoded = serde_json::to_string(&sanitized).expect("context encodes");
    let restored: CognitiveDecisionContext =
        serde_json::from_str(&encoded).expect("context restores");
    assert_eq!(restored.materialization_id(), Some(41));
    assert_eq!(restored.materialization_reason(), "materialized");
    assert_eq!(restored.admission_id(), Some(admission_id));
    assert_eq!(restored.admission_reason(), "admitted");
    assert_eq!(restored.execution_id(), Some(execution_id));
    assert_eq!(restored.execution_result(), "applied");

    let legacy = serde_json::to_string(&context(3)).expect("unstamped context encodes");
    let legacy: CognitiveDecisionContext =
        serde_json::from_str(&legacy).expect("old context restores");
    assert!(legacy.materialization_id().is_none());
    assert!(legacy.materialization_reason().is_empty());
    assert!(legacy.admission_id().is_none());
    assert!(legacy.admission_reason().is_empty());
    assert!(legacy.execution_id().is_none());
    assert!(legacy.execution_result().is_empty());

    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "interaction_qos:boost",
            "Editor",
            10,
            ActuatorDecisionOutcome::Applied,
            "test",
            "applied",
        )
        .with_cognitive_context(sanitized),
    );
    let resolved = ledger.ingest_cycle_events(&mut events).pop().unwrap();
    let stored = resolved
        .envelope
        .cognitive_context
        .as_ref()
        .expect("ledger keeps the proposal context");
    assert_eq!(stored.materialization_id(), Some(41));
    assert_eq!(stored.materialization_reason(), "materialized");
    assert_eq!(stored.admission_id(), Some(admission_id));
    assert_eq!(stored.admission_reason(), "admitted");
    let episode = resolved
        .to_unified_learning_episode()
        .expect("the stamped context is the learning handoff");
    assert_eq!(episode.decision_id, resolved.id);
    assert_eq!(episode.materialization_id, Some(41));
    assert_eq!(episode.admission_id, Some(admission_id));
    assert_eq!(episode.execution_id, Some(execution_id));
    assert_eq!(episode.execution_result, "applied");
    assert!(episode.effect.is_none());
    assert!(episode.rlcd_feedback.is_none());
}

#[test]
fn ledger_preserves_the_typed_intent_that_reached_actuation() {
    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "interaction_qos:boost",
            "Editor",
            10,
            ActuatorDecisionOutcome::Applied,
            "test",
            "applied",
        )
        .with_cognitive_context(context(3)),
    );
    let resolved = ledger.ingest_cycle_events(&mut events).pop().unwrap();
    let learning = resolved.to_unified_learning_episode().unwrap();
    assert_eq!(learning.proposed, intent());
    assert_eq!(learning.identity, identity());
}

#[test]
fn learning_episode_uses_the_proposal_time_probability() {
    let scored = CognitiveDecisionContext::try_new_scored(
        identity(),
        intent(),
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        BoundedProbability::try_new(0.73).unwrap(),
        BoundedProbability::try_new(0.61).unwrap(),
    )
    .unwrap();
    let resolved = ResolvedDecisionEpisode {
        id: DecisionId(55),
        lifecycle: DecisionLifecycle::Settled,
        envelope: DecisionEnvelope {
            cognitive_context: Some(scored),
            lifecycle: DecisionLifecycle::Applied,
            ..DecisionEnvelope::default()
        },
        ..ResolvedDecisionEpisode::default()
    };

    let learning = resolved.to_unified_learning_episode().unwrap();
    let probability = learning.predicted_effectiveness.unwrap();
    assert!((probability - 0.73).abs() <= 0.0001);
}

#[test]
fn scored_cognitive_context_fails_closed_on_hostile_persisted_probability() {
    let scored = CognitiveDecisionContext::try_new_scored(
        identity(),
        intent(),
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        BoundedProbability::try_new(0.73).unwrap(),
        BoundedProbability::try_new(0.61).unwrap(),
    )
    .unwrap();
    let mut encoded = serde_json::to_value(scored).unwrap();
    encoded["proposal_probability_q"] = serde_json::json!(65535);
    let hostile: CognitiveDecisionContext = serde_json::from_value(encoded).unwrap();
    assert!(hostile.sanitized().is_none());

    let legacy = context(5);
    assert!(legacy.proposal_probability().is_none());
    assert!(legacy.proposal_confidence().is_none());
}

#[test]
fn archived_blocked_decision_trains_the_real_gate_outcome() {
    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "interaction_qos:boost",
            "Editor",
            20,
            ActuatorDecisionOutcome::Blocked,
            "test",
            "safety-blocked",
        )
        .with_cognitive_context(context(3)),
    );
    let archived = ledger.ingest_cycle_events(&mut events).pop().unwrap();
    assert_eq!(
        archived.lifecycle,
        apollo_engine::engine::decision_ledger::DecisionLifecycle::Settled
    );
    assert_eq!(
        archived.envelope.lifecycle,
        apollo_engine::engine::decision_ledger::DecisionLifecycle::Blocked
    );
    let ready = ledger.learning_ready(20);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].gate, GateOutcome::Blocked);
}

#[test]
fn applied_decision_never_turns_horizon_timeout_into_a_fake_no_effect_sample() {
    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "interaction_qos:boost",
            "Editor",
            30,
            ActuatorDecisionOutcome::Applied,
            "test",
            "applied",
        )
        .with_cognitive_context(context(3)),
    );
    let archived = ledger.ingest_cycle_events(&mut events).pop().unwrap();
    assert!(ledger.learning_ready(32).is_empty());
    assert!(
        ledger.learning_ready(3_300).is_empty(),
        "elapsed cycles alone are not empirical evidence"
    );
    assert!(ledger.censor_empirical_outcome(archived.id));
    let ready = ledger.learning_ready(3_300);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].gate, GateOutcome::Admitted);
    assert_eq!(ready[0].tier, EvidenceTier::Bronze);
    assert!(ready[0].effect.is_none());
    assert!(ledger.acknowledge_learning(ready[0].decision_id));
    assert!(ledger.learning_ready(33).is_empty());
}

#[test]
fn locally_reverted_recovery_waits_for_empirical_closure_instead_of_learning_from_the_receipt() {
    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "boost:effect_reconcile",
            "pid:412",
            34,
            ActuatorDecisionOutcome::Reverted,
            "effect-ledger-reconcile",
            "ttl released",
        )
        .with_cognitive_context(context(3)),
    );
    let archived = ledger.ingest_cycle_events(&mut events).pop().unwrap();

    assert!(ledger.learning_ready(35).is_empty());
    assert!(
        ledger.learning_ready(3_500).is_empty(),
        "rollback syscall success is not a measured recovery"
    );
    assert!(ledger.censor_empirical_outcome(archived.id));
    let ready = ledger.learning_ready(3_500);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].gate, GateOutcome::Reverted);
    assert_eq!(ready[0].tier, EvidenceTier::Bronze);
    assert!(ready[0].effect.is_none());
}

#[test]
fn reverted_child_keeps_parent_cognitive_context_without_gaining_applied_authority() {
    let mut ledger = DecisionLedger::new();
    let parent_context = context(3);
    let mut applied = CycleDecisionEvents::default();
    applied.push(
        ActuatorDecisionEvent::local(
            "boost:background",
            "pid:412",
            36,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "applied",
        )
        .with_cognitive_context(parent_context.clone()),
    );
    let parent = ledger.ingest_cycle_events(&mut applied).pop().unwrap();
    assert!(parent.authority_eligible);
    assert_eq!(
        ledger.cognitive_context_for(parent.id),
        Some(parent_context.clone())
    );

    let mut reverted = ActuatorDecisionEvent::local(
        "boost:effect_reconcile",
        "pid:412",
        40,
        ActuatorDecisionOutcome::Reverted,
        "effect-ledger-reconcile",
        "ttl released",
    )
    .with_cognitive_context(
        ledger
            .cognitive_context_for(parent.id)
            .expect("rollback inherits the exact parent context"),
    );
    reverted.proposal.hierarchy.parent = Some(parent.id);
    let mut events = CycleDecisionEvents::default();
    events.push(reverted);
    let recovery = ledger.ingest_cycle_events(&mut events).pop().unwrap();

    assert_eq!(recovery.envelope.hierarchy.parent, Some(parent.id));
    assert_eq!(recovery.envelope.cognitive_context, Some(parent_context));
    assert!(
        !recovery.authority_eligible,
        "recovery is never Applied authority"
    );
    assert!(
        recovery.empirical_intervention_eligible(),
        "a local Reverted intervention may still carry measured recovery evidence"
    );
}

#[test]
fn explicit_downstream_capacity_loss_abandons_learning_without_fabricating_an_outcome() {
    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "boost:background",
            "pid:512",
            40,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "applied",
        )
        .with_cognitive_context(context(4)),
    );
    let archived = ledger.ingest_cycle_events(&mut events).pop().unwrap();
    assert!(ledger.has_learning_pending(archived.id));
    assert_eq!(ledger.learning_abandoned_total(), 0);

    assert!(ledger.abandon_learning(archived.id));
    assert!(!ledger.has_learning_pending(archived.id));
    assert_eq!(ledger.learning_abandoned_total(), 1);
    assert!(
        archived.envelope.observed_outcome.is_none(),
        "capacity loss must not be rewritten as a fake no-effect measurement"
    );
}

#[test]
fn pending_capacity_expiry_enters_the_same_learning_outbox() {
    let mut ledger = DecisionLedger::new();
    for index in 0..=apollo_engine::engine::decision_ledger::MAX_PENDING_DECISIONS {
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                format!("interaction_qos:boost:{index}"),
                "Editor",
                100 + index as u64,
                ActuatorDecisionOutcome::Pending,
                "test",
                "queued",
            )
            .with_correlation(index as u64 + 1)
            .with_cognitive_context(context(3)),
        );
        ledger.ingest_cycle_events(&mut events);
    }
    let ready = ledger.learning_ready(1_000);
    assert!(ready
        .iter()
        .any(|episode| episode.gate == GateOutcome::Expired));
}

#[test]
fn learning_capacity_loss_preserves_the_lost_decision_identity_across_restart() {
    let mut ledger = DecisionLedger::new();
    let learning_capacity = apollo_engine::engine::decision_ledger::MAX_PENDING_DECISIONS
        + apollo_engine::engine::decision_ledger::MAX_RECENT_DECISIONS
        + apollo_engine::engine::decision_ledger::MAX_EPISODIC_DECISIONS;
    let mut first_id = None;
    for index in 0..=learning_capacity {
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                format!("test:block:{index}"),
                "Editor",
                5_000 + index as u64,
                ActuatorDecisionOutcome::Blocked,
                "test",
                "blocked",
            )
            .with_cognitive_context(context(3)),
        );
        let episode = ledger.ingest_cycle_events(&mut events).pop().unwrap();
        first_id.get_or_insert(episode.id);
    }
    let first_id = first_id.unwrap();
    assert_eq!(ledger.learning_pending_dropped_total(), 1);
    assert!(ledger.learning_loss_pending(first_id));
    assert!(!ledger.has_learning_pending(first_id));

    let encoded = serde_json::to_vec(&ledger).unwrap();
    let mut restored: DecisionLedger = serde_json::from_slice(&encoded).unwrap();
    assert!(restored.learning_loss_pending(first_id));
    assert!(restored.acknowledge_learning_loss(first_id));
    assert!(!restored.learning_loss_pending(first_id));
}

#[test]
fn restart_abandons_pending_cognitive_work_into_the_learning_outbox() {
    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "spotlight:disable",
            "spotlight",
            40,
            ActuatorDecisionOutcome::Pending,
            "test",
            "queued",
        )
        .with_correlation(99)
        .with_cognitive_context(context(3)),
    );
    ledger.ingest_cycle_events(&mut events);
    assert_eq!(ledger.pending_len(), 1);

    assert_eq!(ledger.abandon_pending_on_restart(0), 1);
    assert_eq!(ledger.pending_len(), 0);
    let ready = ledger.learning_ready(0);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].gate, GateOutcome::Expired);
}

#[test]
fn root_action_chokepoint_attaches_the_same_typed_intent() {
    let action = apollo_engine::engine::types::RootAction::BoostProcess {
        pid: 7,
        name: "Editor".into(),
        reason: "interactive".into(),
        decision_reason: DecisionReason::InteractiveFocus,
        start_sec: 8,
        start_usec: 0,
    };
    let event = apollo_engine::engine::execute_actions::decision_event_for_root_action(
        &action,
        ActuatorDecisionOutcome::Applied,
        "applied".into(),
    );
    assert_eq!(event.proposal.unified_intent, Some(intent()));
}

fn identity() -> CognitiveIdentity {
    CognitiveIdentity::try_new(
        WorldIdentity {
            daemon_epoch: 1,
            revision: 1,
            capability_revision: 1,
            ..WorldIdentity::default()
        },
        GenerationId(1),
    )
    .unwrap()
}

fn context(horizon_cycles: u16) -> CognitiveDecisionContext {
    CognitiveDecisionContext::try_new(
        identity(),
        intent(),
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles,
        },
    )
    .unwrap()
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

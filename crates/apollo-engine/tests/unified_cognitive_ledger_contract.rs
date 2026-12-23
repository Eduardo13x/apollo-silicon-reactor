use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::cognitive_contract::{
    BoundedProbability, BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity,
    CognitiveProcessTarget, ExpectedOutcome, IntentRationale, OutcomeDirection, ProcessIntent,
    ProposalId, UnifiedIntent,
};
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionEnvelope,
    DecisionId, DecisionLedger, DecisionLifecycle, ResolvedDecisionEpisode,
};
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use apollo_engine::engine::unified_cognitive_learning::GateOutcome;
use apollo_engine::engine::world_state::WorldIdentity;

fn dispatch_context(sequence: u32) -> CognitiveDecisionContext {
    let mut context = CognitiveDecisionContext::try_new_scored_with_proposal(
        identity(),
        intent(),
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        BoundedProbability::try_new(0.8).unwrap(),
        BoundedProbability::try_new(0.7).unwrap(),
        Some(ProposalId::new(identity(), sequence)),
    )
    .unwrap();
    context.stamp_materialization(u64::from(sequence) + 1, "materialized");
    context.stamp_admission(u64::from(sequence) + 100, "admitted");
    context
}

fn dispatch_event() -> ActuatorDecisionEvent {
    ActuatorDecisionEvent::local(
        "boost:editor",
        "Editor",
        10,
        ActuatorDecisionOutcome::Applied,
        "test",
        "applied",
    )
    .with_unified_intent(intent())
}

#[test]
fn dispatch_attachment_does_not_reuse_a_prebound_candidate() {
    let first = dispatch_context(1);
    let second = dispatch_context(2);
    let mut completed = first.clone();
    completed.stamp_execution(500, "applied");
    let mut events = CycleDecisionEvents::default();
    events.push(dispatch_event());
    events.push(dispatch_event().with_cognitive_context(completed));
    assert_eq!(
        events.attach_cognitive_contexts(&[first.clone(), second.clone()]),
        1
    );
    assert_eq!(
        events.as_slice()[0]
            .proposal
            .cognitive_context
            .as_ref()
            .unwrap()
            .proposal_id(),
        second.proposal_id()
    );
    events.stamp_execution_lineage();
    assert!(events.contains_cognitive_context(&first));
    assert!(events.contains_cognitive_context(&second));
    assert!(!events.contains_cognitive_context(&dispatch_context(3)));
}

#[test]
fn dispatch_attachment_is_idempotent_with_duplicate_inputs() {
    let context = dispatch_context(1);
    let contexts = [context.clone(), context];
    let mut events = CycleDecisionEvents::default();
    for _ in 0..3 {
        events.push(dispatch_event());
    }
    assert_eq!(events.attach_cognitive_contexts(&contexts), 1);
    assert_eq!(events.attach_cognitive_contexts(&contexts), 0);
    assert_eq!(
        events
            .as_slice()
            .iter()
            .filter(|event| event.proposal.cognitive_context.is_some())
            .count(),
        1
    );
}

#[test]
fn dispatch_attachment_preserves_legacy_admission_identity() {
    let mut encoded = serde_json::to_value(dispatch_context(1)).unwrap();
    encoded.as_object_mut().unwrap().remove("proposal_id");
    let legacy: CognitiveDecisionContext = serde_json::from_value(encoded).unwrap();
    let mut completed = legacy.clone();
    completed.stamp_execution(500, "applied");
    let mut events = CycleDecisionEvents::default();
    events.push(dispatch_event().with_cognitive_context(completed));
    events.push(dispatch_event());
    assert_eq!(
        events.attach_cognitive_contexts(std::slice::from_ref(&legacy)),
        0
    );
    assert!(events.contains_cognitive_context(&legacy));
}

#[test]
fn a_later_projection_does_not_consume_an_earlier_context() {
    let first_id = ProposalId::new(identity(), 19);
    let second_id = ProposalId::new(identity(), 20);
    let first = CognitiveDecisionContext::try_new_scored_with_proposal(
        identity(),
        intent(),
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        BoundedProbability::try_new(0.80).unwrap(),
        BoundedProbability::try_new(0.70).unwrap(),
        Some(first_id),
    )
    .unwrap();
    let second_intent = UnifiedIntent::ProcessBoost(ProcessIntent {
        target: CognitiveProcessTarget::try_new(9, "Notes".into(), 8, 0).unwrap(),
        rationale: IntentRationale {
            reason: "interactive".into(),
            decision_reason: DecisionReason::InteractiveFocus,
        },
    });
    let second = CognitiveDecisionContext::try_new_scored_with_proposal(
        identity(),
        second_intent,
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        BoundedProbability::try_new(0.80).unwrap(),
        BoundedProbability::try_new(0.70).unwrap(),
        Some(second_id),
    )
    .unwrap();
    let mut contexts = [first.clone(), second.clone()];
    assert!(
        apollo_engine::engine::cognitive_contract::stamp_materialization_for_proposal(
            &mut contexts,
            second_id,
            90,
            "materialized",
        )
    );
    assert!(contexts[0].materialization_id().is_none());
    assert_eq!(contexts[1].materialization_id(), Some(90));
    assert!(
        apollo_engine::engine::cognitive_contract::stamp_materialization_for_proposal(
            &mut contexts,
            first_id,
            80,
            "materialized",
        )
    );
    assert_eq!(contexts[0].materialization_id(), Some(80));
    assert_eq!(contexts[0].proposal_id(), Some(first_id));
    assert_eq!(contexts[1].proposal_id(), Some(second_id));
    assert!(
        !apollo_engine::engine::cognitive_contract::stamp_materialization_for_proposal(
            &mut contexts,
            second_id,
            91,
            "materialized",
        )
    );
    assert_eq!(contexts[1].materialization_id(), Some(90));
}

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
fn proposal_identity_survives_sanitize_serde_and_legacy_restore() {
    let identity = identity();
    let proposal_id = ProposalId::new(identity, 7);
    let context = CognitiveDecisionContext::try_new_scored_with_proposal(
        identity,
        intent(),
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        BoundedProbability::try_new(0.73).unwrap(),
        BoundedProbability::try_new(0.61).unwrap(),
        Some(proposal_id),
    )
    .unwrap();

    let encoded = serde_json::to_value(context).unwrap();
    let restored: CognitiveDecisionContext = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(restored.proposal_id(), Some(proposal_id));
    assert_eq!(
        restored.clone().sanitized().unwrap().proposal_id(),
        Some(proposal_id)
    );

    let mut legacy = encoded;
    legacy.as_object_mut().unwrap().remove("proposal_id");
    let legacy: CognitiveDecisionContext = serde_json::from_value(legacy).unwrap();
    assert_eq!(legacy.proposal_id(), None);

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
        .with_cognitive_context(restored),
    );
    let resolved = ledger.ingest_cycle_events(&mut events).pop().unwrap();
    assert_eq!(
        resolved
            .envelope
            .cognitive_context
            .as_ref()
            .and_then(CognitiveDecisionContext::proposal_id),
        Some(proposal_id)
    );
    assert_eq!(
        resolved.to_unified_learning_episode().unwrap().decision_id,
        resolved.id
    );
}

#[test]
fn proposal_lineage_survives_execution_restart_without_fake_learning_handoff() {
    let proposal_id = ProposalId::new(identity(), 19);
    let mut proposal_context = CognitiveDecisionContext::try_new_scored_with_proposal(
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
        Some(proposal_id),
    )
    .unwrap();
    proposal_context.stamp_materialization(71, "materialized");
    proposal_context.stamp_admission(
        apollo_engine::engine::cognitive_contract::admission_id_for(71, "admitted"),
        "admitted",
    );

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
        .with_cognitive_context(proposal_context),
    );
    events.stamp_execution_lineage();
    let execution_context = events.as_slice()[0]
        .proposal
        .cognitive_context
        .as_ref()
        .expect("execution receipt retains cognitive context");
    assert_eq!(execution_context.proposal_id(), Some(proposal_id));
    assert_eq!(execution_context.execution_result(), "applied");

    let mut ledger = DecisionLedger::new();
    let resolved = ledger.ingest_cycle_events(&mut events).pop().unwrap();
    let decision_id = resolved.id;
    assert_eq!(
        resolved
            .envelope
            .cognitive_context
            .as_ref()
            .and_then(CognitiveDecisionContext::proposal_id),
        Some(proposal_id)
    );
    assert_eq!(
        resolved
            .envelope
            .cognitive_context
            .as_ref()
            .unwrap()
            .execution_result(),
        "applied"
    );

    let encoded = serde_json::to_vec(&ledger).unwrap();
    let restored: DecisionLedger = serde_json::from_slice(&encoded).unwrap();
    let restored_context = restored
        .cognitive_context_for(decision_id)
        .expect("restart restores durable proposal lineage");
    assert_eq!(restored_context.proposal_id(), Some(proposal_id));
    assert_eq!(restored_context.execution_result(), "applied");

    let learning = restored.learning_ready(10);
    assert!(
        learning.is_empty(),
        "execution alone must not become reward before measured outcome or censoring"
    );
}

#[test]
fn proposal_lineage_keeps_every_execution_terminal_bronze_without_measured_truth() {
    let outcomes = [
        (ActuatorDecisionOutcome::Applied, GateOutcome::Admitted),
        (ActuatorDecisionOutcome::Blocked, GateOutcome::Blocked),
        (ActuatorDecisionOutcome::Failed, GateOutcome::Failed),
        (ActuatorDecisionOutcome::NoOp, GateOutcome::NoOp),
        (ActuatorDecisionOutcome::Reverted, GateOutcome::Reverted),
        (ActuatorDecisionOutcome::Rejected, GateOutcome::Rejected),
        (ActuatorDecisionOutcome::Vetoed, GateOutcome::Vetoed),
        (ActuatorDecisionOutcome::Expired, GateOutcome::Expired),
    ];

    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    let proposal_ids: Vec<_> = outcomes
        .iter()
        .enumerate()
        .map(|(sequence, (outcome, _))| {
            let proposal_id = ProposalId::new(identity(), sequence as u32);
            let context = CognitiveDecisionContext::try_new_scored_with_proposal(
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
                Some(proposal_id),
            )
            .unwrap();
            events.push(
                ActuatorDecisionEvent::local(
                    "interaction_qos:boost",
                    "Editor",
                    10,
                    *outcome,
                    "test",
                    "terminal-matrix",
                )
                .with_cognitive_context(context),
            );
            proposal_id
        })
        .collect();

    events.stamp_execution_lineage();
    let episodes = ledger.ingest_cycle_events(&mut events);
    assert_eq!(episodes.len(), outcomes.len());
    for ((episode, proposal_id), (_, expected_gate)) in
        episodes.iter().zip(proposal_ids).zip(outcomes)
    {
        let context = episode
            .envelope
            .cognitive_context
            .as_ref()
            .expect("terminal keeps proposal lineage");
        assert_eq!(context.proposal_id(), Some(proposal_id));
        let learning = episode.to_unified_learning_episode().unwrap();
        assert_eq!(learning.decision_id, episode.id);
        assert_eq!(learning.gate, expected_gate);
        assert_eq!(learning.tier, EvidenceTier::Bronze);
        assert!(learning.effect.is_none());
        assert!(learning.rlcd_feedback.is_none());
    }
}

#[test]
fn proposal_identity_must_match_the_decision_world_and_generation() {
    let decision_identity = identity();
    let foreign_identity = CognitiveIdentity::try_new(
        decision_identity.world,
        GenerationId(decision_identity.generation.0.saturating_add(1)),
    )
    .unwrap();
    let result = CognitiveDecisionContext::try_new_scored_with_proposal(
        decision_identity,
        intent(),
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        BoundedProbability::try_new(0.73).unwrap(),
        BoundedProbability::try_new(0.61).unwrap(),
        Some(ProposalId::new(foreign_identity, 7)),
    );

    assert_eq!(result.unwrap_err(), "proposal identity mismatch");

    let valid = CognitiveDecisionContext::try_new_scored_with_proposal(
        decision_identity,
        intent(),
        BoundedSupportSet::new(),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        BoundedProbability::try_new(0.73).unwrap(),
        BoundedProbability::try_new(0.61).unwrap(),
        Some(ProposalId::new(decision_identity, 7)),
    )
    .unwrap();
    let mut hostile = serde_json::to_value(valid).unwrap();
    hostile["proposal_id"]["identity"]["generation"] = serde_json::json!(2);
    let hostile: CognitiveDecisionContext = serde_json::from_value(hostile).unwrap();
    assert!(hostile.sanitized().is_none());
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
    assert!(
        !ledger.has_learning_pending(recovery.id),
        "a child undo is not a second unified lesson"
    );
    assert!(ledger.has_learning_pending(parent.id));
}

#[test]
fn restored_foreign_pending_cannot_supply_cognition_to_physical_undo_child() {
    let mut ledger = DecisionLedger::new();
    let authentic = context(3);
    let foreign = context(9);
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
        .with_cognitive_context(authentic.clone()),
    );
    let parent = ledger.ingest_cycle_events(&mut applied).pop().unwrap();
    assert_eq!(ledger.cognitive_context_for(parent.id), Some(authentic));

    let mut other = DecisionLedger::new();
    let mut pending_events = CycleDecisionEvents::default();
    pending_events.push(
        ActuatorDecisionEvent::local(
            "boost:background",
            "pid:412",
            37,
            ActuatorDecisionOutcome::Pending,
            "actuation-broker",
            "submitted",
        )
        .with_cognitive_context(foreign.clone())
        .with_correlation(991),
    );
    assert!(other.ingest_cycle_events(&mut pending_events).is_empty());
    let other_json = serde_json::to_value(&other).unwrap();
    let mut forged = other_json["pending"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    forged["id"] = serde_json::json!(parent.id.0 + 100);

    let mut persisted = serde_json::to_value(&ledger).unwrap();
    persisted["pending"]
        .as_object_mut()
        .unwrap()
        .insert(parent.id.0.to_string(), forged);
    persisted["pending_order"] = serde_json::json!([parent.id.0]);
    let mut restored: DecisionLedger = serde_json::from_value(persisted).unwrap();
    assert!(restored.cognitive_context_for(parent.id).is_none());
    assert_eq!(restored.abandon_pending_on_restart(40), 1);
    assert!(
        restored.cognitive_context_for(parent.id).is_none(),
        "the most recent Expired/poisoned owner is not an Applied parent"
    );

    let mut undo = ActuatorDecisionEvent::local(
        "boost:effect_reconcile",
        "pid:412",
        41,
        ActuatorDecisionOutcome::Reverted,
        "effect-ledger-reconcile",
        "native undo verified",
    );
    undo.proposal.hierarchy.parent = Some(parent.id);
    if let Some(context) = restored.cognitive_context_for(parent.id) {
        undo = undo.with_cognitive_context(context);
    }
    let mut undo_events = CycleDecisionEvents::default();
    undo_events.push(undo);
    let child = restored
        .ingest_cycle_events(&mut undo_events)
        .pop()
        .unwrap();
    assert_eq!(
        child.envelope.hierarchy.parent,
        Some(parent.id),
        "losing cognitive credit never drops the physical undo parent"
    );
    assert!(child.envelope.cognitive_context.is_none());
}

#[test]
fn a_noop_or_failed_child_is_not_a_second_unified_lesson() {
    let mut ledger = DecisionLedger::new();
    let parent_context = context(4);
    let mut applied = CycleDecisionEvents::default();
    applied.push(
        ActuatorDecisionEvent::local(
            "memorystatus:background",
            "pid:413",
            41,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "applied",
        )
        .with_cognitive_context(parent_context.clone()),
    );
    let parent = ledger.ingest_cycle_events(&mut applied).pop().unwrap();

    for (outcome, detail) in [
        (
            ActuatorDecisionOutcome::NoOp,
            "expired effect reconciliation: JetsamPriority { pid: 413, prior: -1 }",
        ),
        (
            ActuatorDecisionOutcome::Failed,
            "expired effect reconciliation: jetsam restore failed",
        ),
    ] {
        let mut child = ActuatorDecisionEvent::local(
            "memorystatus:effect_reconcile",
            "pid:413",
            44,
            outcome,
            "effect-ledger-reconcile",
            detail,
        )
        .with_cognitive_context(
            ledger
                .cognitive_context_for(parent.id)
                .expect("reconcile inherits the parent context"),
        );
        child.proposal.hierarchy.parent = Some(parent.id);
        let mut events = CycleDecisionEvents::default();
        events.push(child);
        let archived = ledger.ingest_cycle_events(&mut events).pop().unwrap();
        assert_eq!(
            archived.envelope.cognitive_context,
            Some(parent_context.clone())
        );
        assert!(
            !ledger.has_learning_pending(archived.id),
            "effect-ledger child {outcome:?} is not a second lesson"
        );
    }
    assert!(ledger.has_learning_pending(parent.id));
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

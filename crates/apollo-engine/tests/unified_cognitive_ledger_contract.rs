use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::cognitive_contract::{
    BoundedSupportSet, CognitiveIdentity, CognitiveProcessTarget, IntentRationale, ProcessIntent,
    UnifiedIntent,
};
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
};
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::world_state::WorldIdentity;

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
        .with_unified_intent(intent()),
    );
    let resolved = ledger.ingest_cycle_events(&mut events).pop().unwrap();
    let learning = resolved
        .to_unified_learning_episode(identity(), BoundedSupportSet::new())
        .unwrap();
    assert_eq!(learning.proposed, intent());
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

fn intent() -> UnifiedIntent {
    UnifiedIntent::ProcessBoost(ProcessIntent {
        target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
        rationale: IntentRationale {
            reason: "interactive".into(),
            decision_reason: DecisionReason::InteractiveFocus,
        },
    })
}

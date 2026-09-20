use apollo_engine::engine::action_accumulator::{ActionPhase, EmitContext};
use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::cognitive_contract::{
    AccumulatedAction, ActionBatch, CognitiveIdentity, PlanningInputs, UnifiedIntent,
};
use apollo_engine::engine::cognitive_runtime::{
    CognitiveRequest, CognitiveRollout, CognitiveRuntime,
};
use apollo_engine::engine::decision_ledger::DecisionId;
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::EvidenceTier;
use apollo_engine::engine::types::RootAction;
use apollo_engine::engine::unified_cognitive_learning::{
    AttributionQuality, GateOutcome, LearningEpisode,
};
use apollo_engine::engine::world_state::WorldIdentity;

fn identity() -> CognitiveIdentity {
    CognitiveIdentity::try_new(
        WorldIdentity {
            daemon_epoch: 1,
            revision: 2,
            capability_revision: 3,
            ..WorldIdentity::default()
        },
        GenerationId(4),
    )
    .unwrap()
}

fn boost() -> RootAction {
    RootAction::BoostProcess {
        pid: 7,
        name: "Editor".to_string(),
        reason: "interactive".to_string(),
        decision_reason: DecisionReason::InteractiveFocus,
        start_sec: 8,
        start_usec: 9,
    }
}

fn unfreeze() -> RootAction {
    RootAction::UnfreezeProcess {
        pid: 7,
        name: "Editor".to_string(),
        reason: "ttl-expired".to_string(),
        decision_reason: DecisionReason::HysteresisRecovery,
        start_sec: 8,
        start_usec: 9,
    }
}

#[test]
fn adaptive_legacy_actions_become_nominations_while_restore_stays_mechanical() {
    let batch = ActionBatch {
        entries: vec![
            AccumulatedAction::Mechanical {
                action: boost(),
                context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
            },
            AccumulatedAction::Mechanical {
                action: unfreeze(),
                context: EmitContext::new(ActionPhase::FreezeExecutor, "test", "restore"),
            },
        ],
    };

    let PlanningInputs {
        nominations,
        mechanical,
    } = batch.into_planning_inputs(identity(), 12);

    assert!(matches!(
        nominations.first().map(|nomination| &nomination.intent),
        Some(UnifiedIntent::ProcessBoost(_))
    ));
    assert_eq!(mechanical.len(), 1);
    assert!(matches!(
        mechanical[0].0,
        RootAction::UnfreezeProcess { .. }
    ));
}
#[test]
fn shadow_never_materializes_an_adaptive_decision() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Shadow);
    let output = runtime.decide(CognitiveRequest::default());
    assert_eq!(output.status.materialized, 0);
}

#[test]
fn runtime_refuses_a_non_descendant_generation() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Shadow);
    let sibling = apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
        GenerationId(2),
        Some(GenerationId(1)),
        1,
    );
    assert_eq!(runtime.activate(sibling), Err("generation-parent-mismatch"));
}

#[test]
fn runtime_rejects_duplicate_or_foreign_generation_learning() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Shadow);
    let episode = LearningEpisode {
        identity: CognitiveIdentity::try_new(identity().world, GenerationId(0)).unwrap(),
        decision_id: DecisionId(9),
        proposed: UnifiedIntent::from_root_action(&boost()).unwrap(),
        gate: GateOutcome::Blocked,
        evidence: Default::default(),
        tier: EvidenceTier::Bronze,
        attribution: AttributionQuality::ImportedOrUnknown,
        effect: None,
    };
    runtime.observe(episode.clone()).unwrap();
    assert_eq!(runtime.observe(episode), Err("duplicate-learning-episode"));
    let foreign = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(10),
        proposed: UnifiedIntent::from_root_action(&boost()).unwrap(),
        gate: GateOutcome::Blocked,
        evidence: Default::default(),
        tier: EvidenceTier::Bronze,
        attribution: AttributionQuality::ImportedOrUnknown,
        effect: None,
    };
    assert_eq!(
        runtime.observe(foreign),
        Err("learning-generation-mismatch")
    );
}

use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::cognitive_contract::{
    BoundedSupportSet, CognitiveIdentity, CognitiveProcessTarget, IntentRationale, ProcessIntent,
    UnifiedIntent,
};
use apollo_engine::engine::decision_ledger::{
    DecisionId, DecisionLifecycle, ResolvedDecisionEpisode,
};
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::EvidenceTier;
use apollo_engine::engine::unified_cognitive_learning::{
    AttributionQuality, GateOutcome, LearningEpisode, UnifiedLearner,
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

fn intent() -> UnifiedIntent {
    UnifiedIntent::ProcessBoost(ProcessIntent {
        target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
        rationale: IntentRationale {
            reason: "interactive".into(),
            decision_reason: DecisionReason::InteractiveFocus,
        },
    })
}

#[test]
fn blocked_action_trains_gate_context_not_actuator_effect() {
    let resolved = ResolvedDecisionEpisode {
        id: DecisionId(9),
        lifecycle: DecisionLifecycle::Blocked,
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
fn imported_episode_is_demoted_to_bronze_until_local_revalidation() {
    let resolved = ResolvedDecisionEpisode {
        id: DecisionId(9),
        lifecycle: DecisionLifecycle::Applied,
        ..ResolvedDecisionEpisode::default()
    };
    let episode =
        LearningEpisode::from_resolved(identity(), intent(), BoundedSupportSet::new(), &resolved)
            .unwrap();
    assert_eq!(episode.tier, EvidenceTier::Bronze);
    assert_eq!(episode.attribution, AttributionQuality::ImportedOrUnknown);
}

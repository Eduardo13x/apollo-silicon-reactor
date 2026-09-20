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
    AttributionQuality, GateOutcome, LearningEpisode, MeasuredEffect, UnifiedLearner,
    UnifiedLearningState,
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

#[test]
fn negative_local_gold_reduces_authority_transactionally() {
    let episode = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(10),
        proposed: intent(),
        gate: GateOutcome::Admitted,
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: -0.5,
            confidence: 0.9,
        }),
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
fn invalid_effect_rejects_the_whole_update_without_mutating_state() {
    let episode = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(11),
        proposed: intent(),
        gate: GateOutcome::Admitted,
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: f32::NAN,
            confidence: 0.9,
        }),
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

#[test]
fn applied_receipt_without_a_measured_attributed_outcome_is_not_gold() {
    let resolved = ResolvedDecisionEpisode {
        id: DecisionId(9),
        lifecycle: DecisionLifecycle::Applied,
        authority_eligible: true,
        ..ResolvedDecisionEpisode::default()
    };
    let episode =
        LearningEpisode::from_resolved(identity(), intent(), BoundedSupportSet::new(), &resolved)
            .unwrap();
    assert_eq!(episode.tier, EvidenceTier::Bronze);
    assert_eq!(episode.attribution, AttributionQuality::ImportedOrUnknown);
}

use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::cognitive_contract::{
    BoundedSupportSet, CognitiveIdentity, CognitiveProcessTarget, IntentRationale, ProcessIntent,
    UnifiedIntent,
};
use apollo_engine::engine::cognitive_generation::{
    CognitiveGeneration, GenerationError, GenerationStore, HEAD_COUNT,
};
use apollo_engine::engine::decision_ledger::DecisionId;
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::EvidenceTier;
use apollo_engine::engine::unified_cognitive_learning::{
    AttributionQuality, GateOutcome, LearningEpisode, UnifiedLearner, UnifiedLearningState,
};
use apollo_engine::engine::world_state::WorldIdentity;

fn generation(id: u64) -> CognitiveGeneration {
    CognitiveGeneration::new(
        GenerationId(id),
        Some(GenerationId(id.saturating_sub(1))),
        1,
    )
}

#[test]
fn manifest_rejects_a_head_from_another_generation() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = GenerationStore::open(dir.path()).unwrap();
    let mut mixed = generation(2);
    mixed.head_generations[HEAD_COUNT - 1] = GenerationId(1);
    assert_eq!(
        store.activate(mixed).unwrap_err(),
        GenerationError::MixedGeneration
    );
}

#[test]
fn baseline_generation_is_a_valid_complete_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = GenerationStore::open(dir.path()).unwrap();
    store
        .activate(CognitiveGeneration::new(GenerationId(0), None, 1))
        .unwrap();
    assert_eq!(store.active_generation(), GenerationId(0));
    assert_eq!(store.load_active().unwrap().unwrap().id, GenerationId(0));
}

#[test]
fn staged_bundle_without_manifest_swap_keeps_parent_active_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = GenerationStore::open(dir.path()).unwrap();
    store.activate(generation(1)).unwrap();
    store.stage(generation(2)).unwrap();
    let reopened = GenerationStore::open(dir.path()).unwrap();
    assert_eq!(reopened.active_generation(), GenerationId(1));
}

#[test]
fn active_bundle_restores_the_complete_learned_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = UnifiedLearningState::default();
    let episode = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(1),
        proposed: intent(),
        gate: GateOutcome::Blocked,
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Bronze,
        attribution: AttributionQuality::ImportedOrUnknown,
        effect: None,
    };
    UnifiedLearner::default()
        .apply(&mut state, episode)
        .unwrap();
    let mut store = GenerationStore::open(dir.path()).unwrap();
    store
        .activate(generation(1).with_learning(state.clone()))
        .unwrap();
    let reopened = GenerationStore::open(dir.path()).unwrap();
    let restored = reopened.load_active().unwrap().unwrap();
    assert_eq!(restored.learning, state);
    assert_eq!(restored.learning.representation_observations(), 1);
}

#[test]
fn active_bundle_rechecks_the_manifest_digest_before_loading() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = GenerationStore::open(dir.path()).unwrap();
    store.activate(generation(1)).unwrap();
    let bundle_path = dir.path().join("generation-1.json");
    let mut bytes = std::fs::read(&bundle_path).unwrap();
    bytes.push(b'\n'); // Valid JSON, but not the artifact authenticated by active.json.
    std::fs::write(bundle_path, bytes).unwrap();
    assert_eq!(
        store.load_active().unwrap_err(),
        GenerationError::CorruptManifest
    );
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

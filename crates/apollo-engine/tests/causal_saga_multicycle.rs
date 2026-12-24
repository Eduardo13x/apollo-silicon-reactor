//! Controlled, local-only multi-cycle coverage for authenticated learning.
//! The CAS below is an in-memory linearizable authority model; no OS effects
//! or network access are performed by these tests.
use apollo_engine::engine::{
    causal_saga::{AuthenticatedAnchor, CausalSaga, Digest, SagaStage},
    causal_saga_consumption::AnchorCas,
    causal_saga_journal,
    cognitive_contract::{
        CognitiveIdentity, CognitiveProcessTarget, IntentRationale, ProcessIntent, UnifiedIntent,
    },
    cognitive_generation::CognitiveGeneration,
    cognitive_runtime::{CognitiveRequest, CognitiveRollout, CognitiveRuntime},
    decision_ledger::DecisionId,
    proof_chain::sha256,
    rsi::GenerationId,
    telemetry_medallion::EvidenceTier,
    unified_cognitive_learning::{AttributionQuality, GateOutcome, LearningEpisode},
    unified_cognitive_state::{LegacyCoreSignals, RegionInput, UnifiedState, UnifiedStateInputs},
    world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot},
};
use std::{collections::HashMap, path::Path, sync::Mutex};

const KEY: Digest = [0xA7; 32];

#[derive(Default)]
struct LocalCas(Mutex<HashMap<Digest, AuthenticatedAnchor>>);

impl AnchorCas for LocalCas {
    type Error = &'static str;

    fn load(&self, identity: &Digest) -> Result<Option<AuthenticatedAnchor>, Self::Error> {
        Ok(self.0.lock().unwrap().get(identity).copied())
    }

    fn compare_exchange(
        &self,
        expected: &AuthenticatedAnchor,
        next: &AuthenticatedAnchor,
    ) -> Result<bool, Self::Error> {
        let mut current = self.0.lock().unwrap();
        if current.get(&expected.identity) != Some(expected) {
            return Ok(false);
        }
        current.insert(next.identity, *next);
        Ok(true)
    }
}

fn world() -> WorldIdentity {
    WorldIdentity {
        daemon_epoch: 77,
        revision: 9,
        capability_revision: 3,
        ..WorldIdentity::default()
    }
}

fn state() -> UnifiedState {
    let identity = world();
    let snapshot =
        WorldStateSnapshot::new(identity, 1, FeatureStore::try_new(1, vec![0.2]).unwrap()).unwrap();
    let capabilities = apollo_engine::engine::capability_graph::CapabilityGraph::try_new(
        identity.capability_revision,
        "local-test",
        vec![],
    )
    .unwrap();
    UnifiedState::encode(
        &snapshot,
        &capabilities,
        UnifiedStateInputs {
            generation: GenerationId(1),
            workload: RegionInput::fresh(vec![0.8]),
            memory: RegionInput::fresh(vec![0.8]),
            scheduling: RegionInput::fresh(vec![0.8]),
            visual: RegionInput::fresh(vec![0.8]),
            io_network: RegionInput::fresh(vec![0.8]),
            media: RegionInput::fresh(vec![0.8]),
            energy_thermal: RegionInput::fresh(vec![0.1]),
            survival: RegionInput::fresh(vec![0.1]),
            temporal_causal: RegionInput::fresh(vec![0.1]),
            legacy: LegacyCoreSignals::default(),
            ..UnifiedStateInputs::default()
        },
    )
    .unwrap()
}

fn episode(id: u64) -> LearningEpisode {
    LearningEpisode {
        identity: CognitiveIdentity::try_new(world(), GenerationId(1)).unwrap(),
        decision_id: DecisionId(id),
        proposed: UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(42, "local-fixture".into(), 1, 0).unwrap(),
            rationale: IntentRationale {
                reason: "controlled learning fixture".into(),
                decision_reason:
                    apollo_engine::engine::audit_types::DecisionReason::InteractiveFocus,
            },
        }),
        gate: GateOutcome::Blocked,
        terminal_reason: "resource-gate".into(),
        evidence: Default::default(),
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

/// Constructs a local test journal whose Outcome output commits to the exact
/// serialized fixture episode. This models the verified producer boundary;
/// it does not claim to be retained production Gold evidence.
fn outcome_anchor(
    directory: &Path,
    store: &LocalCas,
    episode: &LearningEpisode,
    nonce: u8,
) -> AuthenticatedAnchor {
    let identity = [nonce; 32];
    let initial = [nonce.wrapping_add(1); 32];
    let proposal = [nonce.wrapping_add(2); 32];
    let decision = [nonce.wrapping_add(3); 32];
    let materialized = [nonce.wrapping_add(4); 32];
    let executed = [nonce.wrapping_add(5); 32];
    let encoded = episode.commitment_bytes().unwrap();
    let outcome = sha256(&encoded);
    let mut saga = CausalSaga::new(identity, initial).unwrap();
    let mut events = Vec::new();
    for (stage, input, output) in [
        (SagaStage::Observed, initial, proposal),
        (SagaStage::Proposed, proposal, decision),
        (SagaStage::Decided, decision, materialized),
        (SagaStage::Materialized, materialized, executed),
        (SagaStage::Executed, executed, outcome),
        (SagaStage::Outcome, outcome, outcome),
    ] {
        events.push(
            saga.append(stage, input, output, sha256(&[nonce, stage as u8]))
                .unwrap(),
        );
    }
    let anchor = saga.anchor(&KEY).unwrap();
    causal_saga_journal::persist(
        &apollo_engine::engine::causal_saga_consumption::snapshot_path(directory, &anchor),
        identity,
        initial,
        &events,
        &anchor,
        &KEY,
    )
    .unwrap();
    let mut current = store.0.lock().unwrap();
    assert!(!current.contains_key(&identity));
    current.insert(identity, anchor);
    anchor
}

fn make_runtime() -> CognitiveRuntime {
    CognitiveRuntime::from_generation(
        CognitiveRollout::Active,
        CognitiveGeneration::new(GenerationId(1), Some(GenerationId(0)), 1),
    )
    .unwrap()
}

#[test]
fn multiple_cycles_restart_recover_and_consume_committed_learning_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalCas::default();
    let mut runtime = make_runtime();
    apollo_engine::engine::unified_learning_publication::initialize_global_learning::<()>(
        dir.path(),
        runtime.learning(),
        GenerationId(1),
        &KEY,
    )
    .unwrap();

    for (id, nonce) in [(501, 31), (502, 41), (503, 51)] {
        let current = state();
        runtime.decide(CognitiveRequest {
            state: Some(current),
            ..CognitiveRequest::default()
        });
        let candidate = episode(id);
        let anchor = outcome_anchor(dir.path(), &store, &candidate, nonce);
        let committed = runtime
            .observe_durable(
                candidate.clone(),
                dir.path(),
                &store,
                &anchor,
                sha256(&candidate.commitment_bytes().unwrap()),
                &KEY,
                None,
                |seen, authority| {
                    seen == &candidate
                        && authority == &anchor
                        && authority.output == sha256(&candidate.commitment_bytes().unwrap())
                },
            )
            .unwrap();
        assert_eq!(committed.stage, SagaStage::Learned);
        let duplicate = runtime.observe_durable(
            candidate.clone(),
            dir.path(),
            &store,
            &anchor,
            sha256(&candidate.commitment_bytes().unwrap()),
            &KEY,
            None,
            |_, _| true,
        );
        assert!(matches!(
            duplicate,
            Err(
                apollo_engine::engine::unified_learning_publication::PublicationError::Invalid(
                    "duplicate-learning-episode"
                )
            )
        ));

        // Restart from the durable global head, not an in-memory checkpoint.
        let mut restarted = make_runtime();
        restarted
            .recover_durable_learning(dir.path(), &store, &KEY)
            .unwrap();
        restarted.decide(CognitiveRequest {
            state: Some(state()),
            ..CognitiveRequest::default()
        });
        assert_eq!(restarted.learning().representation_observations(), id - 500);
        runtime = restarted;
    }

    // The third repeated resource-gate block is consumed by the following
    // decision and conservatively lowers the same proposal's probability.
    let nomination = apollo_engine::engine::cognitive_contract::ActionNomination::try_new_scored(
        CognitiveIdentity::try_new(world(), GenerationId(1)).unwrap(),
        apollo_engine::engine::cognitive_contract::NominationSource::NativeTargeting,
        apollo_engine::engine::cognitive_contract::EvidenceOrigin::try_new(
            1,
            apollo_engine::engine::cognitive_contract::SignalFamily::Planning,
            apollo_engine::engine::cognitive_contract::ExpertId::Native,
            1,
        )
        .unwrap(),
        episode(999).proposed,
        apollo_engine::engine::cognitive_contract::ExpectedOutcome {
            objective:
                apollo_engine::engine::telemetry_medallion::ActuatorObjective::Responsiveness,
            direction: apollo_engine::engine::cognitive_contract::OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        apollo_engine::engine::cognitive_contract::BoundedProbability::try_new(0.9).unwrap(),
        apollo_engine::engine::cognitive_contract::BoundedProbability::try_new(0.9).unwrap(),
        apollo_engine::engine::cognitive_contract::BoundedProbability::try_new(0.05).unwrap(),
        EvidenceTier::Bronze,
    )
    .unwrap();
    let before = nomination.probability.get();
    let output = runtime.decide(CognitiveRequest {
        state: Some(state()),
        nominations: vec![nomination.clone()],
        ..CognitiveRequest::default()
    });
    let learned = output
        .retained_nominations
        .iter()
        .find(|item| item.intent == nomination.intent)
        .expect("same proposal should remain represented");
    assert!(learned.probability.get() < before);
    assert_eq!(runtime.learning().representation_observations(), 3);
}

#[test]
fn invalid_outcome_binding_fails_closed_without_cas_or_learning_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalCas::default();
    let mut runtime = make_runtime();
    apollo_engine::engine::unified_learning_publication::initialize_global_learning::<()>(
        dir.path(),
        runtime.learning(),
        GenerationId(1),
        &KEY,
    )
    .unwrap();
    runtime.decide(CognitiveRequest {
        state: Some(state()),
        ..CognitiveRequest::default()
    });
    let candidate = episode(801);
    let anchor = outcome_anchor(dir.path(), &store, &candidate, 61);
    let before = runtime.learning().clone();
    let result = runtime.observe_durable(
        candidate,
        dir.path(),
        &store,
        &anchor,
        [0xEE; 32],
        &KEY,
        None,
        |_, _| false,
    );
    assert!(result.is_err());
    assert_eq!(runtime.learning(), &before);
    assert_eq!(store.load(&anchor.identity).unwrap(), Some(anchor));
}

#[test]
fn auxiliary_sensor_priors_learn_across_cycles_and_survive_local_restart() {
    use apollo_engine::engine::{
        installation_identity::InstallationId,
        model_calibration::expert_memory::{
            resources::{Bank, Frame},
            Origin, Signals,
        },
        telemetry_medallion::HardwareRegime,
        workload_classifier::WorkloadMode,
    };
    use std::time::{Duration, Instant};

    let origin = Origin {
        installation: InstallationId(8),
        hardware: HardwareRegime {
            p_core_count: 4,
            e_core_count: 6,
            ram_gib: 16,
        },
        generation: 1,
    };
    let start = Instant::now();
    let mut bank = Bank::default();
    bank.bind(origin);
    for cycle in 1..=11_u64 {
        let issued = start + Duration::from_secs(cycle - 1);
        let mut observed_world = world();
        observed_world.revision += cycle;
        bank.advance(
            Some(Frame {
                identity: CognitiveIdentity::try_new(observed_world, GenerationId(1)).unwrap(),
                cycle,
                mode: WorkloadMode::Build,
                signals: Signals {
                    mpc: Some(0),
                    ..Signals::default()
                },
                issued,
                samples: [0.3, 0.2, 0.6, 12.0, 0.85]
                    .map(|value| Some((issued, value + cycle as f64 * 0.001))),
            }),
            true,
        );
    }
    let learned = bank.status();
    assert!(learned.axes.iter().any(|axis| axis.selector.labels > 0));
    let history = bank
        .checkpoint()
        .expect("auxiliary priors should checkpoint");
    let mut restarted = Bank::default();
    restarted.restore(Some(history));
    assert!(restarted
        .status()
        .axes
        .iter()
        .any(|axis| axis.selector.restored));
}

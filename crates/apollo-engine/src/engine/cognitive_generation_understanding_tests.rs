//! Artificial observations only: this tests the authentication contract,
//! never a claim of positive measured host benefit or causal Gold.

use crate::engine::cognitive_generation::{
    CognitiveGeneration, GenerationStore, UnderstandingAdmissionError, FEATURE_SCHEMA_VERSION,
};
use crate::engine::machine_understanding::*;
use crate::engine::rsi::GenerationId;
use crate::engine::world_state::WorldIdentity;

fn fixture() -> ObservationAdmissionProposal {
    let identity = UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: 72,
        revision: 44,
        workload_id: 1,
        capability_revision: 3,
        session_revision: 2,
        ..WorldIdentity::default()
    });
    let mut proposal = ObservationAdmissionProposal {
        identity,
        entity: EntityId(1),
        source: SourceId(6),
        source_generation: 1,
        unit: Unit::Fraction,
        last_observed_ns: 2_000_000_000,
        candidate: ExpansionCandidate {
            id: 91,
            entity: Some(EntityId(1)),
            descriptor: DESC_PRESSURE,
            kind: ExpansionKind::Predictor,
            manifest: ExpansionManifest::ema(SourceId(6), DESC_PRESSURE),
            stage: ExpansionStage::Canary,
            parent_generation: identity.understanding_generation,
            source_generation: 1,
            holdout_outcomes: 500,
            canary_outcomes: 500,
            mean_improvement: Some(0.04),
            confidence_lower: Some(0.02),
            last_updated_ns: 2_000_000_000,
            ready_for_authority: true,
            evaluations: 1_100,
            execution_failures: 0,
            last_evaluation_us: 5,
            cost_overrun_streak: 0,
            admitted_rsi_generation: None,
            active_contexts: Vec::new(),
        },
        score: ForecastScore {
            entity: EntityId(1),
            descriptor: DESC_PRESSURE,
            resolved: 1_100,
            independent_holdout: 500,
            interval_coverage: Some(0.94),
            model_mae: Some(0.05),
            baseline_mae: Some(0.11),
            context_baseline_mae: Some(0.09),
            best_simple_baseline_mae: Some(0.09),
            holdout_model_mae: Some(0.05),
            holdout_best_baseline_mae: Some(0.09),
            holdout_interval_coverage: Some(0.94),
            canary_model_mae: Some(0.05),
            canary_best_baseline_mae: Some(0.09),
            canary_interval_coverage: Some(0.94),
            effective_strata: 3,
            promoted: false,
        },
        observed_contexts: vec![WorkloadClass::Idle, WorkloadClass::Compiling],
        witness: None,
    };
    let mut live_runtime = MachineUnderstandingRuntime::new(
        identity,
        UnderstandingOrigin {
            installation_id: 9,
            schema_version: 1,
        },
    );
    let permit = live_runtime
        .authorize_source(
            SourceId(6),
            1,
            identity.consent_revision,
            &[DESC_PRESSURE],
            true,
        )
        .unwrap();
    proposal.witness = Some(permit);
    proposal
}

fn owner() -> (tempfile::TempDir, GenerationStore) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = GenerationStore::open(directory.path()).unwrap();
    store
        .activate(CognitiveGeneration::new(
            GenerationId(0),
            None,
            FEATURE_SCHEMA_VERSION,
        ))
        .unwrap();
    (directory, store)
}

#[test]
fn committed_generation_owner_issues_only_observational_one_shot_receipt() {
    let (_directory, store) = owner();
    let proposal = fixture();
    let receipt = store
        .issue_observational_admission(GenerationId(0), GenerationId(0), &proposal, 2_100_000_000)
        .expect("synthetic adequate evidence may be admitted for inference by committed owner");
    // Receipts are not serde, clone, or part of RSI causal admission APIs.
    let (mut runtime, _permit) = {
        let mut runtime = MachineUnderstandingRuntime::new(
            proposal.identity,
            UnderstandingOrigin {
                installation_id: 9,
                schema_version: 1,
            },
        );
        let permit = runtime
            .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
            .unwrap();
        (runtime, permit)
    };
    assert!(!runtime.apply_observational_receipt(receipt, GenerationId(0), 2_100_000_000));
    assert_eq!(runtime.snapshot().projection.promoted_interval_width, None);
    assert_eq!(runtime.snapshot().self_model.verified_benefit, None);
}

#[test]
fn stale_parent_wrong_core_and_uncommitted_generation_fail_closed() {
    let (_directory, mut store) = owner();
    let proposal = fixture();
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(1),
                GenerationId(0),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::OwnerMismatch
    );
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(0),
                GenerationId(1),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::OwnerMismatch
    );
    let mut stale = proposal.clone();
    stale.last_observed_ns = 100;
    assert_eq!(
        store
            .issue_observational_admission(GenerationId(0), GenerationId(0), &stale, 7_100_000_000)
            .unwrap_err(),
        UnderstandingAdmissionError::StaleOrUnsafe
    );
    store
        .activate(CognitiveGeneration::new(
            GenerationId(1),
            Some(GenerationId(0)),
            FEATURE_SCHEMA_VERSION,
        ))
        .unwrap();
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(0),
                GenerationId(0),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::OwnerMismatch
    );
}

#[test]
fn superficially_good_but_worse_than_context_baseline_cannot_activate() {
    let (_directory, store) = owner();
    let mut proposal = fixture();
    proposal.score.model_mae = Some(0.089);
    proposal.score.baseline_mae = Some(0.12);
    proposal.score.context_baseline_mae = Some(0.08);
    proposal.score.best_simple_baseline_mae = Some(0.08);
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(0),
                GenerationId(0),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::InsufficientEvidence
    );
    proposal.score.model_mae = Some(0.05);
    proposal.candidate.execution_failures = 1;
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(0),
                GenerationId(0),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::InsufficientEvidence
    );
    proposal.candidate.execution_failures = 0;
    proposal.candidate.manifest.source = SourceId(7);
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(0),
                GenerationId(0),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::StaleOrUnsafe
    );
}

#[test]
fn excellent_training_average_cannot_hide_held_out_or_canary_regression() {
    let (_directory, store) = owner();
    let mut proposal = fixture();
    // Aggregate scores look excellent; isolated prospective holdout fails.
    proposal.score.model_mae = Some(0.001);
    proposal.score.holdout_model_mae = Some(0.10);
    proposal.score.holdout_best_baseline_mae = Some(0.08);
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(0),
                GenerationId(0),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::InsufficientEvidence,
    );
    proposal.score.holdout_model_mae = Some(0.05);
    proposal.score.canary_model_mae = Some(0.10);
    proposal.score.canary_best_baseline_mae = Some(0.08);
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(0),
                GenerationId(0),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::InsufficientEvidence,
    );
    proposal.score.canary_model_mae = Some(0.05);
    proposal.score.canary_interval_coverage = Some(0.3);
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(0),
                GenerationId(0),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::InsufficientEvidence,
    );
    // Raw source/sequence fields without a live permit have no authority.
    proposal.witness = None;
    assert_eq!(
        store
            .issue_observational_admission(
                GenerationId(0),
                GenerationId(0),
                &proposal,
                2_100_000_000
            )
            .unwrap_err(),
        UnderstandingAdmissionError::StaleOrUnsafe,
    );
}

#[test]
fn committed_owner_batch_authenticates_once_and_rejects_bad_peer() {
    let (_directory, store) = owner();
    let good = fixture();
    let mut bad = good.clone();
    bad.candidate.manifest.source = SourceId(7);
    let receipts = store.issue_observational_batch(
        GenerationId(0),
        GenerationId(0),
        &[good.clone(), bad],
        2_100_000_000,
    );
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].candidate_id, good.candidate.id);
    assert_eq!(receipts[0].source, SourceId(6));
    assert!(store
        .issue_observational_batch(GenerationId(1), GenerationId(0), &[good], 2_100_000_000,)
        .is_empty());
}

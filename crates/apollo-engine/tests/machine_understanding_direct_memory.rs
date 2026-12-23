//! R56–R63: typed Direct process-memory prequential evaluations on an isolated
//! in-process fixture. These are NOT authenticated user tasks, machines,
//! counterfactual interventions or measured human benefits.
use apollo_engine::engine::machine_understanding::*;
use apollo_engine::engine::world_state::WorldIdentity;

const MIB: u64 = 1024 * 1024;
const START: u64 = 90_000_000_000;

fn identity(revision: u64) -> UnderstandingIdentity {
    UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: 332,
        revision,
        workload_id: 17,
        capability_revision: 4,
        session_revision: 2,
        ..WorldIdentity::default()
    })
}

fn setup() -> (MachineUnderstandingRuntime, ProducerPermit, ProducerPermit) {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 44,
            schema_version: 1,
        },
    );
    let processes = runtime
        .authorize_source(
            SourceId(1),
            1,
            1,
            &[DESC_PROCESS_MEMORY, DESC_PROCESS_CPU],
            true,
        )
        .unwrap();
    let host = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    (runtime, processes, host)
}

fn tick(runtime: &mut MachineUnderstandingRuntime, step: u64, at: u64) {
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(step + 1),
        now_host_ns: at,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(32.0),
        optional_work_allowed: true,
    }));
}

#[allow(clippy::too_many_arguments)]
fn observation(
    id: u64,
    step: u64,
    at: u64,
    source: SourceId,
    descriptor: DescriptorId,
    entity: EntityId,
    kind: EntityKind,
    value: FactValue,
    grade: ObservationQuality,
) -> MachineFact {
    MachineFact {
        id: FactId(id),
        identity: identity(step + 1),
        entity,
        entity_kind: kind,
        descriptor,
        source,
        source_generation: 1,
        sequence: id,
        observed_host_ns: at,
        expires_host_ns: at + 5_000_000_000,
        value: Some(value),
        quality: grade,
        confidence: 1.0,
        evidence: None,
    }
}

fn rss(step: u64, at: u64, value: u64) -> MachineFact {
    observation(
        step * 2 - 1,
        step,
        at,
        SourceId(1),
        DESC_PROCESS_MEMORY,
        process_instance_id(332, 812, 34).unwrap(),
        EntityKind::ProcessInstance,
        FactValue::Count { value },
        ObservationQuality::Direct,
    )
}

#[test]
fn r56_direct_rss_bytes_and_host_pressure_resolve_separate_preissued_baselines() {
    let (mut runtime, process, host) = setup();
    let process_id = process_instance_id(332, 812, 34).unwrap();
    for (step, bytes) in [
        (1, 240 * MIB),
        (2, 256 * MIB),
        (3, 272 * MIB),
        (4, 280 * MIB),
    ] {
        let at = START + step * 1_000_000_000;
        tick(&mut runtime, step, at);
        assert!(matches!(
            runtime.ingest(&process, rss(step, at, bytes), at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(matches!(
            runtime.ingest(
                &process,
                observation(
                    step * 2,
                    step,
                    at,
                    SourceId(1),
                    DESC_PROCESS_CPU,
                    process_id,
                    EntityKind::ProcessInstance,
                    FactValue::Scalar {
                        value: step as f64 * 2.0
                    },
                    ObservationQuality::Direct,
                ),
                at,
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(matches!(
            runtime.ingest(
                &host,
                observation(
                    step,
                    step,
                    at,
                    SourceId(6),
                    DESC_PRESSURE,
                    EntityId(1),
                    EntityKind::Host,
                    FactValue::Scalar {
                        value: 0.3 + step as f64 * 0.02
                    },
                    ObservationQuality::Direct,
                ),
                at,
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let snapshot = runtime.publish_cycle(at);
        if step == 2 {
            let memory = snapshot
                .forecasts
                .iter()
                .find(|f| f.descriptor == DESC_PROCESS_MEMORY)
                .unwrap();
            assert_eq!(memory.unit, Unit::Bytes);
            assert_eq!(memory.entity, process_id);
            assert_eq!(memory.source, SourceId(1));
            assert_eq!(memory.issued_ns, at);
            assert_eq!(memory.baseline_estimate, (256 * MIB) as f64);
            assert_eq!(memory.target_at_ns, at + 1_000_000_000);
            assert_eq!(memory.status, ForecastStatus::Pending);
        }
        if step == 3 {
            let memory = snapshot
                .forecast_scores
                .iter()
                .find(|s| s.descriptor == DESC_PROCESS_MEMORY)
                .unwrap();
            let pressure = snapshot
                .forecast_scores
                .iter()
                .find(|s| s.descriptor == DESC_PRESSURE)
                .unwrap();
            assert_eq!(memory.resolved, 1);
            assert_eq!(pressure.resolved, 1);
            assert_eq!(memory.baseline_mae, Some((16 * MIB) as f64));
            assert!(memory.model_mae.is_some());
            assert_eq!(memory.independent_holdout, 0);
            assert_eq!(snapshot.projection.promoted_interval_width, None);
        }
        let memory_evidence = snapshot
            .evolutionary_readiness
            .resources
            .iter()
            .find(|r| r.resource == ResourceScope::ProcessMemory)
            .unwrap();
        assert_eq!(memory_evidence.support, ResourceSupport::Direct);
        assert!(memory_evidence.prequential_forecast_eligible);
        assert_eq!(memory_evidence.unit, Some(Unit::Bytes));
        assert_eq!(
            snapshot
                .evolutionary_readiness
                .verified_independent_task_attempts,
            0
        );
        assert_eq!(
            snapshot
                .evolutionary_readiness
                .verified_independent_machine_origins,
            0
        );
        assert!(!snapshot.evolutionary_readiness.causal_benefit_verified);
        assert_eq!(snapshot.self_model.verified_benefit, None);
    }
    let now = START + 4_000_000_000;
    let query = runtime.snapshot().answer_at(
        UnderstandingQuery::Predict {
            descriptor: DESC_PROCESS_MEMORY,
        },
        now,
    );
    assert!(query.answer.claims.iter().any(|c| {
        c.descriptor == Some(DESC_PROCESS_MEMORY)
            && c.source == Some(SourceId(1))
            && c.entity == Some(process_id)
            && c.quality == ObservationQuality::Derived
            && c.knowledge == KnowledgeClass::Predicted
            && c.unit == Some(Unit::Bytes)
            && c.workload_id == Some(17)
            && matches!(c.value, Some(FactValue::Count { value }) if value > 0)
    }));
}

#[test]
fn r56_nonrepresentable_direct_rss_keeps_raw_count_but_censors_predictor() {
    let (mut runtime, process, _) = setup();
    for (step, value) in [
        (1, 200 * MIB),
        (2, 240 * MIB),
        (3, (1_u64 << 53) + 1),
        (4, 260 * MIB),
        (5, 280 * MIB),
    ] {
        let at = START + step * 1_000_000_000;
        tick(&mut runtime, step, at);
        assert!(matches!(
            runtime.ingest(&process, rss(step, at, value), at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let snapshot = runtime.publish_cycle(at);
        let evidence = snapshot
            .evolutionary_readiness
            .resources
            .iter()
            .find(|r| r.resource == ResourceScope::ProcessMemory)
            .unwrap();
        assert_eq!(evidence.support, ResourceSupport::Direct);
        if step == 2 {
            assert!(snapshot
                .forecasts
                .iter()
                .any(|f| f.descriptor == DESC_PROCESS_MEMORY));
        }
        if step == 3 {
            assert!(!evidence.prequential_forecast_eligible);
            assert!(snapshot
                .forecasts
                .iter()
                .all(|f| f.descriptor != DESC_PROCESS_MEMORY));
            assert!(snapshot.query_claims.iter().any(|c| {
                c.descriptor == Some(DESC_PROCESS_MEMORY)
                    && c.value == Some(FactValue::Count { value })
            }));
        }
        if step == 4 {
            assert!(evidence.prequential_forecast_eligible);
            let new = snapshot
                .forecasts
                .iter()
                .find(|f| f.descriptor == DESC_PROCESS_MEMORY)
                .expect("a safe observation can issue a NEW prospective baseline");
            assert_eq!(new.issued_ns, at);
            assert_eq!(new.baseline_estimate, (260 * MIB) as f64);
            assert_eq!(snapshot.self_model.forecast_resolved, 0);
        }
        if step == 5 {
            assert!(snapshot
                .forecasts
                .iter()
                .any(|f| f.descriptor == DESC_PROCESS_MEMORY));
            let score = snapshot
                .forecast_scores
                .iter()
                .find(|s| s.descriptor == DESC_PROCESS_MEMORY)
                .unwrap();
            assert_eq!(score.resolved, 1);
            assert_eq!(
                score.baseline_mae,
                Some((20 * MIB) as f64),
                "only the T4-issued baseline resolves, never T2's interrupted target"
            );
        }
        assert!(!snapshot.evolutionary_readiness.causal_benefit_verified);
    }
}

#[test]
fn r59c_same_generation_new_producer_handle_cannot_inherit_trained_memory_model() {
    let (mut runtime, old_handle, _) = setup();
    for step in 1..=40_u64 {
        let at = START + step * 1_000_000_000;
        tick(&mut runtime, step, at);
        assert!(matches!(
            runtime.ingest(&old_handle, rss(step, at, (200 + step) * MIB), at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        runtime.publish_cycle(at);
    }
    assert!(runtime
        .snapshot()
        .forecast_scores
        .iter()
        .any(|score| { score.descriptor == DESC_PROCESS_MEMORY && score.resolved >= 32 }));
    assert!(runtime.snapshot().projection.slots[3].is_some());
    let after_training = START + 40 * 1_000_000_000;
    // Same numeric generation is allowed, but the Arc permit is NEW; old
    // producer-trained EMA/holdout and its admission are NO LONGER CURRENT.
    let new_handle = runtime
        .authorize_source(
            SourceId(1),
            1,
            1,
            &[DESC_PROCESS_MEMORY, DESC_PROCESS_CPU],
            true,
        )
        .unwrap();
    let retired = runtime.publish_owner_only(after_training + 1, after_training);
    assert!(retired
        .forecast_scores
        .iter()
        .all(|s| s.descriptor != DESC_PROCESS_MEMORY));
    assert!(retired
        .forecasts
        .iter()
        .all(|f| f.descriptor != DESC_PROCESS_MEMORY));
    assert_eq!(retired.self_model.forecast_resolved, 0);
    assert!(retired.projection.slots[3].is_none());
    assert_eq!(
        retired
            .evolutionary_readiness
            .verified_independent_task_attempts,
        0
    );
    let step = 41;
    let at = START + step * 1_000_000_000;
    tick(&mut runtime, step, at);
    assert_eq!(
        runtime.ingest(&old_handle, rss(step, at, 270 * MIB), at),
        IngestDisposition::PermissionRejected
    );
    assert!(matches!(
        runtime.ingest(&new_handle, rss(step, at, 270 * MIB), at),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    let fresh = runtime.publish_cycle(at);
    let score = fresh
        .forecast_scores
        .iter()
        .find(|s| s.descriptor == DESC_PROCESS_MEMORY)
        .unwrap();
    assert_eq!(score.resolved, 0);
    assert_eq!(score.independent_holdout, 0);
    assert_eq!(fresh.projection.promoted_interval_width, None);
    assert!(fresh
        .forecasts
        .iter()
        .all(|f| f.descriptor != DESC_PROCESS_MEMORY));
    assert!(!fresh.evolutionary_readiness.task_generalization_verified);
    assert!(!fresh.evolutionary_readiness.cross_machine_transfer_verified);
    assert_eq!(fresh.self_model.verified_benefit, None);
}

#[test]
fn r59e_cold_checkpoint_host_source_sequence_restarts_without_old_prediction() {
    let (mut runtime, _, host) = setup();
    for step in 1..=40_u64 {
        let at = START + step * 1_000_000_000;
        tick(&mut runtime, step, at);
        let fact = observation(
            step,
            step,
            at,
            SourceId(6),
            DESC_PRESSURE,
            EntityId(1),
            EntityKind::Host,
            FactValue::Scalar {
                value: 0.25 + step as f64 * 0.002,
            },
            ObservationQuality::Direct,
        );
        assert!(matches!(
            runtime.ingest(&host, fact, at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        runtime.publish_cycle(at);
    }
    assert!(runtime
        .snapshot()
        .forecast_scores
        .iter()
        .any(|s| { s.descriptor == DESC_PRESSURE && s.resolved >= 32 }));
    let checkpoint = MachineUnderstandingCheckpoint::capture(&runtime);
    let mut cold_identity = identity(1);
    cold_identity.world.daemon_epoch = 333;
    let mut cold = MachineUnderstandingRuntime::new(
        cold_identity,
        UnderstandingOrigin {
            installation_id: 44,
            schema_version: 1,
        },
    );
    checkpoint.restore_into(&mut cold).unwrap();
    let restored_host = cold
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    // New daemon Source6 restarts sequence from 1 under a different permit;
    // restored sequence 40, EMA and scores must not gate these actual facts.
    for seq in 1..=3_u64 {
        let at = START + (45 + seq) * 1_000_000_000;
        let mut current = identity(45 + seq);
        current.world.daemon_epoch = 333;
        assert!(cold.begin_cycle(UnderstandingCycleInput {
            identity: current,
            now_host_ns: at,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(32.0),
            optional_work_allowed: true,
        }));
        let mut fact = observation(
            seq,
            45 + seq,
            at,
            SourceId(6),
            DESC_PRESSURE,
            EntityId(1),
            EntityKind::Host,
            FactValue::Scalar {
                value: 0.5 + seq as f64 * 0.01,
            },
            ObservationQuality::Direct,
        );
        fact.identity = current;
        assert!(matches!(
            cold.ingest(&restored_host, fact.clone(), at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        // The current duplicate must never be a new training receipt.
        assert!(!matches!(
            cold.ingest(&restored_host, fact, at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let snapshot = cold.publish_cycle(at);
        let score = snapshot
            .forecast_scores
            .iter()
            .find(|s| s.descriptor == DESC_PRESSURE)
            .unwrap();
        assert_eq!(score.resolved, seq.saturating_sub(2));
        assert_eq!(score.independent_holdout, 0);
        assert!(snapshot.self_model.verified_benefit.is_none());
    }
}

#[test]
fn r59d_revoke_same_generation_then_new_generation_keeps_unrelated_host_scores() {
    let (mut runtime, old_process, host) = setup();
    for step in 1..=40_u64 {
        let at = START + step * 1_000_000_000;
        tick(&mut runtime, step, at);
        assert!(matches!(
            runtime.ingest(&old_process, rss(step, at, (220 + step) * MIB), at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(matches!(
            runtime.ingest(
                &host,
                observation(
                    step,
                    step,
                    at,
                    SourceId(6),
                    DESC_PRESSURE,
                    EntityId(1),
                    EntityKind::Host,
                    FactValue::Scalar {
                        value: 0.35 + step as f64 * 0.002
                    },
                    ObservationQuality::Direct,
                ),
                at,
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        runtime.publish_cycle(at);
    }
    let before = runtime.snapshot();
    let old_host_resolved = before
        .forecast_scores
        .iter()
        .find(|s| s.descriptor == DESC_PRESSURE)
        .unwrap()
        .resolved;
    assert!(old_host_resolved >= 32);
    assert!(before
        .forecast_scores
        .iter()
        .any(|s| { s.descriptor == DESC_PROCESS_MEMORY && s.resolved >= 32 }));
    runtime.revoke_source(SourceId(1));
    let revoked = runtime.publish_owner_only(START + 40_000_000_001, START + 40_000_000_000);
    assert!(revoked
        .forecast_scores
        .iter()
        .all(|s| s.descriptor != DESC_PROCESS_MEMORY));
    assert_eq!(
        revoked
            .forecast_scores
            .iter()
            .find(|s| s.descriptor == DESC_PRESSURE)
            .unwrap()
            .resolved,
        old_host_resolved
    );
    assert_eq!(revoked.self_model.forecast_resolved, old_host_resolved);

    for (step, generation) in [(41_u64, 1_u64), (42, 2)] {
        let permit = runtime
            .authorize_source(
                SourceId(1),
                generation,
                1,
                &[DESC_PROCESS_MEMORY, DESC_PROCESS_CPU],
                true,
            )
            .unwrap();
        let at = START + step * 1_000_000_000;
        tick(&mut runtime, step, at);
        let mut fresh = rss(1, at, (300 + step) * MIB);
        fresh.identity = identity(step + 1);
        fresh.source_generation = generation;
        fresh.sequence = 1;
        assert_eq!(
            runtime.ingest(&old_process, fresh.clone(), at),
            IngestDisposition::PermissionRejected
        );
        assert!(matches!(
            runtime.ingest(&permit, fresh, at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let snapshot = runtime.publish_cycle(at);
        let process_score = snapshot
            .forecast_scores
            .iter()
            .find(|s| s.descriptor == DESC_PROCESS_MEMORY)
            .unwrap();
        assert_eq!(process_score.resolved, 0);
        assert_eq!(process_score.independent_holdout, 0);
        assert_eq!(
            snapshot
                .forecast_scores
                .iter()
                .find(|s| s.descriptor == DESC_PRESSURE)
                .unwrap()
                .resolved,
            old_host_resolved
        );
        assert_eq!(snapshot.projection.promoted_interval_width, None);
        assert!(!snapshot.evolutionary_readiness.task_generalization_verified);
        assert!(
            !snapshot
                .evolutionary_readiness
                .cross_machine_transfer_verified
        );
        assert_eq!(snapshot.self_model.verified_benefit, None);
    }
}

#[test]
fn r56_sparse_late_pid_sample_cannot_select_a_favorable_past_target() {
    let (mut runtime, process, _) = setup();
    for (step, at, value) in [
        (1, START + 1_000_000_000, 100 * MIB),
        (2, START + 2_000_000_000, 120 * MIB),
        (3, START + 4_000_000_000, 130 * MIB),
    ] {
        tick(&mut runtime, step, at);
        assert!(matches!(
            runtime.ingest(&process, rss(step, at, value), at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        runtime.publish_cycle(at);
    }
    let snapshot = runtime.snapshot();
    let score = snapshot
        .forecast_scores
        .iter()
        .find(|s| s.descriptor == DESC_PROCESS_MEMORY)
        .unwrap();
    assert_eq!(
        score.resolved, 0,
        "T+2 is outside the precommitted T+1 +/- 400ms window"
    );
    assert_eq!(score.independent_holdout, 0);
    assert!(!snapshot.evolutionary_readiness.task_generalization_verified);
}

#[test]
fn r60_underperforming_real_direct_rss_series_starts_bounded_prospective_methods() {
    let (mut runtime, process, _) = setup();
    let mut last_at = 0;
    for step in 1..=80_u64 {
        let at = START + step * 1_000_000_000;
        last_at = at;
        tick(&mut runtime, step, at);
        // The fixture is deterministic and technical: no real user task,
        // independent host, actual treatment or observed benefit is created.
        let bytes =
            (500.0 * MIB as f64 + 60.0 * MIB as f64 * ((step as f64) / 10.0).sin()).round() as u64;
        assert!(matches!(
            runtime.ingest(&process, rss(step, at, bytes), at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        runtime.publish_cycle(at);
    }
    let before = runtime.snapshot();
    let score = before
        .forecast_scores
        .iter()
        .find(|s| s.descriptor == DESC_PROCESS_MEMORY)
        .unwrap();
    assert!(score.resolved >= 32);
    assert!(score.model_mae.unwrap() >= score.baseline_mae.unwrap());
    assert!(
        runtime.investigate_underperforming_forecast(last_at),
        "owner selects a real Direct RSS series with previously scored poor forecasts"
    );
    let research = runtime.publish_owner_only(last_at, last_at);
    let trial = research
        .investigations
        .iter()
        .find(|r| r.descriptor == DESC_PROCESS_MEMORY)
        .expect("a bounded prospective RSS method comparison was initiated");
    assert_eq!(trial.source, SourceId(1));
    assert_eq!(trial.unit, Unit::Bytes);
    assert_eq!(trial.status, InvestigationVerdict::Collecting);
    assert_eq!(trial.independent_outcomes, 0);
    assert!(trial.outcome_receipts.is_empty());
    assert!(!trial.admitted && !trial.causal_verified);
    assert!(!research.evolutionary_readiness.task_generalization_verified);
    assert_eq!(
        research
            .evolutionary_readiness
            .verified_independent_machine_origins,
        0
    );
    assert_eq!(research.evolutionary_readiness.causal_intervention_pairs, 0);
    assert_eq!(research.projection.promoted_interval_width, None);

    // Let the real owner research state machine prospectively select one
    // method on a NEW, smooth future RSS trend (no manually forged report).
    let anchor = (500.0 * MIB as f64 + 60.0 * MIB as f64 * 8.0_f64.sin()).round();
    let mut selected = None;
    let mut selected_step = 80;
    for step in 81..=145_u64 {
        let at = START + step * 1_000_000_000;
        tick(&mut runtime, step, at);
        let bytes = (anchor + (step - 80) as f64 * 0.003 * MIB as f64).round() as u64;
        assert!(matches!(
            runtime.ingest(&process, rss(step, at, bytes), at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let view = runtime.publish_cycle(at);
        let trial = view
            .investigations
            .iter()
            .find(|r| r.descriptor == DESC_PROCESS_MEMORY)
            .unwrap();
        if trial.status != InvestigationVerdict::Collecting {
            selected = Some(trial.clone());
            selected_step = step;
            break;
        }
    }
    let winner = selected.expect("future RSS outcomes must terminate bounded method selection");
    assert_eq!(winner.status, InvestigationVerdict::BetterThanPersistence);
    assert_eq!(
        winner.exploratory_method,
        Some(ExploratoryMethod::OneStepTrend)
    );
    assert_eq!(
        winner.transfer_status,
        Some(TransferVerdict::AwaitingNewContext)
    );
    assert!(winner.independent_outcomes >= 12);
    assert!(winner.outcome_receipts.iter().all(|receipt| {
        receipt.issued_ns < receipt.resolved_ns
            && receipt.resolved_ns <= receipt.ingested_ns
            && receipt.source == SourceId(1)
            && receipt.descriptor == DESC_PROCESS_MEMORY
            && receipt.workload_id == 17
    }));
    assert!(!winner.causal_verified && !winner.admitted);

    // A genuinely later, different *technical context* can validate the
    // frozen method prospectively, but NOT prove an independent user task or
    // separate machine; both here are the SAME synthetic process/daemon.
    let mut transfer_terminal = None;
    let mut next_time = START + selected_step * 1_000_000_000;
    for i in 0..30_u64 {
        next_time += if i == 0 { 1_000_000_000 } else { 4_000_000_000 };
        let step = selected_step + i + 1;
        let mut other = identity(step + 1);
        other.world.workload_id = 22;
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: other,
            now_host_ns: next_time,
            workload: WorkloadClass::Media,
            cycle_p95_ms: Some(32.0),
            optional_work_allowed: true,
        }));
        let mut fact = rss(
            step,
            next_time,
            (300.0 * MIB as f64 + i as f64 * 0.004 * MIB as f64).round() as u64,
        );
        fact.identity = other;
        assert!(matches!(
            runtime.ingest(&process, fact, next_time),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let view = runtime.publish_cycle(next_time);
        let report = view
            .investigations
            .iter()
            .find(|r| r.descriptor == DESC_PROCESS_MEMORY)
            .unwrap();
        if !matches!(
            report.transfer_status,
            Some(TransferVerdict::AwaitingNewContext | TransferVerdict::Collecting)
        ) {
            transfer_terminal = Some(report.clone());
            break;
        }
    }
    let transfer = transfer_terminal
        .expect("bounded prospective technical-context transfer must reach terminal");
    assert_eq!(transfer.transfer_status, Some(TransferVerdict::Supported));
    assert_eq!(transfer.transfer_context, Some(WorkloadClass::Media));
    assert_eq!(transfer.transfer_workload_id, Some(22));
    assert!(transfer.transfer_independent_outcomes >= 12);
    assert_eq!(runtime.snapshot().self_model.research_transfer_terminal, 1);
    assert!(!transfer.causal_verified && !transfer.admitted);
    assert_eq!(runtime.snapshot().self_model.verified_benefit, None);
    assert!(
        !runtime
            .snapshot()
            .evolutionary_readiness
            .task_generalization_verified
    );
    assert!(
        !runtime
            .snapshot()
            .evolutionary_readiness
            .cross_machine_transfer_verified
    );
    assert_eq!(
        runtime
            .snapshot()
            .evolutionary_readiness
            .verified_independent_task_attempts,
        0
    );
}

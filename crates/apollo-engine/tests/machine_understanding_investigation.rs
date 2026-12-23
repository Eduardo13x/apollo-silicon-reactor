//! Synthetic technical observations against real in-process engine gates.
//! No host action, personal source, causal intervention or authority grant.

use apollo_engine::engine::machine_understanding::*;
use apollo_engine::engine::world_state::WorldIdentity;

fn identity(revision: u64) -> UnderstandingIdentity {
    UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: 127,
        revision,
        workload_id: 1,
        capability_revision: 1,
        session_revision: 1,
        ..WorldIdentity::default()
    })
}

fn owner() -> (MachineUnderstandingRuntime, ProducerPermit) {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 771,
            schema_version: 1,
        },
    );
    let permit = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE, DESC_APOLLO_CYCLE], true)
        .unwrap();
    (runtime, permit)
}

fn ingest(
    runtime: &mut MachineUnderstandingRuntime,
    permit: &ProducerPermit,
    seq: u64,
    value: f64,
    workload: WorkloadClass,
) -> IngestDisposition {
    ingest_with_world_id(runtime, permit, seq, value, workload, 1)
}

fn ingest_with_world_id(
    runtime: &mut MachineUnderstandingRuntime,
    permit: &ProducerPermit,
    seq: u64,
    value: f64,
    workload: WorkloadClass,
    workload_id: u64,
) -> IngestDisposition {
    let now = seq * 1_000_000_000;
    let mut current = identity(seq + 4);
    current.world.workload_id = workload_id;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: current,
        now_host_ns: now,
        workload,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    let result = runtime.ingest(
        permit,
        MachineFact {
            id: FactId(seq),
            identity: current,
            entity: EntityId(1),
            entity_kind: EntityKind::Host,
            descriptor: DESC_PRESSURE,
            source: SourceId(6),
            source_generation: 1,
            sequence: seq,
            observed_host_ns: now,
            expires_host_ns: now + 5_000_000_000,
            value: Some(FactValue::Scalar { value }),
            quality: ObservationQuality::Direct,
            confidence: 1.0,
            evidence: None,
        },
        now,
    );
    runtime.publish_cycle(now);
    result
}

fn ingest_at(
    runtime: &mut MachineUnderstandingRuntime,
    permit: &ProducerPermit,
    sequence: u64,
    now: u64,
    value: f64,
    workload: WorkloadClass,
    workload_id: u64,
) -> IngestDisposition {
    let mut current = identity(sequence + 4);
    current.world.workload_id = workload_id;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: current,
        now_host_ns: now,
        workload,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    let outcome = runtime.ingest(
        permit,
        MachineFact {
            id: FactId(sequence),
            identity: current,
            entity: EntityId(1),
            entity_kind: EntityKind::Host,
            descriptor: DESC_PRESSURE,
            source: SourceId(6),
            source_generation: 1,
            sequence,
            observed_host_ns: now,
            expires_host_ns: now + 5_000_000_000,
            value: Some(FactValue::Scalar { value }),
            quality: ObservationQuality::Direct,
            confidence: 1.0,
            evidence: None,
        },
        now,
    );
    runtime.publish_cycle(now);
    outcome
}

fn ingest_delayed(
    runtime: &mut MachineUnderstandingRuntime,
    permit: &ProducerPermit,
    sequence: u64,
    observed: u64,
    ingested: u64,
    workload: WorkloadClass,
    workload_id: u64,
) -> IngestDisposition {
    let mut current = identity(sequence + 4);
    current.world.workload_id = workload_id;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: current,
        now_host_ns: ingested,
        workload,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    let disposition = runtime.ingest(
        permit,
        MachineFact {
            id: FactId(sequence),
            identity: current,
            entity: EntityId(1),
            entity_kind: EntityKind::Host,
            descriptor: DESC_PRESSURE,
            source: SourceId(6),
            source_generation: 1,
            sequence,
            observed_host_ns: observed,
            expires_host_ns: observed + 10_000_000_000,
            value: Some(FactValue::Scalar { value: 0.45 }),
            quality: ObservationQuality::Direct,
            confidence: 1.0,
            evidence: None,
        },
        ingested,
    );
    runtime.publish_cycle(ingested);
    disposition
}

#[test]
fn r28a_delayed_target_observed_before_prediction_issuance_never_counts_as_future() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    assert!(matches!(
        ingest_delayed(
            &mut runtime,
            &permit,
            81,
            81_000_000_000,
            84_000_000_000,
            WorkloadClass::Compiling,
            1
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    assert!(matches!(
        ingest_delayed(
            &mut runtime,
            &permit,
            82,
            83_000_000_000,
            85_000_000_000,
            WorkloadClass::Compiling,
            1
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    let report = &runtime.snapshot().investigations[0];
    assert_eq!(report.independent_outcomes, 0);
    assert!(report.censored_outcomes >= 1);
    assert!(report.outcome_receipts.is_empty());

    let (mut fresh, permit) = underperforming_stream();
    assert!(fresh.investigate_underperforming_forecast(80_000_000_000));
    for (sequence, at) in [(81, 81_000_000_000), (82, 86_000_000_000)] {
        assert!(matches!(
            ingest_delayed(
                &mut fresh,
                &permit,
                sequence,
                at,
                at,
                WorkloadClass::Compiling,
                1
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    let report = &fresh.snapshot().investigations[0];
    assert_eq!(report.independent_outcomes, 1);
    assert_eq!(report.outcome_receipts.len(), 1);
    let receipt = &report.outcome_receipts[0];
    assert!(receipt.issued_ns < receipt.resolved_ns);
    assert_eq!(receipt.issued_ns, 81_000_000_000);
    assert!(!receipt.transfer);
}

#[test]
fn r40b_late_ingest_after_true_future_outcome_keeps_terminal_ingestion_clock() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    for (sequence, observed, ingested) in [
        (81, 81_000_000_000, 84_000_000_000),
        (82, 86_000_000_000, 87_000_000_000),
    ] {
        assert!(matches!(
            ingest_delayed(
                &mut runtime,
                &permit,
                sequence,
                observed,
                ingested,
                WorkloadClass::Compiling,
                1
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    let report = &runtime.snapshot().investigations[0];
    assert_eq!(report.independent_outcomes, 1);
    let receipt = &report.outcome_receipts[0];
    assert_eq!(receipt.issued_ns, 84_000_000_000);
    assert_eq!(receipt.resolved_ns, 86_000_000_000);
    assert_eq!(receipt.ingested_ns, 87_000_000_000);
    assert!(receipt.resolved_ns < receipt.ingested_ns);
    assert_eq!(
        report.updated_ns, 87_000_000_000,
        "the terminal report must never predate its own valid received outcome"
    );
    assert_eq!(
        runtime
            .snapshot()
            .evolutionary_readiness
            .observed_temporal_buckets,
        1
    );
    // Replace the exact pressure fact with a non-Direct sample, then add a
    // valid Direct Apollo cycle in the SAME producer. The sibling maintains
    // Verified source grade but MUST NOT witness pressure trial outcome #82.
    let at = 88_000_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(88),
        now_host_ns: at,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    for (sequence, descriptor, entity_kind, quality) in [
        (
            83,
            DESC_PRESSURE,
            EntityKind::Host,
            ObservationQuality::Proxy,
        ),
        (
            84,
            DESC_APOLLO_CYCLE,
            EntityKind::ApolloComponent,
            ObservationQuality::Direct,
        ),
    ] {
        let outcome = runtime.ingest(
            &permit,
            MachineFact {
                id: FactId(sequence),
                identity: identity(88),
                entity: EntityId(1),
                entity_kind,
                descriptor,
                source: SourceId(6),
                source_generation: 1,
                sequence,
                observed_host_ns: at,
                expires_host_ns: at + 5_000_000_000,
                value: Some(FactValue::Scalar { value: 0.5 }),
                quality,
                confidence: 1.0,
                evidence: None,
            },
            at,
        );
        assert!(matches!(
            outcome,
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    let sibling = runtime.publish_cycle(at);
    assert_eq!(
        sibling.coverage.get(&SourceId(6)),
        Some(&SourceStatus::Verified)
    );
    assert_eq!(
        sibling.evolutionary_readiness.observed_temporal_buckets, 0,
        "a sibling Direct observation cannot keep a superseded exact research result current"
    );
    runtime.revoke_source(SourceId(6));
    let retired = runtime.publish_owner_only(88_100_000_000, 88_000_000_000);
    assert_eq!(
        retired.evolutionary_readiness.observed_temporal_buckets, 0,
        "revoked source and retired receipt cannot count as live temporal support"
    );
    assert_eq!(
        retired
            .answer_at(UnderstandingQuery::KnowledgeGaps, 93_000_000_000)
            .evolutionary_readiness
            .observed_temporal_buckets,
        0
    );
}

#[test]
fn r50_reused_fact_id_with_different_source_sequence_is_not_live_receipt_evidence() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    for (seq, observed, received) in [
        (81, 81_000_000_000, 84_000_000_000),
        (82, 86_000_000_000, 87_000_000_000),
    ] {
        assert!(matches!(
            ingest_delayed(
                &mut runtime,
                &permit,
                seq,
                observed,
                received,
                WorkloadClass::Compiling,
                1
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    assert_eq!(
        runtime
            .snapshot()
            .evolutionary_readiness
            .observed_temporal_buckets,
        1
    );
    let at = 88_000_000_000;
    let current = identity(88);
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: current,
        now_host_ns: at,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    assert!(matches!(
        runtime.ingest(
            &permit,
            MachineFact {
                id: FactId(82), // reused by a newer Direct fact: not the prior outcome
                identity: current,
                entity: EntityId(1),
                entity_kind: EntityKind::Host,
                descriptor: DESC_PRESSURE,
                source: SourceId(6),
                source_generation: 1,
                sequence: 83,
                observed_host_ns: at,
                expires_host_ns: at + 5_000_000_000,
                value: Some(FactValue::Scalar { value: 0.5 }),
                quality: ObservationQuality::Direct,
                confidence: 1.0,
                evidence: None,
            },
            at
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    let current = runtime.publish_cycle(at);
    assert_eq!(current.evolutionary_readiness.observed_temporal_buckets, 0);
    assert!(current
        .evolutionary_readiness
        .temporal_bucket_deadlines_ns
        .is_empty());
    assert_eq!(
        current
            .evolutionary_readiness
            .verified_independent_task_attempts,
        0
    );
}

#[test]
fn r46b_previous_episode_outcome_is_not_current_even_with_identical_workload_id() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    for (sequence, observed, ingested) in [
        (81, 81_000_000_000, 84_000_000_000),
        (82, 86_000_000_000, 87_000_000_000),
    ] {
        assert!(matches!(
            ingest_delayed(
                &mut runtime,
                &permit,
                sequence,
                observed,
                ingested,
                WorkloadClass::Compiling,
                1
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    assert_eq!(
        runtime
            .snapshot()
            .evolutionary_readiness
            .observed_temporal_buckets,
        1
    );
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(88),
        now_host_ns: 88_000_000_000,
        workload: WorkloadClass::Media,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    let current = runtime.publish_cycle(88_000_000_000);
    assert_eq!(current.evolutionary_readiness.observed_temporal_buckets, 0);
    assert!(current
        .evolutionary_readiness
        .temporal_bucket_deadlines_ns
        .is_empty());
    assert_eq!(
        current
            .evolutionary_readiness
            .verified_independent_task_attempts,
        0
    );
}

#[test]
fn r46c_same_class_changed_workload_id_cannot_reuse_old_current_receipt() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    for (sequence, observed, ingested) in [
        (81, 81_000_000_000, 84_000_000_000),
        (82, 86_000_000_000, 87_000_000_000),
    ] {
        assert!(matches!(
            ingest_delayed(
                &mut runtime,
                &permit,
                sequence,
                observed,
                ingested,
                WorkloadClass::Compiling,
                1
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    assert_eq!(
        runtime
            .snapshot()
            .evolutionary_readiness
            .observed_temporal_buckets,
        1
    );
    let mut next = identity(88);
    next.world.workload_id = 2;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: next,
        now_host_ns: 88_000_000_000,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    let snapshot = runtime.publish_cycle(88_000_000_000);
    assert_eq!(snapshot.evolutionary_readiness.observed_temporal_buckets, 0);
    assert_eq!(
        snapshot
            .evolutionary_readiness
            .verified_independent_task_attempts,
        0
    );
    assert!(!snapshot.evolutionary_readiness.task_generalization_verified);
}

#[test]
fn r46d_reentered_class_cannot_count_prediction_issued_before_new_episode() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    assert!(matches!(
        ingest_delayed(
            &mut runtime,
            &permit,
            81,
            81_000_000_000,
            84_000_000_000,
            WorkloadClass::Compiling,
            1
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(85),
        now_host_ns: 85_000_000_000,
        workload: WorkloadClass::Media,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    runtime.publish_cycle(85_000_000_000);
    assert!(matches!(
        ingest_delayed(
            &mut runtime,
            &permit,
            82,
            86_000_000_000,
            86_000_000_000,
            WorkloadClass::Compiling,
            1
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.evolutionary_readiness.observed_temporal_buckets, 0);
    assert!(snapshot
        .evolutionary_readiness
        .temporal_bucket_deadlines_ns
        .is_empty());
    assert_eq!(
        snapshot
            .evolutionary_readiness
            .verified_independent_task_attempts,
        0
    );
    assert_eq!(snapshot.investigations[0].independent_outcomes, 0);
    assert!(snapshot.investigations[0].censored_outcomes >= 1);
}

#[test]
fn r28e_late_previous_class_direct_cannot_train_or_relabel_current_episode() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    let previously_resolved = runtime.snapshot().self_model.forecast_resolved;
    // Same foreground-app hash/workload ID, but the observed fact belongs
    // to the Browsing/old-class interval before Media begins at 82s.
    let at = 82_000_000_000;
    let outcome = ingest_delayed(
        &mut runtime,
        &permit,
        81,
        81_000_000_000,
        at,
        WorkloadClass::Media,
        1,
    );
    assert!(matches!(
        outcome,
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    let view = runtime.snapshot();
    assert_eq!(
        view.investigations[0].status,
        InvestigationVerdict::Censored
    );
    assert!(view.investigations[0].outcome_receipts.is_empty());
    assert_eq!(view.self_model.forecast_resolved, previously_resolved);
    assert!(
        view.query_claims.iter().any(|claim| {
            claim.source == Some(SourceId(6))
                && claim.source_sequence == Some(81)
                && claim.observed_ns == 81_000_000_000
        }),
        "old technical inventory can be retained without becoming Media training"
    );
    assert!(!view.research_portfolio.field_generalization_verified);
    assert!(!view.research_portfolio.promoted_to_core);
}

#[test]
fn r28f_stale_class_fact_cannot_start_research_in_new_class_same_workload_hash() {
    let (mut runtime, permit) = underperforming_stream();
    let at_new_class = 81_000_000_000;
    let current = identity(85);
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: current,
        now_host_ns: at_new_class,
        workload: WorkloadClass::Media,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    // The last Compiling Direct from 80s remains within its TTL, but it
    // CANNOT witness a newly proposed Media-class research study.
    assert!(!runtime.investigate_underperforming_forecast(at_new_class));
    assert!(matches!(
        ingest_at(
            &mut runtime,
            &permit,
            81,
            at_new_class + 100_000_000,
            0.61,
            WorkloadClass::Media,
            1
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    assert!(runtime.investigate_underperforming_forecast(at_new_class + 100_000_000));
    assert_eq!(
        runtime.snapshot().investigations.len(),
        0,
        "new research starts on owner state but is visible only after publication"
    );
    assert_eq!(
        runtime
            .publish_cycle(at_new_class + 100_000_000)
            .investigations
            .len(),
        1
    );
}

#[test]
fn r28a_transfer_delayed_target_cannot_be_retrospectively_scored() {
    let (mut runtime, permit, seq, t0) = exploratory_trend_winner();
    for (n, observed, ingested) in [
        (1, t0 + 1_000_000_000, t0 + 1_000_000_000),
        (2, t0 + 2_000_000_000, t0 + 5_000_000_000),
        (3, t0 + 4_000_000_000, t0 + 6_000_000_000),
    ] {
        assert!(matches!(
            ingest_delayed(
                &mut runtime,
                &permit,
                seq + n,
                observed,
                ingested,
                WorkloadClass::Media,
                22
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    let report = &runtime.snapshot().investigations[0];
    assert_eq!(report.transfer_status, Some(TransferVerdict::Collecting));
    assert_eq!(report.transfer_independent_outcomes, 0);
    assert!(report.transfer_censored_outcomes >= 1);
    assert!(report
        .outcome_receipts
        .iter()
        .all(|receipt| !receipt.transfer));
}

#[test]
fn r47_selected_transfer_boundary_counts_terminal_once_and_waiting_is_preserved() {
    let (mut waiting, _, seq, t0) = exploratory_trend_winner();
    assert!(waiting.begin_cycle(UnderstandingCycleInput {
        identity: identity(seq + 5),
        now_host_ns: t0 + 1_000_000_000,
        workload: WorkloadClass::Media,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    let waiting_view = waiting.publish_cycle(t0 + 1_000_000_000);
    assert_eq!(
        waiting_view.investigations[0].transfer_status,
        Some(TransferVerdict::AwaitingNewContext)
    );
    assert_eq!(waiting_view.self_model.research_transfer_terminal, 0);

    let (mut runtime, permit, seq, t0) = exploratory_trend_winner();
    assert!(matches!(
        ingest_at(
            &mut runtime,
            &permit,
            seq + 1,
            t0 + 1_000_000_000,
            0.25,
            WorkloadClass::Media,
            22
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    let selected = runtime.snapshot();
    assert_eq!(
        selected.investigations[0].transfer_status,
        Some(TransferVerdict::Collecting)
    );
    let before_terminal = selected.self_model.research_transfer_terminal;
    let mut back = identity(seq + 6);
    back.world.workload_id = 1;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: back,
        now_host_ns: t0 + 2_000_000_000,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    let ended = runtime.publish_cycle(t0 + 2_000_000_000);
    assert_eq!(
        ended.investigations[0].status,
        InvestigationVerdict::BetterThanPersistence
    );
    assert_eq!(
        ended.investigations[0].transfer_status,
        Some(TransferVerdict::Censored)
    );
    assert_eq!(
        ended.self_model.research_transfer_terminal,
        before_terminal + 1
    );
    assert_eq!(ended.self_model.research_transfer_supported, 0);
    assert_eq!(ended.self_model.research_transfer_rejected, 0);
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(seq + 7),
        now_host_ns: t0 + 3_000_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    assert_eq!(
        runtime
            .publish_cycle(t0 + 3_000_000_000)
            .self_model
            .research_transfer_terminal,
        before_terminal + 1
    );
}

fn exploratory_trend_winner() -> (MachineUnderstandingRuntime, ProducerPermit, u64, u64) {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    let start = 0.5 + 0.2 * 8.0_f64.sin();
    for seq in 81..=145 {
        let value = start + 0.003 * (seq - 80) as f64;
        assert!(matches!(
            ingest(&mut runtime, &permit, seq, value, WorkloadClass::Compiling),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let state = runtime.snapshot().investigations[0].clone();
        if state.status != InvestigationVerdict::Collecting {
            assert_eq!(state.status, InvestigationVerdict::BetterThanPersistence);
            assert_eq!(
                state.exploratory_method,
                Some(ExploratoryMethod::OneStepTrend)
            );
            assert_eq!(
                state.transfer_status,
                Some(TransferVerdict::AwaitingNewContext)
            );
            assert!(!state.causal_verified && !state.admitted);
            return (runtime, permit, seq, seq * 1_000_000_000);
        }
    }
    panic!("expected precommitted trend method from independent exploratory buckets")
}

#[test]
fn r10_r11_prospective_new_context_supports_frozen_method_without_core_authority() {
    let (mut runtime, permit, seq0, t0) = exploratory_trend_winner();
    let started = runtime.snapshot().investigations[0].clone();
    assert_eq!(started.transfer_independent_outcomes, 0);
    assert_eq!(runtime.snapshot().self_model.verified_benefit, None);
    let mut result = None;
    let mut now = t0;
    for i in 0..30_u64 {
        now += if i == 0 { 1_000_000_000 } else { 4_000_000_000 };
        let seq = seq0 + i + 1;
        let value = 0.25 + i as f64 * 0.004;
        assert!(matches!(
            ingest_at(
                &mut runtime,
                &permit,
                seq,
                now,
                value,
                WorkloadClass::Media,
                22
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let report = runtime.snapshot().investigations[0].clone();
        if !matches!(
            report.transfer_status,
            Some(TransferVerdict::AwaitingNewContext | TransferVerdict::Collecting)
        ) {
            result = Some(report);
            break;
        }
    }
    let verified = result.expect("bounded heldout in independent technical workload");
    assert_eq!(verified.transfer_status, Some(TransferVerdict::Supported));
    assert_eq!(verified.transfer_context, Some(WorkloadClass::Media));
    assert_eq!(
        verified
            .outcome_receipts
            .iter()
            .filter(|receipt| receipt.transfer)
            .count(),
        usize::from(verified.transfer_independent_outcomes)
    );
    assert!(verified.outcome_receipts.iter().all(|receipt| {
        receipt.issued_ns < receipt.resolved_ns
            && receipt.resolved_ns <= receipt.ingested_ns
            && receipt.baseline_abs_error.is_finite()
            && receipt.trend_abs_error.is_finite()
            && receipt.mean_abs_error.is_finite()
    }));
    assert_eq!(verified.transfer_trend_mae, verified.transfer_method_mae);
    assert!(verified.transfer_mean_mae.is_some());
    assert!(verified.transfer_trend_lower.is_some());
    assert!(verified.transfer_mean_lower.is_some());
    assert_eq!(verified.transfer_workload_id, Some(22));
    assert!(verified.transfer_independent_outcomes >= 12);
    assert!(verified.transfer_method_mae.unwrap() < verified.transfer_persistence_mae.unwrap());
    assert!(verified.transfer_improvement_lower_95.unwrap() > 0.0);
    assert_eq!(runtime.snapshot().self_model.research_transfer_terminal, 1);
    assert_eq!(runtime.snapshot().self_model.research_transfer_supported, 1);
    assert_eq!(runtime.snapshot().self_model.verified_benefit, None);
    assert!(!verified.causal_verified && !verified.admitted);
    let queried = runtime
        .snapshot()
        .answer_at(UnderstandingQuery::KnowledgeGaps, now);
    assert_eq!(
        queried.investigations[0].transfer_status,
        Some(TransferVerdict::Supported)
    );
    let checkpoint = MachineUnderstandingCheckpoint::capture(&runtime);
    assert!(checkpoint.investigations[0].outcome_receipts.is_empty());
    assert!(checkpoint.investigations[0].well_formed_historical());
    let mut fraudulent = checkpoint.clone();
    fraudulent.investigations[0].transfer_context =
        Some(fraudulent.investigations[0].issue_context);
    let (mut no_false_transfer, _) = owner();
    assert!(fraudulent.restore_into(&mut no_false_transfer).is_err());
    let mut over_budget = checkpoint.clone();
    over_budget.investigations[0].transfer_observations = 65;
    let (mut no_over_budget, _) = owner();
    assert!(over_budget.restore_into(&mut no_over_budget).is_err());
    for terminal in [TransferVerdict::Inconclusive, TransferVerdict::Censored] {
        let mut excessive_terminal = checkpoint.clone();
        excessive_terminal.investigations[0].transfer_status = Some(terminal);
        excessive_terminal.investigations[0].transfer_observations = 65;
        let (mut cold, _) = owner();
        assert!(excessive_terminal.restore_into(&mut cold).is_err());
    }
    let mut impossible_transfer_counts = checkpoint.clone();
    impossible_transfer_counts.investigations[0].transfer_censored_outcomes =
        impossible_transfer_counts.investigations[0].transfer_observations;
    let (mut no_impossible_transfer, _) = owner();
    assert!(impossible_transfer_counts
        .restore_into(&mut no_impossible_transfer)
        .is_err());
    let mut impossible_exploration_counts = checkpoint.clone();
    impossible_exploration_counts.investigations[0].censored_outcomes =
        impossible_exploration_counts.investigations[0].observations;
    let (mut no_impossible_exploration, _) = owner();
    assert!(impossible_exploration_counts
        .restore_into(&mut no_impossible_exploration)
        .is_err());
    let mut reused_exploration_workload = checkpoint.clone();
    assert!(reused_exploration_workload.investigations[0]
        .explored_workload_ids
        .contains(&1));
    reused_exploration_workload.investigations[0].transfer_workload_id = Some(1);
    let (mut no_reused_workload, _) = owner();
    assert!(reused_exploration_workload
        .restore_into(&mut no_reused_workload)
        .is_err());
    let (mut cold, _) = owner();
    checkpoint.restore_into(&mut cold).unwrap();
    assert_eq!(
        cold.publish_owner_only(now + 1, 0).investigations[0].transfer_status,
        Some(TransferVerdict::Supported)
    );
    assert_eq!(cold.snapshot().self_model.research_transfer_supported, 0);
}

#[test]
fn r10_r11_unfavorable_new_context_is_rejected_even_after_exploratory_success() {
    let (mut runtime, permit, seq0, t0) = exploratory_trend_winner();
    let mut now = t0;
    let mut result = None;
    for i in 0..30_u64 {
        now += if i == 0 { 1_000_000_000 } else { 4_000_000_000 };
        let seq = seq0 + i + 1;
        let value = if i % 2 == 0 { 0.25 } else { 0.75 };
        assert!(matches!(
            ingest_at(
                &mut runtime,
                &permit,
                seq,
                now,
                value,
                WorkloadClass::Media,
                22
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let report = runtime.snapshot().investigations[0].clone();
        if !matches!(
            report.transfer_status,
            Some(TransferVerdict::AwaitingNewContext | TransferVerdict::Collecting)
        ) {
            result = Some(report);
            break;
        }
    }
    let rejected = result.expect("bounded negative transfer holdout");
    assert_eq!(rejected.transfer_status, Some(TransferVerdict::Rejected));
    assert_eq!(rejected.status, InvestigationVerdict::BetterThanPersistence);
    assert!(rejected.transfer_method_mae.unwrap() > rejected.transfer_persistence_mae.unwrap());
    assert!(rejected.transfer_improvement_upper_95.unwrap() < 0.0);
    assert_eq!(runtime.snapshot().self_model.research_transfer_rejected, 1);
    assert!(!rejected.causal_verified && !rejected.admitted);
}

#[test]
fn r10_r12_same_class_new_workload_is_not_a_heldout_context_and_restart_abstains() {
    let (mut runtime, permit, seq0, t0) = exploratory_trend_winner();
    for i in 0..4_u64 {
        let seq = seq0 + i + 1;
        let now = t0 + (i + 1) * 1_000_000_000;
        let _ = ingest_at(
            &mut runtime,
            &permit,
            seq,
            now,
            0.5 + i as f64 * 0.002,
            WorkloadClass::Compiling,
            99,
        );
    }
    let awaiting = runtime.snapshot().investigations[0].clone();
    assert_eq!(
        awaiting.transfer_status,
        Some(TransferVerdict::AwaitingNewContext)
    );
    assert_eq!(awaiting.transfer_independent_outcomes, 0);
    let stale_snapshot = runtime.snapshot();
    assert!(stale_snapshot
        .answer_at(
            UnderstandingQuery::KnowledgeGaps,
            stale_snapshot.watermark_ns + 6_000_000_000
        )
        .investigations
        .is_empty());
    let checkpoint = MachineUnderstandingCheckpoint::capture(&runtime);
    assert_eq!(
        checkpoint.investigations[0].transfer_status,
        Some(TransferVerdict::Censored)
    );
    let (mut cold, _) = owner();
    checkpoint.restore_into(&mut cold).unwrap();
    assert_eq!(
        cold.publish_owner_only(t0 + 5_000_000_000, 0)
            .investigations[0]
            .transfer_status,
        Some(TransferVerdict::Censored)
    );
    assert_eq!(cold.snapshot().self_model.research_transfer_supported, 0);
}

#[test]
fn r10_r12_new_context_revocation_cancels_transfer_and_forged_support_fails_closed() {
    let (mut runtime, permit, seq0, t0) = exploratory_trend_winner();
    for i in 0..4_u64 {
        let seq = seq0 + i + 1;
        let now = t0 + 1_000_000_000 + i * 4_000_000_000;
        assert!(matches!(
            ingest_at(
                &mut runtime,
                &permit,
                seq,
                now,
                0.25 + i as f64 * 0.004,
                WorkloadClass::Media,
                22
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    assert_eq!(
        runtime.snapshot().investigations[0].transfer_status,
        Some(TransferVerdict::Collecting)
    );
    runtime.revoke_source(SourceId(6));
    let snapshot = runtime.publish_owner_only(t0 + 20_000_000_000, t0 + 13_000_000_000);
    assert_eq!(
        snapshot.investigations[0].transfer_status,
        Some(TransferVerdict::Censored)
    );
    assert_eq!(snapshot.self_model.research_transfer_terminal, 1);
    assert_eq!(snapshot.self_model.research_transfer_supported, 0);
    let mut forged = MachineUnderstandingCheckpoint::capture(&runtime);
    forged.investigations[0].transfer_status = Some(TransferVerdict::Supported);
    let (mut cold, _) = owner();
    assert!(forged.restore_into(&mut cold).is_err());
}

fn underperforming_stream() -> (MachineUnderstandingRuntime, ProducerPermit) {
    let (mut runtime, permit) = owner();
    // Existing ForecastBook independently issues EMA and context/persistence
    // predictions; this smooth, nonstationary trace exposes a poor EMA as in
    // the established E07 integration test. The research ledger does not
    // fabricate the original gap or bypass the score eligibility threshold.
    for seq in 1..=80_u64 {
        let value = 0.5 + 0.2 * ((seq as f64) / 10.0).sin();
        assert!(matches!(
            ingest(&mut runtime, &permit, seq, value, WorkloadClass::Compiling),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    assert_eq!(
        GapDetector::observe(&runtime.snapshot()),
        Some(CoverageGap::LowPredictiveSupport)
    );
    (runtime, permit)
}

#[test]
fn r01_r05_predeclared_gap_to_future_holdout_with_no_new_authority() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    assert!(!runtime.investigate_underperforming_forecast(80_000_000_000));
    let started = runtime.publish_cycle(80_000_000_000);
    assert_eq!(started.investigations.len(), 1);
    assert_eq!(
        started.investigations[0].status,
        InvestigationVerdict::Collecting
    );
    assert_eq!(started.self_model.research_investigations_started, 1);
    assert_eq!(started.self_model.verified_benefit, None);
    assert!(!started.investigations[0].causal_verified);
    assert!(!started.investigations[0].admitted);

    let start = 0.5 + 0.2 * (8.0_f64).sin();
    let mut final_report = None;
    for seq in 81..=145_u64 {
        // A genuinely new technical context is observed in the second half.
        // This is within-host holdout, not a transferred trained model.
        let workload = if seq < 122 {
            WorkloadClass::Compiling
        } else {
            WorkloadClass::Browsing
        };
        let value = start + 0.003 * (seq - 80) as f64;
        let _ = ingest(&mut runtime, &permit, seq, value, workload);
        let report = runtime.snapshot().investigations[0].clone();
        if report.status != InvestigationVerdict::Collecting {
            final_report = Some(report);
            break;
        }
    }
    let report = final_report.expect("bounded study terminates after independent future samples");
    assert!(report.independent_outcomes >= 12);
    assert!(report.persistence_mae.unwrap() > 0.0);
    assert!(report.trend_mae.unwrap() < report.persistence_mae.unwrap());
    assert!(report.two_point_mean_mae.unwrap().is_finite());
    assert!(report.improvement_lower_95.unwrap().is_finite());
    assert!(matches!(
        report.status,
        InvestigationVerdict::BetterThanPersistence | InvestigationVerdict::Inconclusive
    ));
    assert!(report.contexts_evaluated >= 2);
    assert!(report.different_context_outcomes > 0);
    assert!(!report.causal_verified && !report.admitted);
    assert_eq!(runtime.snapshot().self_model.verified_benefit, None);
    assert_eq!(
        runtime
            .snapshot()
            .self_model
            .research_investigations_terminal,
        1
    );
    // Completed trial is read-only historical diagnostic, not a real-world
    // action receipt or candidate for admission by RSI's generation owner.
    let queried = runtime.snapshot().answer_at(
        UnderstandingQuery::KnowledgeGaps,
        runtime.snapshot().watermark_ns,
    );
    assert_eq!(queried.investigations[0].id, report.id);
    assert_eq!(queried.investigations[0].status, report.status);

    let checkpoint = MachineUnderstandingCheckpoint::capture(&runtime);
    assert_eq!(checkpoint.investigations.len(), 1);
    let mut forged = checkpoint.clone();
    forged.investigations[0].admitted = true;
    let (mut denied, _) = owner();
    assert!(forged.restore_into(&mut denied).is_err());
    assert!(denied
        .publish_owner_only(200_000_000_000, 0)
        .investigations
        .is_empty());
    let mut forged_evidence = checkpoint.clone();
    forged_evidence.investigations[0].status = InvestigationVerdict::BetterThanPersistence;
    forged_evidence.investigations[0].independent_outcomes = 0;
    let (mut no_support, _) = owner();
    assert!(forged_evidence.restore_into(&mut no_support).is_err());
    let (mut restored, _) = owner();
    checkpoint.restore_into(&mut restored).unwrap();
    let historical = restored.publish_owner_only(200_000_000_000, 0);
    assert_eq!(historical.watermark_ns, 0);
    assert_eq!(historical.investigations.len(), 1);
    assert_eq!(historical.investigations[0].id, report.id);
    assert!(!historical.investigations[0].admitted);
    assert!(!historical.investigations[0].causal_verified);
    assert_ne!(
        historical.investigations[0].status,
        InvestigationVerdict::Collecting
    );
}

#[test]
fn r03_r04_method_comparison_and_negative_result_retained_without_promotion() {
    for mode in [0, 1, 2] {
        let (mut runtime, permit) = underperforming_stream();
        assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
        let mut terminal = None;
        for seq in 81..=145_u64 {
            let value = match mode {
                0 => {
                    if seq % 2 == 0 {
                        0.75
                    } else {
                        0.25
                    }
                }
                1 => {
                    if seq % 5 == 3 {
                        0.4
                    } else {
                        0.5
                    }
                }
                _ => 0.50,
            };
            let _ = ingest(&mut runtime, &permit, seq, value, WorkloadClass::Compiling);
            let report = runtime.snapshot().investigations[0].clone();
            if report.status != InvestigationVerdict::Collecting {
                terminal = Some(report);
                break;
            }
        }
        let report = terminal.expect("bounded completion");
        if mode == 0 {
            assert_eq!(report.status, InvestigationVerdict::BetterThanPersistence);
            assert!(report.trend_mae.unwrap() > report.persistence_mae.unwrap());
            assert!(report.two_point_mean_mae.unwrap() < report.persistence_mae.unwrap());
            assert_eq!(
                report.exploratory_method,
                Some(ExploratoryMethod::TwoPointMean)
            );
        } else if mode == 1 {
            assert!(matches!(
                report.status,
                InvestigationVerdict::WorseThanPersistence | InvestigationVerdict::Inconclusive
            ));
            assert!(report.trend_mae.unwrap() > report.persistence_mae.unwrap());
            assert!(report.two_point_mean_mae.unwrap() > report.persistence_mae.unwrap());
            assert_eq!(report.exploratory_method, None);
        } else {
            assert_eq!(report.status, InvestigationVerdict::Inconclusive);
        }
        assert!(report.independent_outcomes >= 12);
        assert!(!report.causal_verified && !report.admitted);
        assert_eq!(runtime.snapshot().self_model.verified_benefit, None);
    }
}

#[test]
fn r03_workload_id_transition_never_scores_another_task_same_class() {
    let (mut runtime, permit) = underperforming_stream();
    // A's Direct fact and poor score remain TTL-live after a world workload
    // identifier change. Class is still Compiling, but this is another task.
    let mut world_b = identity(85);
    world_b.world.workload_id = 22;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: world_b,
        now_host_ns: 81_000_000_000,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    assert!(!runtime.investigate_underperforming_forecast(81_000_000_000));
    // New authenticated Direct under B opens a new prospective question.
    assert!(matches!(
        ingest_with_world_id(
            &mut runtime,
            &permit,
            81,
            0.61,
            WorkloadClass::Compiling,
            22
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    assert!(runtime.investigate_underperforming_forecast(81_000_000_000));
    let _ = ingest_with_world_id(
        &mut runtime,
        &permit,
        82,
        0.62,
        WorkloadClass::Compiling,
        22,
    );
    let _ = ingest_with_world_id(
        &mut runtime,
        &permit,
        83,
        0.63,
        WorkloadClass::Compiling,
        33,
    );
    // A B-issued prediction cannot be resolved from C, despite identical
    // WorkloadClass, source, generation, entity and descriptor.
    assert_eq!(runtime.snapshot().investigations[0].independent_outcomes, 0);
    let _ = ingest_with_world_id(
        &mut runtime,
        &permit,
        84,
        0.64,
        WorkloadClass::Compiling,
        33,
    );
    let _ = ingest_with_world_id(
        &mut runtime,
        &permit,
        85,
        0.65,
        WorkloadClass::Compiling,
        33,
    );
    let _ = ingest_with_world_id(
        &mut runtime,
        &permit,
        86,
        0.66,
        WorkloadClass::Compiling,
        33,
    );
    assert!(runtime.snapshot().investigations[0].independent_outcomes <= 1);
    assert!(!runtime.snapshot().investigations[0].admitted);
}

#[test]
fn r03_late_direct_from_another_workload_id_is_censored_even_if_ingress_accepts_scope() {
    let (mut runtime, permit) = underperforming_stream();
    let _ = ingest(&mut runtime, &permit, 81, 0.61, WorkloadClass::Compiling);
    assert!(runtime.investigate_underperforming_forecast(81_000_000_000));
    let _ = ingest(&mut runtime, &permit, 82, 0.62, WorkloadClass::Compiling);
    let mut new_world = identity(88);
    new_world.world.workload_id = 22;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: new_world,
        now_host_ns: 83_000_000_000,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    // The technical ingestion contract deliberately allows a source's
    // previously-live workload scope; R03 must be STRICTER than ingress.
    let mut old = identity(87);
    old.world.workload_id = 1;
    let status = runtime.ingest(
        &permit,
        MachineFact {
            id: FactId(83),
            identity: old,
            entity: EntityId(1),
            entity_kind: EntityKind::Host,
            descriptor: DESC_PRESSURE,
            source: SourceId(6),
            source_generation: 1,
            sequence: 83,
            observed_host_ns: 83_000_000_000,
            expires_host_ns: 88_000_000_000,
            value: Some(FactValue::Scalar { value: 0.63 }),
            quality: ObservationQuality::Direct,
            confidence: 1.0,
            evidence: None,
        },
        83_000_000_000,
    );
    assert!(
        matches!(
            status,
            IngestDisposition::Inserted | IngestDisposition::Updated
        ),
        "late sample disposition: {status:?}"
    );
    runtime.publish_cycle(83_000_000_000);
    let report = &runtime.snapshot().investigations[0];
    assert_eq!(report.status, InvestigationVerdict::Censored);
    assert_eq!(report.independent_outcomes, 0);
    assert!(!report.causal_verified);
}

#[test]
fn r03_confirmed_producer_failure_immediately_retires_investigation() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    runtime.mark_producer_silent(SourceId(6), 81_000_000_000);
    let retired = runtime.publish_owner_only(81_000_000_000, 80_000_000_000);
    assert_eq!(
        retired.investigations[0].status,
        InvestigationVerdict::Censored
    );
    assert_eq!(retired.self_model.research_investigations_terminal, 1);
    runtime.mark_producer_silent(SourceId(6), 81_100_000_000);
    assert_eq!(
        runtime
            .publish_owner_only(81_100_000_000, 80_000_000_000)
            .self_model
            .research_investigations_terminal,
        1
    );
    let _ = ingest(&mut runtime, &permit, 82, 0.7, WorkloadClass::Compiling);
    assert_eq!(
        runtime.snapshot().investigations[0].status,
        InvestigationVerdict::Censored
    );
    assert_eq!(
        runtime
            .snapshot()
            .self_model
            .research_investigations_terminal,
        1
    );
}

#[test]
fn r16_hard_denial_retires_direct_and_stale_permit_cannot_reauthorize_itself() {
    for denied in [
        SourceStatus::PermissionDenied,
        SourceStatus::Disabled,
        SourceStatus::Unsupported,
    ] {
        let (mut runtime, old_permit) = owner();
        assert!(matches!(
            ingest(&mut runtime, &old_permit, 1, 0.5, WorkloadClass::Compiling),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert_eq!(
            runtime.snapshot().coverage.get(&SourceId(6)),
            Some(&SourceStatus::Verified)
        );
        runtime.mark_unavailable_source(SourceId(6), denied);
        let no_data = runtime.publish_owner_only(1_100_000_000, 1_000_000_000);
        assert_eq!(no_data.coverage.get(&SourceId(6)), Some(&denied));
        assert!(no_data
            .query_claims
            .iter()
            .all(|claim| { claim.source != Some(SourceId(6)) || claim.value.is_none() }));
        assert!(!runtime.is_current_direct_producer(SourceId(6), 1, &[DESC_PRESSURE]));
        // Begin a new technical cycle, but the original ProducerPermit is
        // still an OLD Arc. No new source grant was issued.
        assert_eq!(
            ingest(&mut runtime, &old_permit, 2, 0.6, WorkloadClass::Compiling),
            IngestDisposition::PermissionRejected
        );
        assert_eq!(runtime.snapshot().coverage.get(&SourceId(6)), Some(&denied));

        let new_permit = runtime
            .authorize_source(SourceId(6), 2, 1, &[DESC_PRESSURE], true)
            .expect("explicit new registration");
        let now = 3_000_000_000;
        let current = identity(7);
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: current,
            now_host_ns: now,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(35.0),
            optional_work_allowed: true,
        }));
        assert_eq!(
            runtime.ingest(
                &new_permit,
                MachineFact {
                    id: FactId(3),
                    identity: current,
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6),
                    source_generation: 2,
                    sequence: 3,
                    observed_host_ns: now,
                    expires_host_ns: now + 5_000_000_000,
                    value: Some(FactValue::Scalar { value: 0.61 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                now
            ),
            IngestDisposition::Inserted
        );
        assert_eq!(
            runtime.publish_cycle(now).coverage.get(&SourceId(6)),
            Some(&SourceStatus::Verified)
        );
    }
}

#[test]
fn r03_deadline_is_enforced_without_relying_on_daemon_begin_cycle() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    // Do not call begin_cycle: this tests the in-process API directly. A
    // Direct sample's observation time is just BEFORE expiry, but arrives
    // AFTER deadline. The receipt's delivery time, not only its observation
    // timestamp, must prevent a late study from claiming Better.
    let last = 80_000_000_000 + 15 * 60_000_000_000 + 1;
    let observed = last - 1_000_000_000;
    let status = runtime.ingest(
        &permit,
        MachineFact {
            id: FactId(81),
            identity: identity(84),
            entity: EntityId(1),
            entity_kind: EntityKind::Host,
            descriptor: DESC_PRESSURE,
            source: SourceId(6),
            source_generation: 1,
            sequence: 81,
            observed_host_ns: observed,
            expires_host_ns: observed + 5_000_000_000,
            value: Some(FactValue::Scalar { value: 0.6 }),
            quality: ObservationQuality::Direct,
            confidence: 1.0,
            evidence: None,
        },
        last,
    );
    assert!(
        matches!(
            status,
            IngestDisposition::Inserted | IngestDisposition::Updated
        ),
        "late sample disposition: {status:?}"
    );
    let report = &runtime.publish_cycle(last).investigations[0];
    assert!(matches!(
        report.status,
        InvestigationVerdict::Inconclusive | InvestigationVerdict::Censored
    ));
    assert!(!report.causal_verified && !report.admitted);
}

#[test]
fn r11_adjacent_5s_wall_bucket_boundary_does_not_count_as_independent() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    // A valid prospective outcome at t=84.95s and another at 85.05s land in
    // distinct floor(t/5s) buckets but only 100ms apart. Neither study can
    // call them two temporally independent observations.
    let samples = [
        (81, 81_000_000_000_u64, 0.60),
        (82, 84_950_000_000_u64, 0.62),
        (83, 85_050_000_000_u64, 0.63),
    ];
    for (seq, now, value) in samples {
        assert!(matches!(
            ingest_at(
                &mut runtime,
                &permit,
                seq,
                now,
                value,
                WorkloadClass::Compiling,
                1
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    let report = &runtime.snapshot().investigations[0];
    assert_eq!(report.status, InvestigationVerdict::Collecting);
    assert_eq!(report.independent_outcomes, 1);
    assert!(report.censored_outcomes >= 1);
    assert!(!report.causal_verified && !report.admitted);
}

#[test]
fn r03_revoke_and_out_of_order_cannot_resolve_future_study_or_resume_on_restart() {
    let (mut runtime, permit) = underperforming_stream();
    assert!(runtime.investigate_underperforming_forecast(80_000_000_000));
    let _ = ingest(&mut runtime, &permit, 81, 0.6, WorkloadClass::Compiling);
    let before = runtime.snapshot().investigations[0].independent_outcomes;
    // Simulated, stale sequence submitted to the genuine validator.
    let wrong = runtime.ingest(
        &permit,
        MachineFact {
            id: FactId(80),
            identity: identity(85),
            entity: EntityId(1),
            entity_kind: EntityKind::Host,
            descriptor: DESC_PRESSURE,
            source: SourceId(6),
            source_generation: 1,
            sequence: 80,
            observed_host_ns: 81_000_000_000,
            expires_host_ns: 85_000_000_000,
            value: Some(FactValue::Scalar { value: 0.2 }),
            quality: ObservationQuality::Direct,
            confidence: 1.0,
            evidence: None,
        },
        81_000_000_000,
    );
    assert_eq!(wrong, IngestDisposition::OutOfOrder);
    assert_eq!(
        runtime.snapshot().investigations[0].independent_outcomes,
        before
    );
    runtime.revoke_source(SourceId(6));
    let censored = runtime.publish_owner_only(82_000_000_000, 81_000_000_000);
    assert_eq!(
        censored.investigations[0].status,
        InvestigationVerdict::Censored
    );
    assert_eq!(censored.investigations[0].independent_outcomes, before);
    assert!(!runtime.investigate_underperforming_forecast(82_000_000_000));

    let checkpoint = MachineUnderstandingCheckpoint::capture(&runtime);
    let (mut restored, _) = owner();
    checkpoint.restore_into(&mut restored).unwrap();
    let historical = restored.publish_owner_only(83_000_000_000, 0);
    assert_eq!(
        historical.investigations[0].status,
        InvestigationVerdict::Censored
    );
    assert_eq!(historical.self_model.research_investigations_started, 0);
    assert!(!historical.investigations[0].causal_verified);
}

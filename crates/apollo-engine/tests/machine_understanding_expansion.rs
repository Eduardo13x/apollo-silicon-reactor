use std::collections::BTreeMap;
use std::thread;
use std::time::Duration;

use apollo_engine::engine::machine_understanding::*;
use apollo_engine::engine::world_state::WorldIdentity;

fn identity(epoch: u64) -> UnderstandingIdentity {
    UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: epoch,
        revision: 4,
        workload_id: 1,
        capability_revision: 1,
        session_revision: 1,
        ..WorldIdentity::default()
    })
}

fn job(id: u64) -> ExpansionResearchJob {
    ExpansionResearchJob {
        id,
        entity: EntityId(1),
        source_fact: FactId(id),
        source_sequence: id,
        identity: identity(42),
        source: SourceId(6),
        source_generation: 1,
        issued_ns: 1_000_000_000,
        manifest: ExpansionManifest::ema(SourceId(6), DESC_PRESSURE),
        inputs: vec![Some(NumericSample {
            value: 0.25,
            unit: Unit::Fraction,
        })],
        registered_units: BTreeMap::from([(DESC_PRESSURE, Unit::Fraction)]),
        prior_ema: Some(0.20),
    }
}

fn poll_result(
    worker: &mut ExpansionWorker,
    identity: UnderstandingIdentity,
    now_ns: u64,
) -> ResearchCompletion {
    for _ in 0..200 {
        if let Some(result) = worker.poll(identity, now_ns, true) {
            return result;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("bounded research worker did not terminate");
}

#[test]
fn one_running_one_pending_latest_wins_without_promotion() {
    let mut worker = ExpansionWorker::default();
    assert_eq!(
        worker.submit(job(1), identity(42), 1_000_000_000, true),
        ResearchSubmit::Started
    );
    assert_eq!(
        worker.submit(job(2), identity(42), 1_000_000_000, true),
        ResearchSubmit::ReplacedPending
    );
    assert_eq!(
        worker.submit(job(3), identity(42), 1_000_000_000, true),
        ResearchSubmit::ReplacedPending
    );
    assert_eq!(worker.counters().replaced_pending, 1);
    let first = poll_result(&mut worker, identity(42), 1_100_000_000);
    assert_eq!(first.id, 1);
    let second = poll_result(&mut worker, identity(42), 1_100_000_000);
    assert_eq!(second.id, 3);
    assert_eq!(worker.counters().submitted, 3);
    assert!(!worker.is_busy());
    // A computed scalar never becomes Gold or an action receipt.
    assert!(matches!(
        second.terminal,
        ResearchTerminal::Completed | ResearchTerminal::Rejected
    ));
}

#[test]
fn revoked_or_changed_epoch_cancels_work_and_inflight_output() {
    let mut worker = ExpansionWorker::default();
    assert_eq!(
        worker.submit(job(1), identity(42), 1_000_000_000, false),
        ResearchSubmit::Rejected
    );
    assert_eq!(
        worker.submit(job(2), identity(42), 1_000_000_000, true),
        ResearchSubmit::Started
    );
    worker.cancel();
    let result = poll_result(&mut worker, identity(43), 1_100_000_000);
    assert_eq!(result.terminal, ResearchTerminal::Cancelled);
    assert!(result.result.is_none());
    assert_eq!(worker.counters().cancelled, 1);
}

#[test]
fn cycle_and_unknown_descriptor_are_not_executable() {
    let mut bad = job(4);
    bad.manifest.inputs = vec![DescriptorId(999)];
    assert_eq!(
        ExpansionWorker::default().submit(bad, identity(42), 1_000_000_000, true),
        ResearchSubmit::Rejected
    );
    let mut cyclic = job(5);
    cyclic.manifest.operations[1] = Transform::Ema {
        node: 1,
        alpha: 0.35,
    };
    assert_eq!(
        ExpansionWorker::default().submit(cyclic, identity(42), 1_000_000_000, true),
        ResearchSubmit::Rejected
    );
}

#[test]
fn real_inprocess_observation_to_gap_research_to_query_has_no_authority() {
    // Technical synthetic stream, no daemon/global state/files. One live
    // authenticated writer and exact source observations, with a prospective
    // model demonstrably worse than persistence on this smooth stream.
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(42),
        UnderstandingOrigin {
            installation_id: 901,
            schema_version: 1,
        },
    );
    let permit = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    let mut timestamp = 1_000_000_000;
    for sequence in 1..=80_u64 {
        timestamp = sequence * 1_000_000_000;
        let mut current = identity(42);
        current.world.revision = sequence + 4;
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: current,
            now_host_ns: timestamp,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(35.0),
            optional_work_allowed: true,
        }));
        let value = 0.5 + 0.2 * ((sequence as f64) / 10.0).sin();
        let disposition = runtime.ingest(
            &permit,
            MachineFact {
                id: FactId(sequence),
                identity: current,
                entity: EntityId(1),
                entity_kind: EntityKind::Host,
                descriptor: DESC_PRESSURE,
                source: SourceId(6),
                source_generation: 1,
                sequence,
                observed_host_ns: timestamp,
                expires_host_ns: timestamp + 5_000_000_000,
                value: Some(FactValue::Scalar { value }),
                quality: ObservationQuality::Direct,
                confidence: 1.0,
                evidence: None,
            },
            timestamp,
        );
        assert!(matches!(
            disposition,
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        runtime.publish_cycle(timestamp);
    }
    let snapshot = runtime.snapshot();
    let gap = GapDetector::observe(&snapshot)
        .expect("suboptimal prospective EMA on smooth stream opens a bounded research gap");
    assert_eq!(gap, CoverageGap::LowPredictiveSupport);
    let job = ExpansionPlanner::propose(gap, &snapshot, timestamp).unwrap();
    assert_eq!(job.source_fact, FactId(80));
    assert_eq!(job.source_sequence, 80);
    assert_eq!(
        job.manifest
            .validate(|id| (id == DESC_PRESSURE).then_some(Unit::Fraction)),
        Ok(Unit::Boolean)
    );
    let mut worker = ExpansionWorker::default();
    assert_eq!(
        worker.submit(job, snapshot.identity, timestamp, true),
        ResearchSubmit::Started
    );
    let result = poll_result(&mut worker, snapshot.identity, timestamp);
    assert_eq!(result.terminal, ResearchTerminal::Completed);
    assert!(runtime.record_research_completion(result, timestamp));
    let researched = runtime.publish_cycle(timestamp);
    let query = researched.answer_at(UnderstandingQuery::KnowledgeGaps, timestamp);
    assert_eq!(query.research_insights.len(), 1);
    let result = &query.research_insights[0];
    assert_eq!(result.source_fact, FactId(80));
    assert_eq!(result.unit, Unit::Boolean);
    assert_eq!(result.quality, ObservationQuality::Derived);
    assert!(!result.admitted && !result.causal_verified);
    assert_eq!(researched.projection.promoted_interval_width, None);
    assert_eq!(researched.self_model.verified_benefit, None);
    runtime.revoke_source(SourceId(6));
    assert!(runtime
        .publish_cycle(timestamp)
        .research_insights
        .is_empty());
}

#[test]
fn r07_immutable_snapshot_expired_direct_cannot_spawn_research_job() {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(42),
        UnderstandingOrigin {
            installation_id: 902,
            schema_version: 1,
        },
    );
    let permit = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    let now = 1_000_000_000;
    let mut current = identity(42);
    current.world.revision = 5;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: current,
        now_host_ns: now,
        workload: WorkloadClass::Idle,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    assert_eq!(
        runtime.ingest(
            &permit,
            MachineFact {
                id: FactId(100),
                identity: current,
                entity: EntityId(1),
                entity_kind: EntityKind::Host,
                descriptor: DESC_PRESSURE,
                source: SourceId(6),
                source_generation: 1,
                sequence: 100,
                observed_host_ns: now,
                expires_host_ns: now + 1_000_000_000,
                value: Some(FactValue::Scalar { value: 0.6 }),
                quality: ObservationQuality::Direct,
                confidence: 1.0,
                evidence: None,
            },
            now
        ),
        IngestDisposition::Inserted
    );
    let old = runtime.publish_cycle(now);
    assert!(
        ExpansionPlanner::propose(CoverageGap::LowPredictiveSupport, &old, now + 500_000_000)
            .is_ok()
    );
    assert!(matches!(
        ExpansionPlanner::propose(CoverageGap::LowPredictiveSupport, &old, now + 2_000_000_000),
        Err(ExpansionError::UnauthorizedSource)
    ));
    assert!(matches!(
        ExpansionPlanner::propose(CoverageGap::LowPredictiveSupport, &old, now + 7_000_000_000),
        Err(ExpansionError::UnauthorizedSource)
    ));
    assert_eq!(old.query_claims.len(), 1); // historical Arc remains immutable
                                           // The fact was actually observed in workload A. Merely changing the
                                           // current world to B must not relabel the old live claim as B evidence.
    let job_a = ExpansionPlanner::propose(CoverageGap::LowPredictiveSupport, &old, now).unwrap();
    let mut changed = current;
    changed.world.revision += 1;
    changed.world.workload_id = 22;
    let at_b = now + 100_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: changed,
        now_host_ns: at_b,
        workload: WorkloadClass::Media,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: true,
    }));
    let snapshot_b = runtime.publish_cycle(at_b);
    assert!(matches!(
        ExpansionPlanner::propose(CoverageGap::LowPredictiveSupport, &snapshot_b, at_b),
        Err(ExpansionError::UnauthorizedSource)
    ));
    let forged_b_completion = ResearchCompletion {
        id: job_a.id,
        entity: job_a.entity,
        source_fact: job_a.source_fact,
        source_sequence: job_a.source_sequence,
        issued_ns: at_b,
        manifest: job_a.manifest,
        identity: changed,
        source: job_a.source,
        source_generation: job_a.source_generation,
        terminal: ResearchTerminal::Completed,
        result: Some(NumericSample {
            value: 1.0,
            unit: Unit::Boolean,
        }),
        elapsed_us: 1,
    };
    assert!(!runtime.record_research_completion(forged_b_completion, at_b));
}

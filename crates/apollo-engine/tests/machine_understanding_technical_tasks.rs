//! R64–R72: deterministic tests of the EXACT opaque Source5 worker event
//! adapter. These are controlled fixtures, NOT field-observed scans, user
//! tasks, independent machines, causal interventions or installed behavior.
use apollo_engine::engine::machine_understanding::*;
use apollo_engine::engine::world_state::WorldIdentity;

const START: u64 = 70_000_000_000;

fn identity(revision: u64) -> UnderstandingIdentity {
    UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: 501,
        revision,
        workload_id: 17,
        capability_revision: 3,
        session_revision: 2,
        ..WorldIdentity::default()
    })
}

fn origin() -> UnderstandingOrigin {
    UnderstandingOrigin {
        installation_id: 44,
        schema_version: 1,
    }
}

fn runtime() -> (MachineUnderstandingRuntime, ProducerPermit) {
    let mut runtime = MachineUnderstandingRuntime::new(identity(1), origin());
    let permit = runtime
        .authorize_source(SourceId(5), 1, 1, &[DESC_LAUNCHD_RUNNING], true)
        .unwrap();
    (runtime, permit)
}

fn begin(runtime: &mut MachineUnderstandingRuntime, step: u64) -> u64 {
    let now = START + step * 1_000_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(step + 1),
        now_host_ns: now,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(20.0),
        optional_work_allowed: true,
    }));
    now
}

#[test]
fn r64_r69_real_worker_shaped_terminal_frozen_training_then_heldout_without_source5_direct() {
    let (mut runtime, permit) = runtime();
    for step in 1..=16_u64 {
        let now = begin(&mut runtime, step);
        assert!(runtime.begin_technical_scan(
            &permit,
            identity(step + 1),
            step,
            now - 100_000_000,
            now,
        ));
        // A bounded read-only scan can succeed without any running service
        // rows; this is NOT a Source5 verified inventory claim.
        assert!(runtime.finish_technical_scan(
            &permit,
            identity(step + 1),
            step,
            now + 40_000_000,
            now + 50_000_000,
            false,
        ));
        let published = runtime.publish_cycle(now + 50_000_000);
        assert_eq!(
            published.coverage.get(&SourceId(5)),
            Some(&SourceStatus::ProducerSilent)
        );
        let tech = published.technical_task_evidence;
        assert_eq!(tech.actual_worker_begins, step as u16);
        assert_eq!(tech.real_succeeded, step as u16);
        assert_eq!(tech.censored, 0);
        if step <= 8 {
            assert_eq!(tech.heldout_prequential_scored, 0);
        }
        assert!(!tech.independent_human_tasks_verified && !tech.causal_no_action_verified);
        assert!(!tech.net_benefit_verified && !tech.core_authority);
        assert_eq!(
            published
                .evolutionary_readiness
                .verified_independent_task_attempts,
            0
        );
        assert_eq!(
            published.evolutionary_readiness.causal_intervention_pairs,
            0
        );
        assert_eq!(published.self_model.verified_benefit, None);
        assert_eq!(published.projection.promoted_interval_width, None);
    }
    let evidence = runtime.snapshot().technical_task_evidence;
    assert_eq!(evidence.heldout_prequential_scored, 8);
    assert!(evidence.heldout_model_mae_ms.is_some());
    assert!(evidence.heldout_persistence_mae_ms.is_some());
    let now = begin(&mut runtime, 17);
    assert!(!runtime.begin_technical_scan(&permit, identity(18), 17, now - 100, now));
}

#[test]
fn r65_r68_prior_terminal_precedes_owner_issue_not_a_prospective_score_and_failures_stay() {
    let (mut runtime, permit) = runtime();
    for step in 1..=9_u64 {
        let now = begin(&mut runtime, step);
        assert!(runtime.begin_technical_scan(
            &permit,
            identity(step + 1),
            step,
            now - 200_000_000,
            now,
        ));
        // Terminal already occurred when owner learned about Begin on this
        // tick. Keep the authentic descriptive outcome, NEVER score it as a
        // preissued prediction. The 9th deliberately failed scan is negative.
        assert!(runtime.finish_technical_scan(
            &permit,
            identity(step + 1),
            step,
            now - 100_000_000,
            now,
            step == 9,
        ));
        runtime.publish_cycle(now);
    }
    let ev = runtime.snapshot().technical_task_evidence;
    assert_eq!(ev.actual_worker_begins, 9);
    assert_eq!(ev.real_succeeded, 8);
    assert_eq!(ev.real_failed, 1);
    assert_eq!(ev.heldout_prequential_scored, 0);
    assert!(!ev.core_authority);
}

#[test]
fn r66_r67_r70_revocation_same_generation_old_arc_and_context_never_reuse_old_task() {
    let (mut runtime, old) = runtime();
    let now = begin(&mut runtime, 1);
    assert!(runtime.begin_technical_scan(&old, identity(2), 1, now - 100, now));
    let new = runtime
        .authorize_source(SourceId(5), 1, 1, &[DESC_LAUNCHD_RUNNING], true)
        .unwrap();
    let retired = runtime.publish_owner_only(now + 1, now);
    assert_eq!(retired.technical_task_evidence.actual_worker_begins, 0);
    assert_eq!(retired.technical_task_evidence.restored_historical_only, 1);
    assert!(!runtime.finish_technical_scan(&old, identity(2), 1, now + 2, now + 3, false));
    assert!(!runtime.begin_technical_scan(&old, identity(2), 2, now + 2, now + 3));
    assert!(runtime.begin_technical_scan(&new, identity(2), 2, now + 2, now + 3));
    assert!(!runtime.finish_technical_scan(&new, identity(2), 3, now + 4, now + 5, false));
    let mut different = identity(3);
    different.world.workload_id = 99;
    assert!(!runtime.finish_technical_scan(&new, different, 2, now + 4, now + 5, false));
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: different,
        now_host_ns: now + 6,
        workload: WorkloadClass::Media,
        cycle_p95_ms: Some(22.0),
        optional_work_allowed: true,
    }));
    assert!(!runtime.finish_technical_scan(&new, identity(2), 2, now + 7, now + 8, false));
    assert_eq!(
        runtime
            .publish_cycle(now + 8)
            .technical_task_evidence
            .actual_worker_begins,
        0
    );
}

#[test]
fn r71_checkpoint_retains_only_censored_terminal_descriptions_no_live_source() {
    let (mut runtime, permit) = runtime();
    let now = begin(&mut runtime, 1);
    assert!(runtime.begin_technical_scan(&permit, identity(2), 1, now - 100, now));
    let checkpoint = MachineUnderstandingCheckpoint::capture(&runtime);
    assert_eq!(checkpoint.technical_tasks.len(), 1);
    assert_eq!(
        checkpoint.technical_tasks[0].terminal,
        TechnicalTaskTerminalKind::Censored
    );
    assert!(checkpoint.technical_tasks[0].valid_historical());
    let mut later = identity(1);
    later.world.daemon_epoch = 502;
    let mut restored = MachineUnderstandingRuntime::new(later, origin());
    checkpoint.clone().restore_into(&mut restored).unwrap();
    let snapshot = restored.snapshot();
    assert_eq!(snapshot.technical_task_evidence.actual_worker_begins, 0);
    assert_eq!(
        snapshot
            .evolutionary_readiness
            .verified_independent_task_attempts,
        0
    );
    let new = restored
        .authorize_source(SourceId(5), 1, 1, &[DESC_LAUNCHD_RUNNING], true)
        .unwrap();
    assert!(restored.begin_cycle(UnderstandingCycleInput {
        identity: later,
        now_host_ns: now + 1_000_000_000,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    }));
    assert!(!restored.finish_technical_scan(
        &new,
        later,
        1,
        now + 1_000_000_001,
        now + 1_000_000_002,
        false
    ));
    let new_snapshot = restored.publish_cycle(now + 1_000_000_000);
    assert_eq!(
        new_snapshot
            .technical_task_evidence
            .restored_historical_only,
        1
    );
    assert_eq!(
        new_snapshot
            .technical_task_evidence
            .heldout_prequential_scored,
        0
    );
    let mut corrupt = checkpoint;
    let mut duplicate = corrupt.clone();
    duplicate
        .technical_tasks
        .push(duplicate.technical_tasks[0].clone());
    assert!(duplicate
        .restore_into(&mut MachineUnderstandingRuntime::new(later, origin()))
        .is_err());
    corrupt.technical_tasks[0].terminal = TechnicalTaskTerminalKind::Succeeded;
    assert!(corrupt
        .restore_into(&mut MachineUnderstandingRuntime::new(later, origin()))
        .is_err());
}

#[test]
fn r71_same_generation_new_arc_preserves_distinct_historical_clocks_without_model_resume() {
    let (mut runtime, old) = runtime();
    let now = begin(&mut runtime, 1);
    assert!(runtime.begin_technical_scan(&old, identity(2), 1, now - 50_000, now));
    assert!(runtime.finish_technical_scan(&old, identity(2), 1, now + 50_000, now + 60_000, false));
    let new = runtime
        .authorize_source(SourceId(5), 1, 1, &[DESC_LAUNCHD_RUNNING], true)
        .unwrap();
    let next = begin(&mut runtime, 2);
    assert!(runtime.begin_technical_scan(&new, identity(3), 1, next - 50_000, next));
    assert!(runtime.finish_technical_scan(
        &new,
        identity(3),
        1,
        next + 80_000,
        next + 90_000,
        false
    ));
    let checkpoint = MachineUnderstandingCheckpoint::capture(&runtime);
    assert_eq!(checkpoint.technical_tasks.len(), 2);
    assert_ne!(
        checkpoint.technical_tasks[0].worker_began_ns,
        checkpoint.technical_tasks[1].worker_began_ns
    );
    let mut cold = identity(1);
    cold.world.daemon_epoch = 601;
    assert!(checkpoint
        .clone()
        .restore_into(&mut MachineUnderstandingRuntime::new(cold, origin()))
        .is_ok());
    let mut forged = checkpoint;
    forged.technical_tasks[0].worker_elapsed_ms = Some(0.0);
    assert!(forged
        .restore_into(&mut MachineUnderstandingRuntime::new(cold, origin()))
        .is_err());
}

#[test]
fn r73_missing_failed_worker_sequence_cannot_be_replaced_by_later_heldout_successes() {
    let (mut runtime, permit) = runtime();
    for sequence in 1..=8_u64 {
        let now = begin(&mut runtime, sequence);
        assert!(runtime.begin_technical_scan(
            &permit,
            identity(sequence + 1),
            sequence,
            now - 80_000_000,
            now
        ));
        assert!(runtime.finish_technical_scan(
            &permit,
            identity(sequence + 1),
            sequence,
            now + 40_000_000,
            now + 60_000_000,
            false
        ));
        runtime.publish_cycle(now + 60_000_000);
    }
    // Real worker sequence 9 may have FAILED but both transport events were
    // lost. Without the original receipt, NO fabricated terminal is emitted;
    // accepted worker 10 must not reoccupy the ninth reserved position.
    let after_missing = begin(&mut runtime, 10);
    assert!(!runtime.begin_technical_scan(
        &permit,
        identity(11),
        10,
        after_missing - 80_000_000,
        after_missing
    ));
    let snapshot = runtime.publish_cycle(after_missing);
    assert_eq!(snapshot.technical_task_evidence.actual_worker_begins, 8);
    assert_eq!(
        snapshot.technical_task_evidence.event_delivery_loss_count,
        1
    );
    assert!(!snapshot.technical_task_evidence.complete_event_stream);
    assert_eq!(
        snapshot.technical_task_evidence.heldout_prequential_scored,
        0
    );
    assert!(snapshot
        .technical_task_evidence
        .heldout_model_mae_ms
        .is_none());
    assert!(snapshot
        .technical_task_evidence
        .heldout_persistence_mae_ms
        .is_none());
    for seq in 11..=17_u64 {
        let now = begin(&mut runtime, seq);
        assert!(!runtime.begin_technical_scan(
            &permit,
            identity(seq + 1),
            seq,
            now - 80_000_000,
            now
        ));
        runtime.publish_cycle(now);
    }
    let still = runtime.snapshot().technical_task_evidence;
    assert_eq!(still.actual_worker_begins, 8);
    assert_eq!(still.heldout_prequential_scored, 0);
    assert!(still.event_delivery_loss_count > 0);
    assert!(!still.core_authority && !still.causal_no_action_verified);
}

#[test]
fn r74_explicit_queue_loss_censors_pending_and_blocks_model_until_new_source_arc() {
    let (mut runtime, old_permit) = runtime();
    let now = begin(&mut runtime, 1);
    assert!(runtime.begin_technical_scan(&old_permit, identity(2), 1, now - 100_000, now));
    runtime.report_technical_event_delivery_loss(2);
    let published = runtime.publish_cycle(now + 1);
    assert_eq!(published.technical_task_evidence.censored, 1);
    assert_eq!(published.technical_task_evidence.pending, 0);
    assert_eq!(
        published.technical_task_evidence.event_delivery_loss_count,
        2
    );
    assert!(!published.technical_task_evidence.complete_event_stream);
    assert!(!runtime.finish_technical_scan(&old_permit, identity(2), 1, now + 2, now + 3, false));
    assert!(!runtime.begin_technical_scan(&old_permit, identity(2), 2, now + 3, now + 4));
    // A different Arc with the same numeric source/generation cannot revive
    // the old scoring model, but may begin a new, separately scoped cohort.
    let fresh_permit = runtime
        .authorize_source(SourceId(5), 1, 1, &[DESC_LAUNCHD_RUNNING], true)
        .unwrap();
    let next = begin(&mut runtime, 2);
    assert!(!runtime.begin_technical_scan(&old_permit, identity(3), 2, next - 100_000, next));
    assert!(runtime.begin_technical_scan(&fresh_permit, identity(3), 2, next - 100_000, next));
    assert!(runtime.finish_technical_scan(
        &fresh_permit,
        identity(3),
        2,
        next + 40_000,
        next + 50_000,
        false
    ));
    let new = runtime.publish_cycle(next + 50_000).technical_task_evidence;
    assert_eq!(new.actual_worker_begins, 1);
    assert_eq!(new.event_delivery_loss_count, 0);
    assert!(new.complete_event_stream);
    assert_eq!(new.heldout_prequential_scored, 0);
    assert!(new.restored_historical_only >= 1);
}

#[test]
fn r75_same_arc_workload_and_optional_reset_cannot_launder_lost_transport_evidence() {
    let (mut runtime, permit) = runtime();
    for sequence in 1..=8_u64 {
        let now = begin(&mut runtime, sequence);
        assert!(runtime.begin_technical_scan(
            &permit,
            identity(sequence + 1),
            sequence,
            now - 80_000_000,
            now
        ));
        assert!(runtime.finish_technical_scan(
            &permit,
            identity(sequence + 1),
            sequence,
            now + 40_000_000,
            now + 60_000_000,
            false
        ));
        runtime.publish_cycle(now + 60_000_000);
    }
    runtime.report_technical_event_delivery_loss(1);
    let mut changed = identity(10);
    changed.world.workload_id = 23;
    let next_time = START + 9_000_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: changed,
        now_host_ns: next_time,
        workload: WorkloadClass::Media,
        cycle_p95_ms: Some(20.0),
        optional_work_allowed: false,
    }));
    let suspended = runtime.publish_cycle(next_time).technical_task_evidence;
    assert_eq!(suspended.event_delivery_loss_count, 1);
    assert!(!suspended.complete_event_stream);
    changed.world.revision += 1;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: changed,
        now_host_ns: next_time + 1_000_000_000,
        workload: WorkloadClass::Media,
        cycle_p95_ms: Some(20.0),
        optional_work_allowed: true,
    }));
    for worker_seq in 10..=25_u64 {
        // The same Source5 Arc still owns the scanner, so merely turning
        // optional work back on never repairs prior missing events.
        assert!(!runtime.begin_technical_scan(
            &permit,
            changed,
            worker_seq,
            next_time + worker_seq * 100_000,
            next_time + worker_seq * 100_000 + 10,
        ));
    }
    let after = runtime
        .publish_cycle(next_time + 1_000_000_001)
        .technical_task_evidence;
    assert_eq!(after.event_delivery_loss_count, 1);
    assert!(!after.complete_event_stream);
    assert_eq!(after.heldout_prequential_scored, 0);
    assert_eq!(after.heldout_model_mae_ms, None);
    assert!(!after.core_authority && !after.causal_no_action_verified);
}

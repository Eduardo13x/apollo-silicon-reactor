use apollo_engine::engine::{
    experience_dynamics::*,
    installation_identity::InstallationId,
    perceptual_experience::ExperienceGranularity,
    telemetry_medallion::{HardwareRegime, TelemetryMedallion},
    world_model::WorldModel,
    world_state::WorldIdentity,
};

fn world() -> WorldIdentity {
    WorldIdentity {
        daemon_epoch: 4,
        revision: 5,
        capability_revision: 3,
        session_revision: 2,
        ..Default::default()
    }
}

fn trace(sequence: u64) -> ExperienceTrace {
    let started = sequence * 1_000_000_000;
    ExperienceTrace {
        schema_version: 1,
        identity: world(),
        context: ExperienceContextKey {
            foreground: 5,
            workload: 0,
            source: [8; 16],
            surface: Some([7; 16]),
            activity: Some([6; 16]),
            mode: 1,
            granularity: ExperienceGranularity::Individual,
            hardware: [4, 4, 16],
            source_version: 1,
            policy_version: 1,
            pressure_band: 1,
            thermal_band: 1,
        },
        source_epoch: 9,
        sequence,
        episode_id: [sequence as u8; 16],
        clock_domain: [3; 16],
        source: ExperienceTraceSource::NativeCooperative,
        clock: ExperienceClock::HostMonotonic { error_ns: 500_000 },
        started_ns: started,
        finished_ns: started + 100_000_000,
        received_at_host_ns: started + 101_000_000,
        quality: 0.9,
        stages: vec![
            ExperienceStage {
                id: 1,
                parent: None,
                parent_link: ExperienceParentLink::ExplicitTrace,
                kind: ExperienceStageKind::SchedulerWait,
                evidence: ExperienceStageEvidence::Direct,
                started_ns: Some(started),
                finished_ns: Some(started + 60_000_000),
            },
            ExperienceStage {
                id: 2,
                parent: Some(1),
                parent_link: ExperienceParentLink::ExplicitTrace,
                kind: ExperienceStageKind::CpuWork,
                evidence: ExperienceStageEvidence::Direct,
                started_ns: Some(started + 40_000_000),
                finished_ns: Some(started + 80_000_000),
            },
            ExperienceStage {
                id: 3,
                parent: Some(2),
                parent_link: ExperienceParentLink::Hypothesis,
                kind: ExperienceStageKind::Gpu,
                evidence: ExperienceStageEvidence::Hypothetical,
                started_ns: None,
                finished_ns: None,
            },
        ],
    }
}

#[test]
fn stages_keep_their_completion_time_and_expired_stages_do_not_refresh() {
    let mut owner = TelemetryMedallion::new(InstallationId(5));
    owner.bind_live_hardware(HardwareRegime {
        p_core_count: 4,
        e_core_count: 4,
        ram_gib: 16,
    });
    let sample = trace(1);
    owner.observe_experience_trace(&sample, world()).unwrap();
    let snapshot = owner.metrics().experience_snapshot.unwrap();
    let scheduler_id = ExperienceStageKind::SchedulerWait
        .signal_id(ExperiencePrecision::Direct)
        .unwrap();
    let scheduler = snapshot
        .signals
        .iter()
        .flatten()
        .find(|s| s.id == scheduler_id)
        .unwrap();
    assert_eq!(
        scheduler.observed_at_ns,
        sample.stages[0].finished_ns.unwrap()
    );

    let mut long = trace(2);
    long.started_ns = 2_000_000_000;
    long.finished_ns = 92_000_000_000;
    long.received_at_host_ns = 92_001_000_000;
    long.stages.truncate(2);
    long.stages[0].started_ns = Some(2_000_000_000);
    long.stages[0].finished_ns = Some(2_010_000_000);
    long.stages[1].started_ns = Some(91_000_000_000);
    long.stages[1].finished_ns = Some(92_000_000_000);
    owner.observe_experience_trace(&long, world()).unwrap();
    let snapshot = owner.metrics().experience_snapshot.unwrap();
    assert!(snapshot
        .signals
        .iter()
        .flatten()
        .all(|s| s.id != scheduler_id));
    assert_eq!(snapshot.signals.iter().flatten().count(), 1);
}

#[test]
fn a_sparse_spike_is_evaluated_before_it_updates_normality() {
    let mut owner = TelemetryMedallion::new(InstallationId(5));
    owner.bind_live_hardware(HardwareRegime {
        p_core_count: 4,
        e_core_count: 4,
        ram_gib: 16,
    });
    for sequence in 1..=9 {
        let mut sample = trace(sequence);
        sample.finished_ns = sequence * 10_000_000_000;
        sample.started_ns = sample.finished_ns
            - if sequence == 9 {
                1_000_000_000
            } else {
                10_000_000
            };
        sample.received_at_host_ns = sample.finished_ns + 1_000_000;
        sample.quality = 1.0;
        sample.clock = ExperienceClock::HostMonotonic { error_ns: 0 };
        sample.stages = vec![ExperienceStage {
            id: 1,
            parent: None,
            parent_link: ExperienceParentLink::ExplicitTrace,
            kind: ExperienceStageKind::CpuWork,
            evidence: ExperienceStageEvidence::Direct,
            started_ns: Some(sample.started_ns),
            finished_ns: Some(sample.finished_ns),
        }];
        owner.observe_experience_trace(&sample, world()).unwrap();
    }
    let mut model = WorldModel::default();
    model.attach_context(owner.trusted_view());
    let hint = model
        .experience_hypothesis(world(), 90_001_000_000)
        .expect("100x measured regression must remain visible");
    assert_eq!(hint.normal_ms, 10.0);
    assert_eq!(hint.measured_ms, 1000.0);
    assert!(hint.excess_ms > hint.uncertainty_ms);
    assert_eq!(owner.metrics().gold_total, 0);
    assert_eq!(owner.metrics().actuator_issued_total, 0);
}

#[test]
fn integrity_review_long_individual_stages_are_not_averaging_windows() {
    let mut owner = TelemetryMedallion::new(InstallationId(5));
    owner.bind_live_hardware(HardwareRegime {
        p_core_count: 4,
        e_core_count: 4,
        ram_gib: 16,
    });
    for sequence in 1..=9 {
        let mut sample = trace(sequence);
        sample.finished_ns = sequence * 10_000_000_000;
        sample.started_ns = sample.finished_ns
            - if sequence == 9 {
                6_000_000_000
            } else {
                10_000_000
            };
        sample.received_at_host_ns = sample.finished_ns + 1_000_000;
        sample.quality = 1.0;
        sample.clock = ExperienceClock::HostMonotonic { error_ns: 0 };
        sample.stages = vec![ExperienceStage {
            id: 1,
            parent: None,
            parent_link: ExperienceParentLink::ExplicitTrace,
            kind: ExperienceStageKind::CpuWork,
            evidence: ExperienceStageEvidence::Direct,
            started_ns: Some(sample.started_ns),
            finished_ns: Some(sample.finished_ns),
        }];
        owner.observe_experience_trace(&sample, world()).unwrap();
    }
    let mut model = WorldModel::default();
    model.attach_context(owner.trusted_view());
    let hint = model
        .experience_hypothesis(world(), 90_001_000_000)
        .expect("a six-second individual delay remains detectable");
    assert_eq!(hint.normal_ms, 10.0);
    assert_eq!(hint.measured_ms, 6000.0);
    assert_eq!(hint.support, 8);
}

#[test]
fn overlapping_measured_intervals_use_union_and_hypotheses_stay_distinct() {
    let chain = trace(1).interpret().unwrap();
    assert_eq!(chain.summary.total_duration_ns, 100_000_000);
    assert_eq!(chain.summary.measured_union_ns, 80_000_000);
    assert_eq!(chain.summary.stages_measured, 2);
    assert_eq!(chain.summary.stages_hypothesized, 1);
    assert_eq!(chain.summary.explicit_links, 1);
    assert_eq!(chain.summary.hypothetical_links, 1);
    assert_eq!(
        chain.summary.longest_measured_kind,
        Some(ExperienceStageKind::SchedulerWait)
    );
    assert_eq!(chain.to_frame().unwrap().values.len(), 2);
    let mut nested = trace(2);
    nested.stages[1].started_ns = Some(nested.started_ns + 10_000_000);
    nested.stages[1].finished_ns = Some(nested.started_ns + 40_000_000);
    assert_eq!(
        nested.interpret().unwrap().summary.measured_union_ns,
        60_000_000
    );
}

#[test]
fn zero_missing_cycle_future_hypothetical_and_passive_sources_fail_closed() {
    let mut invalid = trace(1);
    invalid.episode_id = [0; 16];
    assert_eq!(
        invalid.interpret().unwrap_err(),
        ExperienceError::InvalidTrace
    );
    let mut invalid = trace(1);
    invalid.stages[1].parent = Some(12);
    assert_eq!(
        invalid.interpret().unwrap_err(),
        ExperienceError::InvalidTrace
    );
    let mut invalid = trace(1);
    invalid.stages[0].parent = Some(2);
    assert_eq!(
        invalid.interpret().unwrap_err(),
        ExperienceError::InvalidTrace
    );
    let mut invalid = trace(1);
    invalid.stages[1].id = 1;
    assert_eq!(
        invalid.interpret().unwrap_err(),
        ExperienceError::InvalidTrace
    );
    let mut invalid = trace(1);
    invalid.stages[2].started_ns = Some(invalid.started_ns);
    assert_eq!(
        invalid.interpret().unwrap_err(),
        ExperienceError::InvalidTrace
    );
    let mut invalid = trace(1);
    invalid.stages = vec![invalid.stages[0]; MAX_CHAIN_STAGES + 1];
    assert_eq!(
        invalid.interpret().unwrap_err(),
        ExperienceError::InvalidTrace
    );
    let mut invalid = trace(1);
    invalid.source = ExperienceTraceSource::PassiveObserver;
    assert_eq!(
        invalid.interpret().unwrap_err(),
        ExperienceError::InvalidTrace
    );
    let mut invalid = trace(1);
    invalid.schema_version = 2;
    assert_eq!(
        invalid.interpret().unwrap_err(),
        ExperienceError::UnsupportedSchema
    );
}

#[test]
fn clock_mapping_errors_and_staleness_never_become_evidence() {
    let mut source_local = trace(1);
    source_local.clock = ExperienceClock::ProducerLocal;
    source_local.received_at_host_ns = 200;
    let chain = source_local.interpret().unwrap();
    assert!(!chain.summary.aligned_to_host);
    assert!(chain.to_frame().is_none());
    let mut skew = trace(1);
    skew.clock = ExperienceClock::HostMonotonic {
        error_ns: 6_000_000,
    };
    assert_eq!(
        skew.interpret().unwrap_err(),
        ExperienceError::ClockMismatch
    );
    let mut delayed = trace(1);
    delayed.received_at_host_ns += MAX_CHAIN_AGE_NS + 1;
    assert_eq!(
        delayed.interpret().unwrap_err(),
        ExperienceError::ClockMismatch
    );
    let mut calibrated = trace(1);
    calibrated.clock = ExperienceClock::Calibrated {
        host_offset_ns: 20_000_000_000,
        error_ns: 1_000,
        calibrated_at_host_ns: calibrated.finished_ns + 20_000_000_000,
    };
    calibrated.received_at_host_ns += 20_000_000_000;
    assert!(
        calibrated
            .clone()
            .interpret()
            .unwrap()
            .summary
            .aligned_to_host
    );
    calibrated.clock = ExperienceClock::Calibrated {
        host_offset_ns: i64::MIN,
        error_ns: 1_000,
        calibrated_at_host_ns: 1,
    };
    assert_eq!(
        calibrated.interpret().unwrap_err(),
        ExperienceError::ClockMismatch
    );
    let mut future = trace(1);
    future.clock = ExperienceClock::Calibrated {
        host_offset_ns: 0,
        error_ns: 1_000,
        calibrated_at_host_ns: future.received_at_host_ns + 1,
    };
    assert_eq!(
        future.interpret().unwrap_err(),
        ExperienceError::ClockMismatch
    );
}

#[test]
fn medallion_owns_measured_stage_memory_and_world_model_receives_only_fresh_context() {
    let mut owner = TelemetryMedallion::new(InstallationId(21));
    owner.bind_live_hardware(HardwareRegime {
        p_core_count: 4,
        e_core_count: 4,
        ram_gib: 16,
    });
    for i in 1..=8 {
        let observation = trace(i);
        let result = owner
            .observe_experience_trace(&observation, world())
            .unwrap();
        assert_eq!(result.longest_measured_ns, Some(60_000_000));
    }
    let status = owner.metrics().experience_dynamics;
    assert_eq!(status.traces, 8);
    assert_eq!(status.trace_streams, 1);
    assert_eq!(status.descriptors, 3);
    assert_eq!(status.cells, 2);
    let mut model = WorldModel::default();
    model.attach_context(owner.trusted_view());
    let snapshot = model.experience_snapshot(world(), 8_101_000_000).unwrap();
    let observed: Vec<_> = snapshot.signals.iter().flatten().collect();
    assert_eq!(observed.len(), 2);
    assert!(observed
        .iter()
        .all(|s| s.precision == ExperiencePrecision::Direct));
    assert!(observed.iter().all(|s| s.scales[1].unwrap().supported));
    assert_eq!(owner.metrics().gold_total, 0);
    assert_eq!(owner.metrics().actuator_issued_total, 0);
    owner.invalidate_experience();
    model.attach_context(owner.trusted_view());
    assert!(model.experience_snapshot(world(), 8_101_000_000).is_none());
    assert!(owner.metrics().experience_dynamics.latest_chain.is_none());
}

#[test]
fn local_inprocess_stage_worldmodel_core_noaction_e2e() {
    use apollo_engine::engine::{
        capability_graph::CapabilityGraph,
        rsi::GenerationId,
        unified_cognitive_state::{ExperienceProjection, UnifiedState, UnifiedStateInputs},
        world_state::{FeatureStore, WorldStateSnapshot},
    };
    // Deterministic simulated cooperative stage times, NOT real third-party
    // app latency or a scheduler trace. Only exercises the exact production
    // medallion -> WorldModel -> UnifiedState -> advisory trust boundary.
    let mut owner = TelemetryMedallion::new(InstallationId(21));
    owner.bind_live_hardware(HardwareRegime {
        p_core_count: 4,
        e_core_count: 4,
        ram_gib: 16,
    });
    for sequence in 1..=8 {
        owner
            .observe_experience_trace(&trace(sequence), world())
            .unwrap();
    }
    let mut spike = trace(9);
    spike.finished_ns = spike.started_ns + 240_000_000;
    spike.received_at_host_ns = spike.started_ns + 241_000_000;
    spike.stages[0].finished_ns = Some(spike.started_ns + 210_000_000);
    spike.stages[1].finished_ns = Some(spike.started_ns + 220_000_000);
    owner.observe_experience_trace(&spike, world()).unwrap();
    assert_eq!(owner.metrics().gold_total, 0);
    assert_eq!(owner.metrics().actuator_issued_total, 0);

    let mut model = WorldModel::default();
    model.attach_context(owner.trusted_view());
    let now_ns = spike.received_at_host_ns;
    let snapshot = model.experience_snapshot(world(), now_ns).unwrap();
    let readiness = ExperienceReadinessStatus::observe(Some(&snapshot), world(), now_ns);
    assert_eq!(readiness.reason, ExperienceReadinessReason::DirectAnomaly);
    assert_eq!(readiness.direct_stage_candidates, 2);
    assert_eq!(readiness.supported_direct_stages, 2);
    let world_hint = model.experience_hypothesis(world(), now_ns).unwrap();
    assert_eq!(
        world_hint.suspected_stage,
        ExperienceStageKind::SchedulerWait
    );
    assert!(world_hint.excess_ms > world_hint.uncertainty_ms);

    let state_snapshot =
        WorldStateSnapshot::new(world(), 0, FeatureStore::try_new(1, vec![0.2]).unwrap()).unwrap();
    let graph = CapabilityGraph::try_new(3, "in-process-test", vec![]).unwrap();
    let core = UnifiedState::encode(
        &state_snapshot,
        &graph,
        UnifiedStateInputs {
            generation: GenerationId(1),
            experience: Some(ExperienceProjection { snapshot, now_ns }),
            ..Default::default()
        },
    )
    .unwrap();
    let hint = core.experience_hypothesis(world(), now_ns).unwrap();
    assert_eq!(hint, world_hint);
    let estimate = estimate_experience_preparation(
        Some(hint),
        None,
        ExperiencePreparationCosts::default(),
        world(),
        hint.context,
        now_ns,
        10.0,
    );
    assert_eq!(estimate.mode, ExperiencePreparationMode::NoAction);
    assert_eq!(estimate.reason, ExperiencePreparationReason::UnknownBenefit);
    assert!(!estimate.permits_actuation);
    let advisory = ExperienceAdvisoryStatus::from_advice(hint, estimate);
    assert_eq!(advisory.verified_net_ms, None);
    assert!(!advisory.permits_actuation);

    assert_eq!(
        owner.observe_experience_trace(&spike, world()),
        Err(ExperienceError::Replay)
    );
    owner.invalidate_experience();
    model.attach_context(owner.trusted_view());
    assert!(model.experience_snapshot(world(), now_ns).is_none());
    assert_eq!(
        ExperienceReadinessStatus::observe(
            model.experience_snapshot(world(), now_ns).as_ref(),
            world(),
            now_ns
        )
        .reason,
        ExperienceReadinessReason::NoFreshCohort
    );
    let mut stopped = world();
    stopped.kill_switch = true;
    assert!(core.experience_hypothesis(stopped, now_ns).is_none());
    assert_eq!(owner.metrics().gold_total, 0);
    assert_eq!(owner.metrics().actuator_issued_total, 0);
}

#[test]
fn actual_host_clock_worker_elapsed_remains_a_local_test_and_not_app_ux_authority() {
    // Unlike the deterministic simulation, these timestamps are sampled from
    // the same host clock as the daemon. The only measured work is this test's
    // own bounded calculation, not macOS scheduler wait or app usability.
    let mut owner = TelemetryMedallion::new(InstallationId(21));
    owner.bind_live_hardware(HardwareRegime {
        p_core_count: 4,
        e_core_count: 4,
        ram_gib: 16,
    });
    let start = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
    let sum = (0..10_000u64).fold(0u64, |x, y| std::hint::black_box(x.wrapping_add(y)));
    std::hint::black_box(sum);
    let end = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
    assert!(
        end > start,
        "real host clock must advance for measured work"
    );
    let mut measured = trace(1);
    measured.context.source = [10; 16];
    measured.context.surface = None;
    measured.context.activity = None;
    measured.started_ns = start;
    measured.finished_ns = end;
    measured.received_at_host_ns =
        apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
    measured.stages = vec![ExperienceStage {
        id: 1,
        parent: None,
        parent_link: ExperienceParentLink::ExplicitTrace,
        kind: ExperienceStageKind::WorkerElapsed,
        evidence: ExperienceStageEvidence::Direct,
        started_ns: Some(start),
        finished_ns: Some(end),
    }];
    owner.observe_experience_trace(&measured, world()).unwrap();
    let mut model = WorldModel::default();
    model.attach_context(owner.trusted_view());
    let snapshot = model
        .experience_snapshot(world(), measured.received_at_host_ns)
        .unwrap();
    let result =
        ExperienceReadinessStatus::observe(Some(&snapshot), world(), measured.received_at_host_ns);
    assert_eq!(result.reason, ExperienceReadinessReason::DirectUnsupported);
    assert_eq!(result.direct_stage_candidates, 1);
    assert_eq!(result.supported_direct_stages, 0);
    assert!(model
        .experience_hypothesis(world(), measured.received_at_host_ns)
        .is_none());
    assert_eq!(owner.metrics().gold_total, 0);
    assert_eq!(owner.metrics().actuator_issued_total, 0);
}

#[test]
fn duplicate_episodes_sources_pressure_regimes_and_lifecycle_are_separated() {
    let mut memory = ExperienceDynamics::new(InstallationId(5));
    let original = trace(1);
    memory.observe_chain(&original, world()).unwrap();
    assert_eq!(
        memory.observe_chain(&original, world()),
        Err(ExperienceError::Replay)
    );
    let mut replay = trace(2);
    replay.episode_id = original.episode_id;
    assert_eq!(
        memory.observe_chain(&replay, world()),
        Err(ExperienceError::Replay)
    );
    // Nonconsecutive replay with a new sequence must not re-credit episode A.
    memory.observe_chain(&trace(2), world()).unwrap();
    let mut old_episode_replayed = trace(3);
    old_episode_replayed.episode_id = original.episode_id;
    assert_eq!(
        memory.observe_chain(&old_episode_replayed, world()),
        Err(ExperienceError::Replay)
    );
    let mut pressure_changed = trace(3);
    pressure_changed.context.pressure_band = 3;
    memory.observe_chain(&pressure_changed, world()).unwrap();
    assert_eq!(memory.status().cohorts, 2);
    assert_eq!(memory.status().trace_replayed, 3);
    let mut wrong = trace(4);
    wrong.identity.daemon_epoch += 1;
    assert_eq!(
        memory.observe_chain(&wrong, world()),
        Err(ExperienceError::Identity)
    );
    let mut paused = world();
    paused.kill_switch = true;
    assert_eq!(
        memory.observe_chain(&trace(5), paused),
        Err(ExperienceError::Identity)
    );
    memory.invalidate_live();
    assert_eq!(memory.status().trace_streams, 0);
    assert!(memory.status().latest_chain.is_none());
}

#[test]
fn new_authority_scope_accepts_restarted_sequence_without_reusing_old_support() {
    let mut memory = ExperienceDynamics::new(InstallationId(5));
    for n in 1..=10 {
        memory.observe_chain(&trace(n), world()).unwrap();
    }
    let mut resumed = trace(1);
    resumed.started_ns = 11_000_000_000;
    resumed.finished_ns = resumed.started_ns + 100_000_000;
    resumed.received_at_host_ns = resumed.finished_ns + 1_000_000;
    for stage in &mut resumed.stages {
        stage.started_ns = stage.started_ns.map(|t| t + 10_000_000_000);
        stage.finished_ns = stage.finished_ns.map(|t| t + 10_000_000_000);
    }
    resumed.identity.session_revision += 1;
    let after_wake = resumed.identity;
    memory.observe_chain(&resumed, after_wake).unwrap();
    assert_eq!(memory.status().scope_resets, 1);
    assert_eq!(memory.status().trace_streams, 1);
    assert_eq!(
        memory.snapshot(world(), resumed.context, resumed.received_at_host_ns),
        None
    );
    let live = memory
        .snapshot(after_wake, resumed.context, resumed.received_at_host_ns)
        .unwrap();
    assert_eq!(
        live.signals.iter().flatten().next().unwrap().scales[1]
            .unwrap()
            .live_samples,
        1
    );
}

#[test]
fn rejected_new_scope_does_not_erase_live_support_from_valid_previous_scope() {
    let mut memory = ExperienceDynamics::new(InstallationId(5));
    for n in 1..=8 {
        memory.observe_chain(&trace(n), world()).unwrap();
    }
    let valid = trace(8);
    let before = memory
        .snapshot(world(), valid.context, valid.received_at_host_ns)
        .unwrap();
    let before_status = memory.status();
    let mut malicious = trace(1);
    malicious.identity.session_revision += 1;
    malicious.stages[0].kind = ExperienceStageKind::Registered {
        id: ExperienceSignalId(2000),
        version: 1,
    };
    assert_eq!(
        memory.observe_chain(&malicious, malicious.identity),
        Err(ExperienceError::UnknownSignal)
    );
    assert_eq!(memory.status().scope_resets, before_status.scope_resets);
    assert_eq!(memory.status().cells, before_status.cells);
    let still_valid = memory
        .snapshot(world(), valid.context, valid.received_at_host_ns)
        .unwrap();
    assert_eq!(still_valid.signals, before.signals);
}

#[test]
fn registry_stays_unchanged_when_exhausted_checkpoint_rejects_a_new_stage() {
    let mut memory = ExperienceDynamics::new(InstallationId(5));
    let mut saved = memory.checkpoint().unwrap();
    let mut payload: serde_json::Value = serde_json::from_str(&saved.payload).unwrap();
    payload["access"] = serde_json::json!(u64::MAX);
    saved.payload = payload.to_string();
    memory = ExperienceDynamics::restore(InstallationId(5), &saved).unwrap();
    let descriptors = memory.status().descriptors;
    assert_eq!(
        memory.observe_chain(&trace(1), world()),
        Err(ExperienceError::Exhausted)
    );
    assert_eq!(memory.status().descriptors, descriptors);
    assert_eq!(memory.status().cells, 0);
}

#[test]
fn new_stage_taxonomy_requires_pre_registered_versioned_capability() {
    let mut memory = ExperienceDynamics::new(InstallationId(5));
    let mut input = trace(1);
    input.stages.push(ExperienceStage {
        id: 4,
        parent: None,
        parent_link: ExperienceParentLink::Hypothesis,
        kind: ExperienceStageKind::Registered {
            id: ExperienceSignalId(1001),
            version: 2,
        },
        evidence: ExperienceStageEvidence::Direct,
        started_ns: Some(input.started_ns + 80_000_000),
        finished_ns: Some(input.finished_ns),
    });
    let original_descriptors = memory.status().descriptors;
    assert_eq!(
        memory.observe_chain(&input, world()),
        Err(ExperienceError::UnknownSignal)
    );
    assert_eq!(memory.status().descriptors, original_descriptors);
    let custom = ExperienceSignalDescriptor {
        schema_version: 1,
        id: ExperienceSignalId(1001),
        version: 2,
        unit: ExperienceUnit::Milliseconds,
        precision: ExperiencePrecision::Direct,
        direction: ExperiencePreference::Lower,
        minimum: 0.0,
        maximum: 120_000.0,
        max_age_ns: MAX_CHAIN_AGE_NS,
        cost_class: 1,
    };
    memory.register(custom).unwrap();
    memory.observe_chain(&input, world()).unwrap();
    assert_eq!(memory.status().descriptors, original_descriptors + 3);
    assert_eq!(memory.status().cells, 3);
    let mut wrong_version = trace(2);
    wrong_version.stages[0].kind = ExperienceStageKind::Registered {
        id: ExperienceSignalId(1001),
        version: 1,
    };
    assert_eq!(
        memory.observe_chain(&wrong_version, world()),
        Err(ExperienceError::WrongVersion)
    );
    let mut forbidden = trace(2);
    forbidden.stages[0].kind = ExperienceStageKind::Registered {
        id: ExperienceSignalId(201),
        version: 1,
    };
    assert_eq!(
        memory.observe_chain(&forbidden, world()),
        Err(ExperienceError::InvalidTrace)
    );
    let checkpoint = memory.checkpoint().unwrap();
    let mut restored = ExperienceDynamics::restore(InstallationId(5), &checkpoint).unwrap();
    assert_eq!(restored.status().descriptors, memory.status().descriptors);
    assert!(restored
        .snapshot(world(), input.context, input.received_at_host_ns)
        .is_none());
    let mut later = input.clone();
    later.sequence = 2;
    later.episode_id = [2; 16];
    later.started_ns += 1_000_000_000;
    later.finished_ns += 1_000_000_000;
    later.received_at_host_ns += 1_000_000_000;
    for stage in &mut later.stages {
        stage.started_ns = stage.started_ns.map(|t| t + 1_000_000_000);
        stage.finished_ns = stage.finished_ns.map(|t| t + 1_000_000_000);
    }
    restored.observe_chain(&later, world()).unwrap();
    assert_eq!(restored.status().cells, 3);
}

#[test]
fn trace_streams_and_replay_window_have_bounded_memory() {
    let mut model = ExperienceDynamics::new(InstallationId(5));
    for n in 1..=130u64 {
        let mut input = trace(n);
        input.context.source[0] = n as u8;
        model.observe_chain(&input, world()).unwrap();
    }
    assert_eq!(model.status().trace_streams, 128);
    assert_eq!(model.status().trace_evicted, 2);
    assert!(model.status().cohorts <= MAX_EXPERIENCE_COHORTS as u16);
}

#[test]
fn daemon_self_measured_cost_never_displaces_foreground_snapshot() {
    let mut owner = TelemetryMedallion::new(InstallationId(21));
    owner.bind_live_hardware(HardwareRegime {
        p_core_count: 4,
        e_core_count: 4,
        ram_gib: 16,
    });
    owner.observe_experience_trace(&trace(1), world()).unwrap();
    let mut self_trace = trace(2);
    self_trace.source = ExperienceTraceSource::DaemonSelf;
    self_trace.context.source = [0xA4; 16];
    self_trace.context.foreground = 1;
    self_trace.context.mode = 3;
    self_trace.stages = vec![ExperienceStage {
        id: 1,
        parent: None,
        parent_link: ExperienceParentLink::ExplicitTrace,
        kind: ExperienceStageKind::CoreObservation,
        evidence: ExperienceStageEvidence::Direct,
        started_ns: Some(self_trace.started_ns),
        finished_ns: Some(self_trace.finished_ns),
    }];
    owner
        .observe_experience_trace(&self_trace, world())
        .unwrap();
    let mut model = WorldModel::default();
    model.attach_context(owner.trusted_view());
    let foreground = model
        .experience_snapshot(world(), self_trace.received_at_host_ns)
        .unwrap();
    assert_eq!(foreground.context.foreground, 5);
    assert_eq!(owner.metrics().experience_dynamics.traces, 2);
}

#[test]
fn legacy_unknown_regime_and_offline_trial_do_not_gain_live_support() {
    let mut memory = ExperienceDynamics::new(InstallationId(5));
    let mut unknown = trace(1);
    unknown.context.pressure_band = 0;
    assert!(unknown.clone().interpret().unwrap().to_frame().is_none());
    memory.observe_chain(&unknown, world()).unwrap();
    assert_eq!(memory.status().cells, 0);
    assert_eq!(memory.status().trace_withheld, 1);
    unknown.sequence = 2;
    unknown.episode_id = [2; 16];
    unknown.source = ExperienceTraceSource::SyntheticTest;
    memory.observe_chain(&unknown, world()).unwrap();
    assert_eq!(memory.status().cells, 0);
    assert_eq!(memory.status().trace_withheld, 2);
}

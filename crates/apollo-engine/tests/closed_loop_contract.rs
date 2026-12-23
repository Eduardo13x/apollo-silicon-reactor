//! §5 closed-loop integration: a later decision must differ for a reason
//! the ledger can name by `evidence_id`.
//!
//! In-process, injected snapshot clock, no live daemon. Drives the C1–C9
//! production seams rather than minting a trusted edge.

#![allow(clippy::too_many_arguments)]

use apollo_engine::collector::{CpuStats, MemoryStats, PressureStats, SystemSnapshot};
use apollo_engine::engine::action_types::RootAction;
use apollo_engine::engine::audit_types::{DecisionReason, PolicyDecisionTrace};
use apollo_engine::engine::credit_assignment::AttributionConfidence;
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionId,
    DecisionLedger, PredictionRecord, SurvivalSupportTag,
};
use apollo_engine::engine::evidence::{EvidenceCandidate, EvidenceReplicationKey};
use apollo_engine::engine::execute_actions::ExecuteOutcomes;
use apollo_engine::engine::exploration_scheduler::{
    ActionClass, ExplorationArm, ExplorationContext, ExplorationOrigin, HardwareIdentity,
};
use apollo_engine::engine::installation_identity::InstallationId;
use apollo_engine::engine::lotka_volterra::StabilityRegime;
use apollo_engine::engine::micro_canary::{
    opaque_stratum_hash, ArmDecision, ExperimentIntent, MicroCanary,
};
use apollo_engine::engine::microexperiment_lab::{
    ArmKind, ExecutionClosure, HorizonClosure, MicroexperimentLab, PairCandidate, PairEndpoint,
    PairGates, PairProgress, RollbackClosure,
};
use apollo_engine::engine::model_calibration::{
    CalibrationObservation, CalibrationProvenance, ForegroundContext, ModelCalibrationStore,
    PressureBand, ProcessClass, ThermalBand,
};
use apollo_engine::engine::predictive_agent::Intervention;
use apollo_engine::engine::signal_intelligence::SignalDigest;
use apollo_engine::engine::survival_evolution::{
    DecisionDisposition, EpisodeClosure, IncidentFingerprint, IncidentKind, ProjectedDecision,
    SafeActionClass, StrategyStep, StrategyTiming, SurvivalEpisode, SurvivalEvidenceVerdictKind,
    SurvivalEvolutionEngine, SurvivalEvolutionPersisted, SurvivalFrame, SurvivalGoldJoinOutcome,
    SurvivalHealthSnapshot, SurvivalPairGoldObservation, SurvivalReadiness,
    SurvivalRecoverySummary, SurvivalStrategy, SURVIVAL_SCHEMA_VERSION,
};
use apollo_engine::engine::telemetry_context_admission::ContextTier;
use apollo_engine::engine::telemetry_medallion::{
    actuator_action_key, ActionModelStats, ActuatorFamily, EvidenceProvenance, EvidenceTier,
    HardwareRegime, TelemetryContextSummary, TelemetryMedallion, TelemetryObservation,
    WorldStateDelta, WORLD_AXIS_FLUIDITY, WORLD_AXIS_PRESSURE,
};
use apollo_engine::engine::types::{CapabilityReport, RuntimeMetrics};
use apollo_engine::engine::world_model::WorldModel;
use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};
use chrono::Utc;

const LOCAL_ID: InstallationId = InstallationId(0x1020_3040_5060_7080);
const ACTION_KEY: &str = "boost:Editor";
const WORKLOAD: &str = "idle";
// Seed retained historical samples, including ids 39/40 used by the paired
// promotion. Publication must not depend on the passive sample cadence.
const PASSIVE_SAMPLES: u64 = 46;
const CONTROL_ACTION_ID: u64 = 39;
const TREATMENT_ACTION_ID: u64 = 40;

fn origin() -> ExplorationOrigin {
    ExplorationOrigin {
        installation_id: 0xA110,
        hardware: HardwareIdentity {
            p_core_count: 4,
            e_core_count: 6,
            ram_gib: 16,
        },
    }
}

fn dynamics_context(sample: u64, now_unix: i64) -> TelemetryContextSummary {
    TelemetryContextSummary {
        cycle: sample,
        timestamp_unix: now_unix - 400 + sample as i64,
        workload: WORKLOAD.to_string(),
        memory_pressure: 0.40,
        fluidity_score: 0.70,
        package_watts: Some(4.0),
        cpu_max_busy: 0.50,
        p_core_count: 4,
        e_core_count: 6,
        total_ram_bytes: 16 * 1024 * 1024 * 1024,
        markov_prediction_confidence: 0.60,
        markov_prediction_eta_secs: 4.0,
        ..TelemetryContextSummary::default()
    }
}

fn mature_action_model(now_unix: i64) -> ActionModelStats {
    let context = dynamics_context(PASSIVE_SAMPLES, now_unix);
    ActionModelStats {
        observations: 20,
        effective_observations: 18,
        utility_ema: 0.02,
        evidence_mass: 20.0,
        utility_variance_ema: 0.0001,
        state_delta_ema: WorldStateDelta {
            fluidity: 0.01,
            pressure: -0.01,
            ..WorldStateDelta::default()
        }
        .with_observed_axes(
            WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY)
                | WorldStateDelta::axis_bit(WORLD_AXIS_PRESSURE),
        ),
        state_evidence_mass: 20.0,
        quality_ema: 1.0,
        last_cycle: PASSIVE_SAMPLES,
        last_observed_unix: now_unix,
        hardware_regime: HardwareRegime::from_context(&context),
        installation_id: LOCAL_ID,
        ..ActionModelStats::default()
    }
}

fn calibrated_world_model_store(context: &TelemetryContextSummary) -> ModelCalibrationStore {
    let hardware = HardwareRegime::from_context(context);
    let provenance = CalibrationProvenance {
        local_authority_eligible: true,
        proposer: "world-model".to_string(),
        predictions: vec![PredictionRecord {
            source: "world-model-temporal".to_string(),
            expected_utility: 0.05,
            uncertainty: 0.10,
            horizon_cycles: 4,
            positive_probability: None,
            binary_target: None,
        }],
        ..CalibrationProvenance::default()
    };
    let mut calibration = ModelCalibrationStore::new(LOCAL_ID);
    for sample in 0..20_u64 {
        let observation = CalibrationObservation {
            decision_id: Some(DecisionId(10_000 + sample)),
            tier: EvidenceTier::Gold,
            installation_id: LOCAL_ID,
            hardware_regime: hardware,
            family: ActuatorFamily::Boost,
            action_key: ACTION_KEY.to_string(),
            workload: WORKLOAD.to_string(),
            process_class: ProcessClass::Foreground,
            pressure: PressureBand::Moderate,
            thermal: ThermalBand::Nominal,
            foreground: ForegroundContext::Active,
            context_valid: true,
            quality: 0.98,
            actual_utility: 0.05,
            effective: true,
            provenance: &provenance,
        };
        let update = calibration.observe_local_gold_with_bellman(&observation, Some(0.05));
        assert!(
            matches!(
                update,
                apollo_engine::engine::model_calibration::CalibrationUpdate::Accepted { .. }
            ),
            "each calibration sample must be accepted exactly once"
        );
    }
    calibration
}

fn snapshot_at(_cycle: u64, memory_pressure: f64, _now_unix: i64) -> SystemSnapshot {
    SystemSnapshot {
        timestamp: Utc::now(),
        cpu: CpuStats {
            global_usage: 20.0,
            core_count: 10,
        },
        memory: MemoryStats {
            total_ram: 16 * 1024 * 1024 * 1024,
            used_ram: 8 * 1024 * 1024 * 1024,
            free_ram: 8 * 1024 * 1024 * 1024,
            total_swap: 4 * 1024 * 1024 * 1024,
            used_swap: 0,
        },
        pressure: PressureStats {
            memory_pressure,
            swap_used_bytes: 0,
            swap_total_bytes: 4 * 1024 * 1024 * 1024,
            swap_delta_bytes_per_sec: 0.0,
            thermal_level: "nominal".to_string(),
            compressor_pressure: 0.1,
            compressor_occupancy: 0.0,
            thrashing_score: 0.0,
            memory_pressure_raw: memory_pressure,
            refault_delta_per_sec: 0.0,
        },
        disks: vec![],
        networks: vec![],
        top_processes: vec![],
    }
}

fn signal(pressure: f64) -> SignalDigest {
    SignalDigest {
        pressure_smooth: pressure,
        pressure_velocity: 0.0,
        pressure_predicted_5s: pressure,
        pressure_predicted_30s: pressure,
        swap_velocity_smooth: 0.0,
        pressure_integral: 0.0,
        regime_shift_up: false,
        regime_shift_down: false,
        cusum_score: 0.0,
        entropy_anomaly: 0.0,
        p_oom_30s: 0.0,
        monopoly_risk: 0.0,
        stability_regime: StabilityRegime::Degenerate,
        mpc_recommendation: 0,
        urgency: 0.0,
        transformer_anomaly: 0.0,
        memory_scan_available: false,
        fluidity_score: 1.0,
        window_op_active: false,
        app_launching: false,
        swap_net_rate_volatility: 0.0,
        lyapunov_exponent: 0.0,
        cumulative_stress: 0.0,
        hw_seasonal_anomaly: 1.0,
    }
}

fn healthy_runtime() -> RuntimeMetrics {
    RuntimeMetrics {
        collector_pressure_alive: true,
        reactor_health: "healthy".to_string(),
        pressure_dominant_factor: "memory".to_string(),
        ..RuntimeMetrics::default()
    }
}

fn m4_capabilities() -> CapabilityReport {
    CapabilityReport {
        can_taskpolicy: true,
        can_sysctl: true,
        can_memorystatus: true,
        can_memory_pressure_send: false,
        can_mdutil: true,
        can_tmutil: true,
        is_root: true,
        p_core_count: Some(4),
        e_core_count: Some(6),
        unavailable: Vec::new(),
        memorystatus_probe: Some("ok".to_string()),
        task_for_pid_probe: Some("ok".to_string()),
    }
}

fn boost_action() -> RootAction {
    RootAction::BoostProcess {
        pid: 300,
        name: "Editor".to_string(),
        reason: "closed-loop contract".to_string(),
        decision_reason: DecisionReason::InteractiveFocus,
        start_sec: 12_345,
        start_usec: 678,
    }
}

/// Execute seam the medallion consumes: the applied audit trace, not a live
/// SIG. dry-run syscalls are out of scope for this in-process contract.
fn execute_boost(cycle: u64) -> ExecuteOutcomes {
    ExecuteOutcomes {
        audit_traces: vec![PolicyDecisionTrace {
            t: Utc::now(),
            cycle,
            intended_action: boost_action(),
            decision_reason: DecisionReason::InteractiveFocus,
            applied: true,
            block_reason: None,
            pressure: 0.2,
            swap_gb: 0.0,
            thrashing: 0.0,
        }],
        ..ExecuteOutcomes::default()
    }
}

fn observe(
    medallion: &mut TelemetryMedallion,
    cycle: u64,
    memory_pressure: f64,
    now_unix: i64,
    outcomes: &ExecuteOutcomes,
    runtime: &RuntimeMetrics,
) {
    let snapshot = snapshot_at(cycle, memory_pressure, now_unix);
    let signal = signal(memory_pressure);
    let capabilities = m4_capabilities();
    let admission = medallion.observe(TelemetryObservation {
        snapshot: &snapshot,
        hardware: None,
        runtime,
        capabilities: Some(&capabilities),
        signal: &signal,
        workload: WORKLOAD,
        cycle,
        outcomes,
        intervention: Intervention::Observe,
        applied_intervention: None,
        purge_recent: false,
        nars_drift_score: 0.0,
        nars_beliefs_total: 1,
        natural_drift: 0.0,
        arousal_level: 0.5,
    });
    assert_eq!(
        admission.tier,
        ContextTier::Gold,
        "injected-clock snapshot must admit Gold so telemetry can measure; reasons={:?} primary={:?}",
        admission.reasons,
        admission.primary_violation
    );
}

fn qos_candidate(sequence: u64) -> PairCandidate {
    PairCandidate {
        sequence,
        origin: origin(),
        family: ActuatorFamily::InteractionQos,
        action_class: ActionClass::InteractionForeground,
        treatment_arm: ExplorationArm::InteractionQosStandard,
        context: ExplorationContext::Interactive,
        action_key: "interaction_qos:foreground@standard".to_string(),
        stratum_hash: 0x51,
        horizon_cycles: 12,
        washout_cycles: 3,
        minimum_effect_micros: 500,
    }
}

fn lab_endpoint(
    candidate: &PairCandidate,
    arm: ArmKind,
    decision_id: u64,
    utility: i64,
) -> PairEndpoint {
    PairEndpoint {
        arm,
        origin: candidate.origin,
        family: candidate.family,
        action_class: candidate.action_class,
        context: candidate.context,
        action_key: candidate.action_key.clone(),
        stratum_hash: candidate.stratum_hash,
        horizon_cycles: candidate.horizon_cycles,
        decision_id,
        observed_local: true,
        synthetic: false,
        execution: match arm {
            ArmKind::Control => ExecutionClosure::NoOp,
            ArmKind::Treatment => ExecutionClosure::Applied,
        },
        horizon: HorizonClosure::Complete,
        rollback: RollbackClosure::Succeeded,
        utility_micros: utility,
    }
}

fn world_snapshot() -> WorldStateSnapshot {
    WorldStateSnapshot::new(
        WorldIdentity {
            daemon_epoch: 7,
            revision: 1,
            workload_id: 11,
            capability_revision: 3,
            thermal_revision: 5,
            process_revision: 13,
            session_revision: 17,
            kill_switch: false,
            sleeping: false,
        },
        1,
        FeatureStore::try_new(1, vec![0.25, 0.5, 1.0]).unwrap(),
    )
    .unwrap()
}

fn safe_step(class: SafeActionClass) -> StrategyStep {
    StrategyStep::new(class, StrategyTiming::Immediate, 6_000, 2_000)
}

fn gold_episode(
    id: u64,
    started_cycle: u64,
    started_mono_ms: u64,
    recovery_started_mono_ms: u64,
    closed_cycle: u64,
    closed_mono_ms: u64,
    severity: u16,
    decisions: Vec<ProjectedDecision>,
) -> SurvivalEpisode {
    SurvivalEpisode {
        closed_identity: None,
        id,
        fingerprint: IncidentFingerprint {
            kind: IncidentKind::Memory,
            workload_hash: 11,
            feature_digest_q: 50,
        },
        capture_started_cycle: started_cycle,
        incident_started_cycle: started_cycle,
        last_observed_cycle: closed_cycle,
        closed_cycle: Some(closed_cycle),
        simulation_outcome: Default::default(),
        authority_eligible: true,
        health_at_start: Some(SurvivalHealthSnapshot::default()),
        health_at_close: Some(SurvivalHealthSnapshot::default()),
        recovery_started_mono_ms: Some(recovery_started_mono_ms),
        relapse_count: 0,
        started_mono_ms,
        closed_mono_ms: Some(closed_mono_ms),
        peak_severity_q: severity,
        frames: vec![SurvivalFrame {
            capture_cycle: started_cycle,
            monotonic_ms: started_mono_ms,
            incident_mask: 1,
            peak_severity_q: severity,
            workload_hash: 11,
            feature_digest_q: 50,
        }],
        decisions,
        model_advice: None,
        recovery_summary: Some(SurvivalRecoverySummary::default()),
        closure: Some(EpisodeClosure::Closed),
    }
}

fn support_tag(snapshot: &WorldStateSnapshot) -> SurvivalSupportTag {
    SurvivalSupportTag {
        installation_id: 77,
        daemon_epoch: snapshot.identity.daemon_epoch,
        capability_revision: snapshot.identity.capability_revision,
        session_revision: snapshot.identity.session_revision,
        generation: 1,
        strategy_id: 9,
        source_episode_id: 101,
        recurrence_episode_id: 202,
        action_class: SafeActionClass::InteractionQos,
        advised_cycle: 1_001,
        valid_through_cycle: 1_002,
        context_match_q: 9_000,
        strategy_uncertainty_q: 1_000,
    }
}

fn gold_state(snapshot: &WorldStateSnapshot) -> SurvivalEvolutionPersisted {
    let tag = support_tag(snapshot);
    SurvivalEvolutionPersisted {
        schema_version: SURVIVAL_SCHEMA_VERSION,
        episodes: vec![
            gold_episode(101, 10, 100, 200, 20, 250, 1_000, Vec::new()),
            gold_episode(
                202,
                1_000,
                1_000,
                1_090,
                1_200,
                1_200,
                800,
                vec![ProjectedDecision {
                    decision_id: DecisionId(901),
                    disposition: DecisionDisposition::Applied,
                    authority_eligible: true,
                    proposed_cycle: 1_001,
                    observed_cycle: 1_003,
                    observed_mono_ms: 1_003,
                    survival_support: Some(tag),
                }],
            ),
        ],
        strategies: vec![SurvivalStrategy {
            id: 9,
            source_episode_ids: vec![101],
            fingerprint: IncidentFingerprint {
                kind: IncidentKind::Memory,
                workload_hash: 11,
                feature_digest_q: 50,
            },
            steps: vec![safe_step(SafeActionClass::InteractionQos)],
            predicted_outcome_q: 1,
            uncertainty_q: 1_000,
            family: ActuatorFamily::Coordinated,
            readiness: SurvivalReadiness::Shadow,
            bronze_advisory: true,
            component_evidence: Vec::new(),
            whole_strategy_gold: false,
        }],
        ..SurvivalEvolutionPersisted::default()
    }
}

/// Sample both canary arms. Burst skips the lottery; the treatment/control
/// coin stays real.
fn sample_canary_pair() -> (ArmDecision, ArmDecision) {
    let mut canary = MicroCanary::new(1);
    canary.enable();
    canary.declare_intent(ExperimentIntent::standing().expect("standing hypothesis"));
    canary.arm_burst(2, 0);
    let stratum = opaque_stratum_hash(&[WORKLOAD, "standard"]);
    let first = canary.offer_with_stratum(
        ActuatorFamily::InteractionQos,
        ActionClass::InteractionForeground,
        ExplorationArm::InteractionQosStandard,
        "interaction_qos:foreground@standard",
        stratum,
        1,
        0,
    );
    let second = canary.offer_with_stratum(
        ActuatorFamily::InteractionQos,
        ActionClass::InteractionForeground,
        ExplorationArm::InteractionQosStandard,
        "interaction_qos:foreground@standard",
        stratum,
        1,
        1,
    );
    assert_ne!(
        first,
        ArmDecision::Proceed,
        "burst must sample the first arm"
    );
    assert_ne!(
        second,
        ArmDecision::Proceed,
        "burst must sample the complement"
    );
    let first_treatment = matches!(first, ArmDecision::Treatment { .. });
    let second_treatment = matches!(second, ArmDecision::Treatment { .. });
    assert_ne!(
        first_treatment, second_treatment,
        "canary(control, treatment) is a pair, not two treatments"
    );
    (first, second)
}

fn measure_arm(
    medallion: &mut TelemetryMedallion,
    ledger: &mut DecisionLedger,
    world: &mut WorldModel,
    issue_cycle: u64,
    close_cycle: u64,
    issue_pressure: f64,
    close_pressure: f64,
    now_unix: i64,
    runtime: &RuntimeMetrics,
) -> DecisionId {
    let action_key = actuator_action_key(&boost_action()).expect("boost key");
    let outcomes = execute_boost(issue_cycle);
    observe(
        medallion,
        issue_cycle,
        issue_pressure,
        now_unix,
        &outcomes,
        runtime,
    );
    world.attach_context(medallion.trusted_view());

    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        &action_key,
        "Editor:pid:300",
        issue_cycle,
        ActuatorDecisionOutcome::Applied,
        "closed-loop-contract",
        "boost applied",
    ));
    let episodes = ledger.ingest_cycle_events(&mut events);
    let decision_id = episodes[0].id;
    medallion.stage_decision_episodes(&episodes);

    let empty = ExecuteOutcomes::default();
    for cycle in (issue_cycle + 1)..=close_cycle {
        let pressure = if cycle == close_cycle {
            close_pressure
        } else {
            issue_pressure
        };
        observe(medallion, cycle, pressure, now_unix, &empty, runtime);
        world.attach_context(medallion.trusted_view());
    }
    decision_id
}

/// The campaign's acceptance criterion: after Promote → promote_interventional,
/// a later WorldModel/decide_actions scoring pass differs, and the ledger
/// names that difference by `evidence_id`.
#[test]
fn the_later_decision_differs_for_a_reason_the_ledger_can_name() {
    let now_unix = Utc::now().timestamp();
    let runtime = healthy_runtime();

    // baseline → hypothesis → intent → canary(control, treatment)
    let _canary_pair = sample_canary_pair();

    let mut medallion = TelemetryMedallion::new(LOCAL_ID);
    observe(
        &mut medallion,
        1,
        0.40,
        now_unix,
        &ExecuteOutcomes::default(),
        &runtime,
    );

    // Passive Gold diet. Sample ids 1..=46 keep 39/40 present so live
    // control/treatment pending ids match promote_interventional lookup.
    let mut snap = medallion.snapshot();
    for sample in 1..=PASSIVE_SAMPLES {
        let before = dynamics_context(sample, now_unix);
        snap.causal_dynamics.observe_action(
            ACTION_KEY,
            "boost",
            WORKLOAD,
            &before,
            WorldStateDelta {
                fluidity: 0.06,
                pressure: -0.01,
                ..WorldStateDelta::default()
            }
            .with_observed_axes(
                WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY)
                    | WorldStateDelta::axis_bit(WORLD_AXIS_PRESSURE),
            ),
            4,
            0.98,
            before.timestamp_unix + 4,
            HardwareRegime::from_context(&before),
            LOCAL_ID,
            sample,
        );
    }
    snap.action_models
        .insert(ACTION_KEY.to_string(), mature_action_model(now_unix));
    snap.next_action_id = CONTROL_ACTION_ID - 1;
    medallion.restore(snap);

    let mut ledger = DecisionLedger::new();
    let mut world = WorldModel::default();

    // execute → telemetry → ObservedOutcome for both arms (non-overlapping)
    let control_id = measure_arm(
        &mut medallion,
        &mut ledger,
        &mut world,
        10,
        13,
        0.62,
        0.55,
        now_unix,
        &runtime,
    );
    let treatment_id = measure_arm(
        &mut medallion,
        &mut ledger,
        &mut world,
        20,
        23,
        0.62,
        0.41,
        now_unix,
        &runtime,
    );

    let measured = medallion.drain_observed_outcomes();
    assert_eq!(
        measured.len(),
        2,
        "telemetry must measure both the control window and the treatment window"
    );
    for outcome in &measured {
        assert_eq!(
            outcome.provenance(),
            EvidenceProvenance::ObservedLocal,
            "Unknown/synthetic must not be the arm that becomes the later scoring change"
        );
        assert!(ledger.attach_observed_outcome(outcome.clone()));
    }
    ledger.attribute_attached_outcomes();

    let treatment = ledger
        .attributed_outcome(treatment_id)
        .expect("treatment arm is attributed from telemetry, not from a receipt");
    let control = ledger
        .attributed_outcome(control_id)
        .expect("control arm is attributed from telemetry, not from effect_micros");
    assert!(
        matches!(
            treatment.attribution_confidence(),
            AttributionConfidence::Known(_)
        ),
        "Unknown/synthetic must not be the arm that becomes the later scoring change"
    );
    assert!(
        matches!(
            control.attribution_confidence(),
            AttributionConfidence::Known(_)
        ),
        "the control arm of the comparison must also be a local measurement"
    );
    assert_ne!(
        treatment.effect(),
        control.effect(),
        "observed_effect is the comparison of two telemetry windows, not PairGoldRecord.effect_micros"
    );
    assert_eq!(
        treatment.action_id(),
        TREATMENT_ACTION_ID,
        "treatment action_id must be the passive sample promotion will look up"
    );

    // Lab → EvidenceCandidate
    let candidate = qos_candidate(1);
    let mut lab = MicroexperimentLab::cold_start(origin());
    let assignment = lab
        .propose(candidate.clone(), PairGates::healthy_enabled())
        .expect("pair admitted");
    let first = match assignment.first {
        ArmKind::Control => lab_endpoint(&candidate, ArmKind::Control, control_id.0, 1_000),
        ArmKind::Treatment => lab_endpoint(&candidate, ArmKind::Treatment, treatment_id.0, 2_000),
    };
    assert_eq!(
        lab.record_endpoint(assignment.id, first).unwrap(),
        PairProgress::Washout
    );
    assert_eq!(
        lab.advance_washout(assignment.id, candidate.washout_cycles)
            .unwrap(),
        PairProgress::AwaitingComplement
    );
    let second = match assignment.second {
        ArmKind::Control => lab_endpoint(&candidate, ArmKind::Control, control_id.0, 1_000),
        ArmKind::Treatment => lab_endpoint(&candidate, ArmKind::Treatment, treatment_id.0, 2_000),
    };
    assert_eq!(
        lab.record_endpoint(assignment.id, second).unwrap(),
        PairProgress::ReadyToClose
    );
    lab.close_pair(assignment.id).expect("gold closed");
    lab.consider_attributed_pairs(&ledger);
    let candidates = lab.drain_evidence_candidates();
    assert_eq!(candidates.len(), 1, "Lab comparison is not yet knowledge");
    let evidence = candidates.into_iter().next().unwrap();
    assert!(
        !evidence.is_trusted(),
        "a Lab result does not enter as trusted"
    );
    assert_eq!(evidence.experiment_id(), assignment.id.0);
    assert_eq!(evidence.intervention().action_id(), treatment.action_id());

    // Flush first: WorldModel already copies the current published Gold.
    // Promote must still move the later score via the pair comparison, not
    // via a later cadence flush or the 0.70→0.85 trusted weight on the same
    // passive mean_delta.
    world.attach_context(medallion.trusted_view());
    let publication_before = medallion.causal_dynamics().publication_revision();
    assert_eq!(
        world.causal_dynamics_metrics().publication_revision,
        publication_before,
        "WorldModel has already copied current publication_revision"
    );
    let forecast_context = medallion
        .latest()
        .cloned()
        .expect("Gold context after the pair windows");
    let before_forecast = medallion
        .causal_dynamics()
        .predict_action(ACTION_KEY, WORKLOAD, &forecast_context, LOCAL_ID)
        .expect("passive Gold already forecasts the learned action");
    assert!(
        before_forecast.evidence_id.is_none(),
        "passive Gold is not a trusted C8 ranking link"
    );
    let before = world.plan_temporal_sequence(&[ACTION_KEY.to_string()], WORKLOAD);
    let before_score = before
        .action_scores
        .get(ACTION_KEY)
        .copied()
        .expect("scorer ranked the learned action before promotion");
    assert!(
        before_score.evidence_id.is_none(),
        "passive Gold is not a trusted C8 ranking link"
    );
    assert!(
        world.trusted_causal_influence(ACTION_KEY).is_none(),
        "decide_actions must not yet see a trusted influence"
    );

    // Survival(Promote) → EvidencePromotion → CausalEdge
    let world_snap = world_snapshot();
    let mut survival_state = gold_state(&world_snap);
    let mut replica_decision = survival_state.episodes[1].decisions[0].clone();
    replica_decision.decision_id = DecisionId(902);
    survival_state.episodes[1].decisions.push(replica_decision);
    let mut survival =
        SurvivalEvolutionEngine::from_persisted(survival_state).expect("valid gold fixture");
    survival.observe_at_cycle(&world_snap, 1_300, 1_300, &[], 30.0);
    let replica_pair_id = evidence.experiment_id().saturating_add(1);
    let replica = EvidenceCandidate::from_attributed_pair(replica_pair_id, treatment, control)
        .expect("the independent local comparison is eligible")
        .with_replication_key(
            EvidenceReplicationKey::try_new(
                ActuatorFamily::InteractionQos,
                "interaction_qos:foreground@standard",
                0x51,
            )
            .expect("replication key is valid"),
        );
    assert_eq!(
        evidence.replication_fingerprint(),
        replica.replication_fingerprint(),
        "independent experiments of the same arm share the replication identity"
    );
    assert!(survival.enqueue_evidence_candidate(evidence.clone(), world_snap.identity, 4));
    assert!(survival.enqueue_evidence_candidate(replica.clone(), world_snap.identity, 5));
    assert_eq!(
        survival.join_pair_gold(
            InstallationId(77),
            1_300,
            SurvivalPairGoldObservation {
                pair_id: evidence.experiment_id(),
                origin_installation_id: 77,
                family: ActuatorFamily::InteractionQos,
                action_class: ActionClass::InteractionForeground,
                treatment_decision_id: DecisionId(901),
                effect_micros: 25,
                effective: true,
                harmful: false,
                observed_cycle: 1_300,
            },
        ),
        SurvivalGoldJoinOutcome::Validated,
        "Survival scar must corroborate the Lab pair before Promote"
    );
    assert_eq!(
        survival.join_pair_gold(
            InstallationId(77),
            1_300,
            SurvivalPairGoldObservation {
                pair_id: replica.experiment_id(),
                origin_installation_id: 77,
                family: ActuatorFamily::InteractionQos,
                action_class: ActionClass::InteractionForeground,
                treatment_decision_id: DecisionId(902),
                effect_micros: 24,
                effective: true,
                harmful: false,
                observed_cycle: 1_300,
            },
        ),
        SurvivalGoldJoinOutcome::Validated,
        "the second independent experiment corroborates the same arm"
    );
    let decisions = survival.evaluate_pending_evidence(&world_snap);
    assert_eq!(decisions.len(), 2, "Survival can produce Promote");
    assert!(decisions.iter().all(|decision| {
        decision.verdict.verdict == SurvivalEvidenceVerdictKind::Promote
            && decision.verdict.independent_replications == 2
    }));
    let promoted_decision = decisions
        .iter()
        .find(|decision| decision.verdict.evidence_id == evidence.evidence_id())
        .expect("the original candidate receives the replicated verdict");

    let promoted = medallion.consider_survival_evidence(promoted_decision);
    assert!(
        promoted.accepted_new,
        "Promote produces an EvidenceCandidate promotion"
    );
    assert!(
        medallion
            .causal_dynamics()
            .causal_edge(ACTION_KEY)
            .is_some_and(|edge| edge.trusted),
        "Promote → promote_interventional must land on the trained sample"
    );
    assert!(
        medallion.causal_dynamics().publication_revision() > publication_before,
        "promotion must cross the publication_revision cadence decide_actions sees"
    );

    world.attach_context(medallion.trusted_view());
    let after_forecast = medallion
        .causal_dynamics()
        .predict_action(ACTION_KEY, WORKLOAD, &forecast_context, LOCAL_ID)
        .expect("trusted forecast still ranks the learned action");
    assert_ne!(
        before_forecast.mean_delta, after_forecast.mean_delta,
        "the later decision differs"
    );
    assert_eq!(
        after_forecast.mean_delta,
        evidence.observed_effect(),
        "the later decision differs"
    );
    let after_uncalibrated = world.plan_temporal_sequence(&[ACTION_KEY.to_string()], WORKLOAD);
    let after_uncalibrated_score = after_uncalibrated
        .action_scores
        .get(ACTION_KEY)
        .copied()
        .expect("scorer ranked the learned action after promotion");
    assert_eq!(
        before_score.expected_gain, after_uncalibrated_score.expected_gain,
        "causal promotion alone must not bypass decision-value calibration"
    );
    assert_eq!(
        after_uncalibrated_score.evidence_id,
        Some(evidence.evidence_id()),
        "the trusted causal edge is visible even while its model influence is gated"
    );

    // Real local Gold now calibrates the exact temporal advantage that the
    // planner consumes. Only after this exact-once calibration boundary may
    // the trusted causal forecast influence the later decision score.
    let calibration_context = medallion
        .latest()
        .cloned()
        .expect("live Gold context provides the restore hardware regime");
    let calibration = calibrated_world_model_store(&calibration_context);
    assert_eq!(
        calibration
            .records()
            .map(|record| record.counterfactual_advantage_count)
            .sum::<u64>(),
        20,
        "twenty real temporal advantage samples are present before persistence"
    );
    let mut calibrated_snapshot = medallion.snapshot();
    calibrated_snapshot.model_calibration = Some(calibration.snapshot());
    medallion.restore(calibrated_snapshot);
    assert_eq!(
        medallion
            .model_calibration()
            .records()
            .map(|record| record.counterfactual_advantage_count)
            .sum::<u64>(),
        20,
        "decision-value calibration survives compatible restore"
    );
    assert!(
        medallion.trusted_view().current.is_none(),
        "restart restore must not reuse a persisted context as live Gold"
    );
    observe(
        &mut medallion,
        24,
        0.40,
        now_unix,
        &ExecuteOutcomes::default(),
        &runtime,
    );
    world.attach_context(medallion.trusted_view());
    let after = world.plan_temporal_sequence(&[ACTION_KEY.to_string()], WORKLOAD);
    let after_score = after
        .action_scores
        .get(ACTION_KEY)
        .copied()
        .expect("calibrated scorer ranks the learned action");
    assert!(
        after_score.out_of_support,
        "restart context is deliberately outside the narrow passive-training envelope"
    );
    assert_eq!(
        after_score.model_influence, 0.0,
        "calibration and causal authority must not revive an OOD forecast"
    );
    assert_eq!(
        before_score.expected_gain, after_score.expected_gain,
        "calibrated but OOD imagination remains advisory-only"
    );

    // Re-enter the exact passive-training envelope with a fresh monotonic
    // timestamp/cycle. This is a read-only decision context, not a new Gold
    // transition, so it cannot mint evidence or attribution by itself.
    let live_context = medallion.latest().expect("fresh post-restore Gold context");
    let mut supported_context = dynamics_context(PASSIVE_SAMPLES, now_unix);
    supported_context.cycle = live_context.cycle.saturating_add(1);
    supported_context.timestamp_unix = live_context.timestamp_unix.saturating_add(1);
    let mut supported_view = medallion.trusted_view();
    supported_view.current = Some(&supported_context);
    world.attach_context(supported_view);
    let supported = world.plan_temporal_sequence(&[ACTION_KEY.to_string()], WORKLOAD);
    let supported_score = supported
        .action_scores
        .get(ACTION_KEY)
        .copied()
        .expect("calibrated in-support scorer ranks the learned action");
    assert!(!supported_score.out_of_support);
    assert!(supported_score.model_influence > 0.0);
    assert_ne!(
        before_score.expected_gain, supported_score.expected_gain,
        "the later decision differs only after calibration and support both hold"
    );
    assert_eq!(
        supported_score.evidence_id,
        Some(evidence.evidence_id()),
        "the later decision differs for a reason the ledger can name"
    );

    let influence = world
        .trusted_causal_influence(ACTION_KEY)
        .expect("decide_actions reads trusted_causal_influence after attach_context");
    assert_eq!(influence.evidence_id, evidence.evidence_id());
    assert_eq!(
        influence.model_revision,
        medallion.causal_dynamics().publication_revision()
    );

    let mut later_events = CycleDecisionEvents::default();
    later_events.push(ActuatorDecisionEvent::local(
        ACTION_KEY,
        "Editor:pid:300",
        100,
        ActuatorDecisionOutcome::Applied,
        "world-sequence",
        "trusted-edge",
    ));
    assert_eq!(
        later_events.attach_causal_influence(
            ACTION_KEY,
            influence.evidence_id,
            influence.model_revision
        ),
        1,
        "later decision events carry the ranking link"
    );
    let later = ledger.ingest_cycle_events(&mut later_events).remove(0);
    let recorded = later
        .envelope
        .causal_influence
        .expect("that change is recorded in the DecisionLedger");
    assert_eq!(
        recorded.evidence_id,
        evidence.evidence_id(),
        "the later decision differs for a reason the ledger can name"
    );
    assert_eq!(recorded.model_revision, influence.model_revision);
}

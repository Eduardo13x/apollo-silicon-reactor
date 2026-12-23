#![allow(clippy::too_many_arguments)]

use apollo_engine::engine::decision_ledger::{DecisionId, SurvivalSupportTag};
use apollo_engine::engine::exploration_scheduler::ActionClass;
use apollo_engine::engine::installation_identity::InstallationId;
use apollo_engine::engine::survival_evolution::{
    sanitize_persisted_json, sanitize_persisted_state, simulate_request, CensorReason,
    DecisionDisposition, EpisodeClosure, IncidentFingerprint, IncidentKind, IncidentSignal,
    ProjectedDecision, SafeActionClass, StrategyStep, StrategyTiming, SurvivalBlocker,
    SurvivalComponentEvidence, SurvivalEpisode, SurvivalEvolutionEngine,
    SurvivalEvolutionPersisted, SurvivalFrame, SurvivalGoldJoinOutcome, SurvivalHealthSnapshot,
    SurvivalJobKey, SurvivalLifecycle, SurvivalModelActionAdvice, SurvivalModelAdvice,
    SurvivalPairGoldObservation, SurvivalReadiness, SurvivalRecoverySummary, SurvivalStrategy,
    SurvivalStrategyIntent, MAX_CANDIDATES, MAX_DECISIONS_PER_EPISODE, MAX_EPISODES, MAX_FRAMES,
    MAX_PERSISTED_STATE_BYTES, MAX_STRATEGIES, MAX_SURVIVAL_COMPONENT_EVIDENCE,
    MAX_SURVIVAL_MODEL_ADVICE_BYTES, RECOVERY_MS, SIMULATION_BEAM_WIDTH, SIMULATION_HORIZON,
    SURVIVAL_MODEL_SOURCE_CAUSAL, SURVIVAL_MODEL_SOURCE_GPU, SURVIVAL_MODEL_SOURCE_MARKOV,
    SURVIVAL_MODEL_SOURCE_MPC, SURVIVAL_MODEL_SOURCE_NARS, SURVIVAL_MODEL_SOURCE_WORLD,
    SURVIVAL_SCHEMA_VERSION,
};
use apollo_engine::engine::telemetry_medallion::ActuatorFamily;
use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};

fn world(revision: u64) -> WorldStateSnapshot {
    WorldStateSnapshot::new(
        WorldIdentity {
            daemon_epoch: 7,
            revision,
            workload_id: 11,
            capability_revision: 3,
            thermal_revision: 5,
            process_revision: 13,
            session_revision: 17,
            kill_switch: false,
            sleeping: false,
        },
        revision,
        FeatureStore::try_new(1, vec![0.25, 0.5, revision as f32]).unwrap(),
    )
    .unwrap()
}

fn signal(kind: IncidentKind, at_ms: u64) -> IncidentSignal {
    IncidentSignal::new(kind, 0.9, 0.95, 101, at_ms).unwrap()
}

fn safe_step(class: SafeActionClass) -> StrategyStep {
    StrategyStep::new(class, StrategyTiming::Immediate, 6_000, 2_000)
}

fn close_memory_episode(engine: &mut SurvivalEvolutionEngine, snapshot: &WorldStateSnapshot) {
    engine.observe(snapshot, 0, &[signal(IncidentKind::Memory, 0)], 30.0);
    engine.observe(snapshot, 1, &[], 30.0);
    engine.observe(snapshot, 1 + RECOVERY_MS, &[], 30.0);
}

fn observe_at_cycle(
    engine: &mut SurvivalEvolutionEngine,
    snapshot: &WorldStateSnapshot,
    cycle: u64,
    monotonic_ms: u64,
    signals: &[IncidentSignal],
) {
    engine.observe_at_cycle(snapshot, cycle, monotonic_ms, signals, 30.0);
}

fn active_model_advice(
    engine: &SurvivalEvolutionEngine,
    snapshot: &WorldStateSnapshot,
    captured_cycle: u64,
    captured_mono_ms: u64,
) -> SurvivalModelAdvice {
    let episode = engine.active_episode().expect("active episode");
    SurvivalModelAdvice {
        identity: snapshot.identity,
        generation: engine.generation(),
        episode_id: episode.id,
        captured_cycle,
        captured_mono_ms,
        peak_severity_q: episode.peak_severity_q,
        available_source_mask: 0,
        actions: [SurvivalModelActionAdvice::default(); 6],
        global_nars_drift_q: 0,
    }
}

fn active_engine_with_advice_window() -> (SurvivalEvolutionEngine, WorldStateSnapshot) {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        10,
        10,
        &[signal(IncidentKind::Memory, 10)],
    );
    (engine, snapshot)
}

fn health(failures: u64) -> SurvivalHealthSnapshot {
    SurvivalHealthSnapshot {
        failures_total: failures,
        rollback_failures_total: 0,
        decision_event_drops_total: 0,
        protected_admissions_total: 0,
    }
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

fn gold_state(snapshot: &WorldStateSnapshot, mixed_components: bool) -> SurvivalEvolutionPersisted {
    let tag = support_tag(snapshot, 1, 9, 101, 202, 1_001, 1_002);
    let treatment = ProjectedDecision {
        decision_id: DecisionId(901),
        disposition: DecisionDisposition::Applied,
        authority_eligible: true,
        proposed_cycle: 1_001,
        observed_cycle: 1_003,
        observed_mono_ms: 1_003,
        survival_support: Some(tag.clone()),
    };
    let mut recurrence_decisions = vec![treatment];
    if mixed_components {
        let mut second_tag = tag;
        second_tag.action_class = SafeActionClass::TemporalBoost;
        recurrence_decisions.push(ProjectedDecision {
            decision_id: DecisionId(902),
            disposition: DecisionDisposition::Applied,
            authority_eligible: true,
            proposed_cycle: 1_001,
            observed_cycle: 1_003,
            observed_mono_ms: 1_003,
            survival_support: Some(second_tag),
        });
    }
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
                recurrence_decisions,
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

fn gold_observation(pair_id: u128) -> SurvivalPairGoldObservation {
    SurvivalPairGoldObservation {
        pair_id,
        origin_installation_id: 77,
        family: ActuatorFamily::InteractionQos,
        action_class: ActionClass::InteractionForeground,
        treatment_decision_id: DecisionId(901),
        effect_micros: 25,
        effective: true,
        harmful: false,
        observed_cycle: 1_300,
    }
}

fn gold_engine(
    state: SurvivalEvolutionPersisted,
    snapshot: &WorldStateSnapshot,
) -> SurvivalEvolutionEngine {
    let mut engine = SurvivalEvolutionEngine::from_persisted(state).expect("valid gold fixture");
    observe_at_cycle(&mut engine, snapshot, 1_300, 1_300, &[]);
    engine
}

fn support_tag(
    snapshot: &WorldStateSnapshot,
    generation: u64,
    strategy_id: u64,
    source_episode_id: u64,
    recurrence_episode_id: u64,
    advised_cycle: u64,
    valid_through_cycle: u64,
) -> SurvivalSupportTag {
    SurvivalSupportTag {
        installation_id: 77,
        daemon_epoch: snapshot.identity.daemon_epoch,
        capability_revision: snapshot.identity.capability_revision,
        session_revision: snapshot.identity.session_revision,
        generation,
        strategy_id,
        source_episode_id,
        recurrence_episode_id,
        action_class: SafeActionClass::InteractionQos,
        advised_cycle,
        valid_through_cycle,
        context_match_q: 9_000,
        strategy_uncertainty_q: 1_000,
    }
}

fn compactable_oversized_state() -> SurvivalEvolutionPersisted {
    let fingerprint = IncidentFingerprint {
        kind: IncidentKind::Memory,
        workload_hash: 11,
        feature_digest_q: 50,
    };
    let episodes = (1..=MAX_EPISODES)
        .map(|index| {
            let id = index as u64;
            let started_cycle = id * 10_000;
            SurvivalEpisode {
                closed_identity: None,
                id,
                fingerprint,
                capture_started_cycle: started_cycle,
                incident_started_cycle: started_cycle,
                last_observed_cycle: started_cycle + (MAX_FRAMES - 1) as u64,
                closed_cycle: Some(started_cycle + (MAX_FRAMES - 1) as u64),
                simulation_outcome: Default::default(),
                authority_eligible: false,
                health_at_start: None,
                health_at_close: None,
                recovery_started_mono_ms: None,
                relapse_count: 0,
                started_mono_ms: started_cycle,
                closed_mono_ms: Some(started_cycle + (MAX_FRAMES - 1) as u64),
                peak_severity_q: 9_000,
                frames: (0..MAX_FRAMES)
                    .map(|frame| SurvivalFrame {
                        capture_cycle: started_cycle + frame as u64,
                        monotonic_ms: started_cycle + frame as u64,
                        incident_mask: u16::from(frame == 0),
                        peak_severity_q: 9_000,
                        workload_hash: 11,
                        feature_digest_q: 50,
                    })
                    .collect(),
                decisions: (0..MAX_DECISIONS_PER_EPISODE)
                    .map(|decision| ProjectedDecision {
                        decision_id: DecisionId(id * 1_000 + decision as u64),
                        disposition: DecisionDisposition::Applied,
                        authority_eligible: false,
                        proposed_cycle: started_cycle + 1,
                        observed_cycle: started_cycle + decision as u64 + 2,
                        observed_mono_ms: started_cycle + decision as u64 + 2,
                        survival_support: None,
                    })
                    .collect(),
                model_advice: None,
                recovery_summary: None,
                closure: Some(EpisodeClosure::Closed),
            }
        })
        .collect();
    let strategies = (1..=MAX_EPISODES)
        .map(|index| SurvivalStrategy {
            id: index as u64,
            source_episode_ids: vec![index as u64],
            fingerprint,
            steps: vec![safe_step(SafeActionClass::ReduceSpeculation)],
            predicted_outcome_q: 1,
            uncertainty_q: 1,
            family: ActuatorFamily::Coordinated,
            readiness: SurvivalReadiness::Shadow,
            bronze_advisory: true,
            component_evidence: Vec::new(),
            whole_strategy_gold: false,
        })
        .collect();
    SurvivalEvolutionPersisted {
        schema_version: 1,
        episodes,
        strategies,
        ..SurvivalEvolutionPersisted::default()
    }
}

#[test]
fn lifecycle_closes_after_stable_recovery_and_relapse_returns_to_active() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();

    assert_eq!(
        engine.observe(&snapshot, 0, &[], 30.0).status.lifecycle,
        SurvivalLifecycle::Idle
    );
    assert_eq!(
        engine
            .observe(&snapshot, 1, &[signal(IncidentKind::Memory, 1)], 30.0)
            .status
            .lifecycle,
        SurvivalLifecycle::Active
    );
    assert_eq!(
        engine.observe(&snapshot, 2, &[], 30.0).status.lifecycle,
        SurvivalLifecycle::Recovering
    );
    assert_eq!(
        engine
            .observe(&snapshot, 3, &[signal(IncidentKind::Stutter, 3)], 30.0)
            .status
            .lifecycle,
        SurvivalLifecycle::Active
    );
    assert_eq!(
        engine.observe(&snapshot, 4, &[], 30.0).status.lifecycle,
        SurvivalLifecycle::Recovering
    );
    assert_eq!(
        engine
            .observe(&snapshot, 4 + RECOVERY_MS, &[], 30.0)
            .status
            .lifecycle,
        SurvivalLifecycle::Idle
    );

    let episode = engine.episodes().back().unwrap();
    assert_eq!(episode.closure, Some(EpisodeClosure::Closed));
    assert_eq!(episode.fingerprint.kind, IncidentKind::Composite);
}

#[test]
fn health_regression_resets_warmup_without_censoring_the_active_episode() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    engine.observe_at_cycle_with_health(
        &snapshot,
        10,
        100,
        &[signal(IncidentKind::Memory, 100)],
        30.0,
        Some(health(0)),
    );

    let observation = engine.observe_at_cycle_with_health(
        &snapshot,
        11,
        101,
        &[signal(IncidentKind::Memory, 101)],
        30.0,
        Some(health(1)),
    );

    assert_eq!(
        observation.status.blocker,
        SurvivalBlocker::HealthRegression
    );
    assert_eq!(observation.status.readiness, SurvivalReadiness::Shadow);
    assert_eq!(observation.status.health_regressions_total, 1);
    let active = engine.active_episode().expect("episode remains active");
    assert!(!active.authority_eligible);
    assert_eq!(active.closure, None);
}

#[test]
fn health_regression_on_incident_onset_keeps_the_new_episode_descriptive() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    engine.observe_at_cycle_with_health(&snapshot, 1, 100, &[], 30.0, Some(health(0)));

    engine.observe_at_cycle_with_health(
        &snapshot,
        2,
        101,
        &[signal(IncidentKind::Memory, 101)],
        30.0,
        Some(health(1)),
    );

    let active = engine.active_episode().expect("new incident is retained");
    assert!(!active.authority_eligible);
    assert_eq!(active.health_at_start, Some(health(1)));
    assert_eq!(active.closure, None);
}

#[test]
fn health_counter_decrease_rebaselines_without_claiming_a_recovery() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    engine.observe_at_cycle_with_health(&snapshot, 1, 1, &[], 30.0, Some(health(2)));
    let observation =
        engine.observe_at_cycle_with_health(&snapshot, 2, 2, &[], 30.0, Some(health(1)));

    assert_eq!(observation.status.health_regressions_total, 0);
    assert_ne!(
        observation.status.blocker,
        SurvivalBlocker::HealthRegression
    );
    assert_eq!(observation.status.readiness, SurvivalReadiness::Shadow);
}

#[test]
fn intent_keeps_a_single_source_and_exact_post_onset_recurrence() {
    let identity = world(1).identity;
    let intent = SurvivalStrategyIntent {
        strategy_id: 7,
        generation: 3,
        identity,
        context_match_q: 9_000,
        source_episode_id: Some(11),
        recurrence_episode_id: 13,
        strategy_uncertainty_q: 1_200,
        permitted_steps: vec![safe_step(SafeActionClass::InteractionQos)],
        bronze_advisory: true,
    };

    assert_eq!(intent.source_episode_id, Some(11));
    assert_eq!(intent.recurrence_episode_id, 13);
    assert_eq!(intent.strategy_uncertainty_q, 1_200);

    let multi_source = SurvivalStrategyIntent {
        source_episode_id: None,
        ..intent
    };
    assert_eq!(multi_source.source_episode_id, None);
}

#[test]
fn support_aware_projection_keeps_only_current_unexpired_provenance() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        10,
        10,
        &[signal(IncidentKind::Memory, 10)],
    );
    let recurrence_episode_id = engine.active_episode().unwrap().id;
    let tag = support_tag(
        &snapshot,
        engine.generation(),
        7,
        11,
        recurrence_episode_id,
        10,
        12,
    );
    assert!(engine.attach_projected_decisions(
        snapshot.identity,
        engine.generation(),
        12,
        [ProjectedDecision {
            decision_id: DecisionId(71),
            disposition: DecisionDisposition::Applied,
            authority_eligible: true,
            proposed_cycle: 10,
            observed_cycle: 10,
            observed_mono_ms: 0,
            survival_support: Some(tag.clone()),
        }],
    ));
    let decision = &engine.active_episode().unwrap().decisions[0];
    assert_eq!(decision.survival_support.as_ref(), Some(&tag));
    assert!(decision.authority_eligible);

    let expired = SurvivalSupportTag {
        valid_through_cycle: 9,
        ..tag.clone()
    };
    let wrong_identity = SurvivalSupportTag {
        daemon_epoch: snapshot.identity.daemon_epoch + 1,
        ..tag
    };
    assert!(engine.attach_projected_decisions(
        snapshot.identity,
        engine.generation(),
        12,
        [
            ProjectedDecision {
                decision_id: DecisionId(72),
                disposition: DecisionDisposition::Applied,
                authority_eligible: true,
                proposed_cycle: 10,
                observed_cycle: 10,
                observed_mono_ms: 0,
                survival_support: Some(expired),
            },
            ProjectedDecision {
                decision_id: DecisionId(73),
                disposition: DecisionDisposition::Applied,
                authority_eligible: true,
                proposed_cycle: 10,
                observed_cycle: 10,
                observed_mono_ms: 0,
                survival_support: Some(wrong_identity),
            },
        ],
    ));
    assert!(engine
        .active_episode()
        .unwrap()
        .decisions
        .iter()
        .filter(|decision| decision.decision_id != DecisionId(71))
        .all(|decision| decision.survival_support.is_none()));
}

#[test]
fn support_aware_projection_keeps_async_terminal_receipts_after_advice_ttl() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        10,
        10,
        &[signal(IncidentKind::Memory, 10)],
    );
    let recurrence_episode_id = engine.active_episode().unwrap().id;
    // The original admission is on cycle 10; a lease can resolve later.
    observe_at_cycle(
        &mut engine,
        &snapshot,
        50,
        50,
        &[signal(IncidentKind::Memory, 50)],
    );
    let tag = support_tag(
        &snapshot,
        engine.generation(),
        7,
        11,
        recurrence_episode_id,
        10,
        10,
    );

    assert!(engine.attach_projected_decisions(
        snapshot.identity,
        engine.generation(),
        50,
        [ProjectedDecision {
            decision_id: DecisionId(75),
            disposition: DecisionDisposition::Reverted,
            authority_eligible: false,
            proposed_cycle: 10,
            observed_cycle: 50,
            observed_mono_ms: 0,
            survival_support: Some(tag.clone()),
        }],
    ));
    let decision = engine
        .active_episode()
        .unwrap()
        .decisions
        .iter()
        .find(|decision| decision.decision_id == DecisionId(75))
        .expect("late receipt remains attributed");
    assert_eq!(decision.survival_support.as_ref(), Some(&tag));
    assert!(!decision.authority_eligible);
}

#[test]
fn schema_v1_restores_only_descriptive_survival_history() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        10,
        10,
        &[signal(IncidentKind::Memory, 10)],
    );
    let recurrence_episode_id = engine.active_episode().unwrap().id;
    assert!(engine.attach_projected_decisions(
        snapshot.identity,
        engine.generation(),
        12,
        [ProjectedDecision {
            decision_id: DecisionId(74),
            disposition: DecisionDisposition::Applied,
            authority_eligible: true,
            proposed_cycle: 10,
            observed_cycle: 11,
            observed_mono_ms: 0,
            survival_support: Some(support_tag(
                &snapshot,
                engine.generation(),
                7,
                11,
                recurrence_episode_id,
                10,
                12,
            )),
        }],
    ));
    engine.observe_at_cycle(&snapshot, 11, 11, &[], 30.0);
    engine.observe_at_cycle(&snapshot, 12, 30_011, &[], 30.0);

    let mut legacy = engine.persisted_state();
    legacy.schema_version = 1;
    let restored = sanitize_persisted_state(legacy).expect("v1 remains readable");
    assert_eq!(restored.schema_version, SURVIVAL_SCHEMA_VERSION);
    assert!(restored
        .episodes
        .iter()
        .all(|episode| !episode.authority_eligible));
    assert!(restored
        .episodes
        .iter()
        .flat_map(|episode| &episode.decisions)
        .all(|decision| { !decision.authority_eligible && decision.survival_support.is_none() }));
    let json = serde_json::to_string(&restored)
        .unwrap()
        .to_ascii_lowercase();
    for forbidden in ["pid", "name", "target", "title", "path", "url", "content"] {
        assert!(
            !json.contains(forbidden),
            "persisted state leaked {forbidden}"
        );
    }
}

#[test]
fn recovery_summary_tracks_relapse_and_keeps_missing_health_descriptive() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    let baseline = health(0);
    engine.observe_at_cycle_with_health(
        &snapshot,
        10,
        100,
        &[signal(IncidentKind::Memory, 100)],
        30.0,
        Some(baseline),
    );
    engine.observe_at_cycle_with_health(&snapshot, 11, 200, &[], 30.0, Some(baseline));
    engine.observe_at_cycle_with_health(
        &snapshot,
        12,
        300,
        &[signal(IncidentKind::Stutter, 300)],
        30.0,
        Some(baseline),
    );
    engine.observe_at_cycle_with_health(&snapshot, 13, 400, &[], 30.0, Some(baseline));
    engine.observe_at_cycle_with_health(
        &snapshot,
        14,
        400 + RECOVERY_MS,
        &[],
        30.0,
        Some(baseline),
    );

    let episode = engine.episodes().back().expect("closed episode");
    assert_eq!(episode.recovery_started_mono_ms, Some(400));
    assert_eq!(episode.relapse_count, 1);
    assert_eq!(episode.health_at_start, Some(baseline));
    assert_eq!(episode.health_at_close, Some(baseline));
    let summary = episode.recovery_summary.expect("recovery summary");
    assert!(summary.authoritative);
    assert_eq!(summary.time_to_stable_ms, 300);
    assert_eq!(summary.relapse_count, 1);
    assert!(!summary.closed_cleanly);
    assert_eq!(engine.status().recovery_summaries_total, 1);

    let mut legacy = episode.clone();
    legacy.health_at_start = None;
    legacy.health_at_close = None;
    let legacy_summary =
        apollo_engine::engine::survival_evolution::SurvivalRecoverySummary::from_episode(&legacy)
            .expect("descriptive legacy summary");
    assert!(!legacy_summary.authoritative);
}

#[test]
fn recovery_summary_excludes_prebuffer_frames_from_severity_auc() {
    let baseline = health(0);
    let episode = SurvivalEpisode {
        closed_identity: None,
        id: 1,
        fingerprint: IncidentFingerprint {
            kind: IncidentKind::Memory,
            workload_hash: 11,
            feature_digest_q: 1,
        },
        capture_started_cycle: 9,
        incident_started_cycle: 10,
        last_observed_cycle: 11,
        closed_cycle: Some(12),
        simulation_outcome: Default::default(),
        authority_eligible: true,
        health_at_start: Some(baseline),
        health_at_close: Some(baseline),
        recovery_started_mono_ms: Some(200),
        relapse_count: 0,
        started_mono_ms: 100,
        closed_mono_ms: Some(300),
        peak_severity_q: 10_000,
        frames: vec![
            SurvivalFrame {
                capture_cycle: 9,
                monotonic_ms: 10,
                incident_mask: 0,
                peak_severity_q: 10_000,
                workload_hash: 11,
                feature_digest_q: 1,
            },
            SurvivalFrame {
                capture_cycle: 10,
                monotonic_ms: 100,
                incident_mask: 1,
                peak_severity_q: 100,
                workload_hash: 11,
                feature_digest_q: 1,
            },
            SurvivalFrame {
                capture_cycle: 11,
                monotonic_ms: 200,
                incident_mask: 0,
                peak_severity_q: 50,
                workload_hash: 11,
                feature_digest_q: 1,
            },
        ],
        decisions: Vec::new(),
        model_advice: None,
        recovery_summary: None,
        closure: Some(EpisodeClosure::Closed),
    };

    let summary =
        apollo_engine::engine::survival_evolution::SurvivalRecoverySummary::from_episode(&episode)
            .expect("summary");
    assert_eq!(summary.severity_auc_q_ms, 10_000);
    assert_eq!(summary.peak_severity_q, 100);
    assert!(summary.closed_cleanly);

    let single_frame = SurvivalEpisode {
        closed_identity: None,
        capture_started_cycle: 10,
        incident_started_cycle: 10,
        last_observed_cycle: 10,
        closed_cycle: Some(12),
        recovery_started_mono_ms: Some(160),
        started_mono_ms: 100,
        closed_mono_ms: Some(300),
        peak_severity_q: 100,
        frames: vec![episode.frames[1].clone()],
        ..episode
    };
    let single_summary =
        apollo_engine::engine::survival_evolution::SurvivalRecoverySummary::from_episode(
            &single_frame,
        )
        .expect("single incident frame summary");
    assert_eq!(single_summary.severity_auc_q_ms, 6_000);
}

#[test]
fn simultaneous_signals_merge_into_a_composite_episode() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    engine.observe(
        &snapshot,
        100,
        &[
            signal(IncidentKind::Memory, 100),
            signal(IncidentKind::Media, 100),
        ],
        20.0,
    );

    assert_eq!(
        engine.active_episode().unwrap().fingerprint.kind,
        IncidentKind::Composite
    );
}

#[test]
fn timeout_and_invalidation_censor_active_work_and_advance_generation() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    let initial_generation = engine.generation();
    engine.observe(&snapshot, 0, &[signal(IncidentKind::Thermal, 0)], 30.0);
    engine.observe(&snapshot, 900_001, &[], 30.0);
    assert_eq!(
        engine.episodes().back().unwrap().closure,
        Some(EpisodeClosure::Censored(CensorReason::Timeout))
    );

    engine.observe(
        &snapshot,
        900_002,
        &[signal(IncidentKind::Gpu, 900_002)],
        30.0,
    );
    engine.invalidate(CensorReason::CapabilityBoundary);
    assert_eq!(engine.generation(), initial_generation + 1);
    assert_eq!(
        engine.episodes().back().unwrap().closure,
        Some(EpisodeClosure::Censored(CensorReason::CapabilityBoundary))
    );
    assert_eq!(engine.status().lifecycle, SurvivalLifecycle::Idle);
}

#[test]
fn authoritative_identity_boundaries_censor_active_work_and_clear_optional_state() {
    let snapshot = world(1);
    for reason in [
        CensorReason::DaemonBoundary,
        CensorReason::CapabilityBoundary,
        CensorReason::SessionBoundary,
    ] {
        let mut engine = SurvivalEvolutionEngine::new();
        close_memory_episode(&mut engine, &snapshot);
        assert!(engine.pending_simulation_episode_id().is_some());
        let request = engine
            .take_simulation_request(
                &snapshot,
                RECOVERY_MS + 2,
                RECOVERY_MS + 10_000,
                &[safe_step(SafeActionClass::ReduceSpeculation)],
            )
            .expect("closed episode should create bounded optional work");
        assert!(engine.has_in_flight_simulation());
        assert_eq!(request.generation, engine.generation());

        engine.observe(
            &snapshot,
            RECOVERY_MS + 3,
            &[signal(IncidentKind::Memory, RECOVERY_MS + 3)],
            30.0,
        );
        assert_eq!(engine.status().lifecycle, SurvivalLifecycle::Active);
        let generation = engine.generation();

        let mut boundary = snapshot.clone();
        match reason {
            CensorReason::DaemonBoundary => boundary.identity.daemon_epoch += 1,
            CensorReason::CapabilityBoundary => boundary.identity.capability_revision += 1,
            CensorReason::SessionBoundary => boundary.identity.session_revision += 1,
            _ => unreachable!("only authoritative boundary reasons are covered"),
        }
        boundary.identity.revision += 1;
        engine.observe(&boundary, RECOVERY_MS + 4, &[], 30.0);

        assert_eq!(engine.generation(), generation + 1);
        assert_eq!(engine.status().lifecycle, SurvivalLifecycle::Idle);
        assert_eq!(
            engine.episodes().back().unwrap().closure,
            Some(EpisodeClosure::Censored(reason))
        );
        assert!(engine.pending_simulation_episode_id().is_none());
        assert!(!engine.has_in_flight_simulation());
    }
}

#[test]
fn kill_or_sleep_take_precedence_over_a_simultaneous_context_boundary() {
    let snapshot = world(1);
    for reason in [CensorReason::KillSwitch, CensorReason::Sleep] {
        let mut engine = SurvivalEvolutionEngine::new();
        engine.observe(&snapshot, 1, &[signal(IncidentKind::Memory, 1)], 30.0);
        let generation = engine.generation();

        let mut paused = snapshot.clone();
        paused.identity.capability_revision += 1;
        match reason {
            CensorReason::KillSwitch => paused.identity.kill_switch = true,
            CensorReason::Sleep => paused.identity.sleeping = true,
            _ => unreachable!("only operator boundaries are covered"),
        }
        engine.observe(&paused, 2, &[], 30.0);

        assert_eq!(engine.generation(), generation + 1);
        assert_eq!(
            engine.episodes().back().unwrap().closure,
            Some(EpisodeClosure::Censored(reason))
        );
    }
}

#[test]
fn ordinary_revision_and_workload_change_preserve_incident_but_drop_stale_prearm() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let episode_id = engine.episodes().back().unwrap().id;
    assert!(engine
        .simulate_closed_episode(
            snapshot.identity,
            engine.generation(),
            episode_id,
            &[safe_step(SafeActionClass::CancelOptionalCompute)],
        )
        .is_some());

    for cycle in 4..=503 {
        engine.observe_at_cycle(&snapshot, cycle, cycle * 2_000, &[], 40.0);
    }
    let active = engine.observe_at_cycle(
        &snapshot,
        504,
        1_010_000,
        &[signal(IncidentKind::Memory, 1_010_000)],
        40.0,
    );
    assert!(active.prearm_intent.is_some());
    let generation = engine.generation();

    let revised = world(2);
    let recovering = engine.observe_at_cycle(&revised, 505, 1_010_001, &[], 40.0);
    assert_eq!(recovering.status.lifecycle, SurvivalLifecycle::Recovering);
    assert!(recovering.prearm_intent.is_some());
    assert_eq!(engine.generation(), generation);
    assert!(engine.active_episode().is_some());

    let mut changed_workload = world(3);
    changed_workload.identity.workload_id += 1;
    let stale = engine.observe_at_cycle(&changed_workload, 506, 1_010_002, &[], 40.0);
    assert_eq!(stale.status.lifecycle, SurvivalLifecycle::Recovering);
    assert!(stale.prearm_intent.is_none());
    assert_eq!(engine.generation(), generation);
    assert!(engine.active_episode().is_some());
}

#[test]
fn episode_and_frame_history_remain_bounded() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();

    for index in 0..(MAX_FRAMES as u64 + 20) {
        engine.observe(&snapshot, index, &[], 30.0);
    }
    assert!(engine.prehistory_len() <= MAX_FRAMES);

    let mut at_ms = 1_000_000;
    for _ in 0..(MAX_EPISODES + 4) {
        engine.observe(
            &snapshot,
            at_ms,
            &[signal(IncidentKind::Memory, at_ms)],
            30.0,
        );
        engine.observe(&snapshot, at_ms + 1, &[], 30.0);
        engine.observe(&snapshot, at_ms + 1 + RECOVERY_MS, &[], 30.0);
        at_ms += RECOVERY_MS + 2;
    }
    assert_eq!(engine.episodes().len(), MAX_EPISODES);
    assert!(engine
        .episodes()
        .iter()
        .all(|episode| episode.frames.len() <= MAX_FRAMES));
}

#[test]
fn persisted_state_is_private_and_rejects_oversized_payloads() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    engine.attach_decisions(
        snapshot.identity,
        engine.generation(),
        30_001,
        [(DecisionId(44), DecisionDisposition::Applied, true, 1, 2_000)],
    );

    let persisted = engine.persisted_state();
    let json = serde_json::to_string(&persisted)
        .unwrap()
        .to_ascii_lowercase();
    for forbidden in ["pid", "name", "target", "title", "path", "url", "content"] {
        assert!(
            !json.contains(forbidden),
            "persisted state leaked {forbidden}"
        );
    }
    assert!(serde_json::to_vec(&persisted).unwrap().len() <= MAX_PERSISTED_STATE_BYTES);

    let mut oversized = serde_json::to_vec(&persisted).unwrap();
    oversized.extend(std::iter::repeat_n(b' ', MAX_PERSISTED_STATE_BYTES));
    assert!(sanitize_persisted_json(&oversized).is_err());
}

#[test]
fn persisted_state_compacts_detail_deterministically_before_evicting_history() {
    let state = compactable_oversized_state();
    assert!(serde_json::to_vec(&state).unwrap().len() > MAX_PERSISTED_STATE_BYTES);

    let compacted = sanitize_persisted_state(state.clone()).expect("compactable state");
    let repeat = sanitize_persisted_state(state).expect("repeat compaction");

    assert_eq!(compacted, repeat);
    assert!(serde_json::to_vec_pretty(&compacted).unwrap().len() <= MAX_PERSISTED_STATE_BYTES);
    assert!(compacted.episodes.len() <= MAX_EPISODES);
    assert!(compacted.strategies.len() <= MAX_STRATEGIES);
    assert_eq!(
        compacted.episodes.last().map(|episode| episode.id),
        Some(MAX_EPISODES as u64)
    );
    for episode in &compacted.episodes {
        assert!(!episode.frames.is_empty());
        assert_eq!(
            episode.frames.first().unwrap().capture_cycle,
            episode.capture_started_cycle
        );
        assert_eq!(
            episode.frames.last().unwrap().capture_cycle,
            episode.last_observed_cycle
        );
    }
    let retained_ids: Vec<_> = compacted
        .episodes
        .iter()
        .map(|episode| episode.id)
        .collect();
    assert!(compacted.strategies.iter().all(|strategy| strategy
        .source_episode_ids
        .iter()
        .all(|source_id| retained_ids.contains(source_id))));
}

#[test]
fn stale_generation_or_identity_cannot_attach_decisions_or_simulate() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let episode_id = engine.episodes().back().unwrap().id;
    let generation = engine.generation();
    let mut stale = snapshot.identity;
    stale.revision += 1;

    assert!(!engine.attach_decisions(
        stale,
        generation,
        2_000,
        [(DecisionId(1), DecisionDisposition::Applied, true, 1, 2_000)],
    ));
    assert!(engine
        .simulate_closed_episode(
            stale,
            generation,
            episode_id,
            &[safe_step(SafeActionClass::TemporalBoost)]
        )
        .is_none());

    engine.invalidate(CensorReason::SessionBoundary);
    assert!(!engine.attach_decisions(
        snapshot.identity,
        generation,
        2_000,
        [(DecisionId(2), DecisionDisposition::Applied, true, 1, 2_000)],
    ));
}

#[test]
fn decision_attribution_is_cycle_bounded_descriptive_and_deduplicated() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        10,
        10,
        &[signal(IncidentKind::Memory, 10)],
    );
    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 30_011, &[]);

    let dispositions = [
        DecisionDisposition::Applied,
        DecisionDisposition::Blocked,
        DecisionDisposition::Failed,
        DecisionDisposition::NoOp,
        DecisionDisposition::Reverted,
        DecisionDisposition::Rejected,
        DecisionDisposition::Vetoed,
        DecisionDisposition::Expired,
    ];
    assert!(engine.attach_decisions(
        snapshot.identity,
        engine.generation(),
        12,
        dispositions
            .into_iter()
            .enumerate()
            .map(|(index, disposition)| (DecisionId(index as u64 + 1), disposition, true, 10, 12,)),
    ));
    assert!(engine.attach_decisions(
        snapshot.identity,
        engine.generation(),
        12,
        [(DecisionId(1), DecisionDisposition::Applied, true, 10, 12)],
    ));

    let decisions = &engine.episodes().back().unwrap().decisions;
    assert_eq!(decisions.len(), dispositions.len());
    assert_eq!(
        decisions
            .iter()
            .filter(|decision| decision.authority_eligible)
            .map(|decision| decision.disposition)
            .collect::<Vec<_>>(),
        vec![DecisionDisposition::Applied]
    );
    assert!(decisions
        .iter()
        .all(|decision| decision.proposed_cycle == 10));
    assert!(decisions
        .iter()
        .all(|decision| decision.observed_cycle == 12));
}

#[test]
fn decision_attribution_rejects_invalid_cycle_timing_and_settled_projection() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        10,
        10,
        &[signal(IncidentKind::Memory, 10)],
    );
    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 30_011, &[]);

    assert!(engine.attach_decisions(
        snapshot.identity,
        engine.generation(),
        12,
        [
            (DecisionId(1), DecisionDisposition::Applied, true, 0, 12),
            (DecisionId(2), DecisionDisposition::Applied, true, 10, 0),
            (DecisionId(3), DecisionDisposition::Applied, true, 10, 13),
            (DecisionId(4), DecisionDisposition::Applied, true, 13, 12),
            (DecisionId(5), DecisionDisposition::Settled, true, 10, 12),
        ],
    ));
    assert!(engine.episodes().back().unwrap().decisions.is_empty());
}

#[test]
fn attribution_uses_one_cycle_late_closed_window_but_rejects_adjacent_ambiguity() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        10,
        10,
        &[signal(IncidentKind::Memory, 10)],
    );
    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 30_011, &[]);
    let first_id = engine.episodes().back().unwrap().id;

    assert!(engine.attach_decisions(
        snapshot.identity,
        engine.generation(),
        13,
        [(DecisionId(1), DecisionDisposition::Applied, true, 10, 13)],
    ));
    assert_eq!(engine.episodes().back().unwrap().decisions.len(), 1);

    observe_at_cycle(
        &mut engine,
        &snapshot,
        13,
        30_012,
        &[signal(IncidentKind::Stutter, 30_012)],
    );
    assert!(engine.attach_decisions(
        snapshot.identity,
        engine.generation(),
        13,
        [(DecisionId(2), DecisionDisposition::Applied, true, 10, 13)],
    ));
    assert_eq!(
        engine
            .episodes()
            .iter()
            .find(|episode| episode.id == first_id)
            .unwrap()
            .decisions
            .len(),
        1
    );
    assert!(engine.active_episode().unwrap().decisions.is_empty());

    observe_at_cycle(
        &mut engine,
        &snapshot,
        14,
        30_013,
        &[signal(IncidentKind::Stutter, 30_013)],
    );
    assert!(engine.attach_decisions(
        snapshot.identity,
        engine.generation(),
        14,
        [(DecisionId(3), DecisionDisposition::Applied, true, 13, 14)],
    ));
    assert_eq!(engine.active_episode().unwrap().decisions.len(), 1);
    assert!(engine.attach_decisions(
        snapshot.identity,
        engine.generation(),
        14,
        [(DecisionId(1), DecisionDisposition::Applied, true, 13, 14)],
    ));
    assert_eq!(engine.active_episode().unwrap().decisions.len(), 1);
}

#[test]
fn legacy_cycleless_state_stays_descriptive_after_restore() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let mut persisted = engine.persisted_state();
    let episode = &mut persisted.episodes[0];
    episode.authority_eligible = true;
    episode.capture_started_cycle = 7;
    episode.incident_started_cycle = 8;
    episode.last_observed_cycle = 9;
    episode.closed_cycle = Some(9);
    let mut json = serde_json::to_value(persisted).unwrap();
    let episode_json = json["episodes"][0].as_object_mut().unwrap();
    for field in [
        "authority_eligible",
        "capture_started_cycle",
        "incident_started_cycle",
        "last_observed_cycle",
        "closed_cycle",
    ] {
        episode_json.remove(field);
    }

    let restored =
        SurvivalEvolutionEngine::from_persisted(serde_json::from_value(json).unwrap()).unwrap();
    let episode = restored.episodes().back().unwrap();
    assert!(!episode.authority_eligible);
    assert_eq!(episode.capture_started_cycle, 0);
    assert_eq!(episode.closed_cycle, None);
}

#[test]
fn episode_authority_gate_keeps_applied_ledger_outcome_descriptive() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        10,
        10,
        &[signal(IncidentKind::Memory, 10)],
    );
    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 30_011, &[]);
    let mut persisted = engine.persisted_state();
    persisted.episodes[0].authority_eligible = false;
    let mut restored = SurvivalEvolutionEngine::from_persisted(persisted).unwrap();
    observe_at_cycle(&mut restored, &snapshot, 13, 30_012, &[]);

    assert!(restored.attach_decisions(
        snapshot.identity,
        restored.generation(),
        13,
        [(DecisionId(88), DecisionDisposition::Applied, true, 10, 13)],
    ));
    let decision = restored
        .episodes()
        .back()
        .unwrap()
        .decisions
        .last()
        .unwrap();
    assert!(!decision.authority_eligible);
}

#[test]
fn simulation_result_from_the_next_matching_revision_is_still_admissible() {
    let initial = world(1);
    let current = world(2);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &initial);
    let request = engine
        .take_simulation_request(
            &initial,
            40_000,
            41_000,
            &[safe_step(SafeActionClass::TemporalBoost)],
        )
        .unwrap();
    let result = simulate_request(&request);

    engine.observe(&current, 40_001, &[], 30.0);
    assert!(engine.accept_simulation_result(&current, 40_002, result));
}

#[test]
fn model_advice_is_numeric_bounded_private_and_neutral_when_sources_are_missing() {
    let (mut engine, snapshot) = active_engine_with_advice_window();
    let mut advice = active_model_advice(&engine, &snapshot, 10, 10);
    advice.available_source_mask = u16::MAX;
    let slot = advice.action_mut(SafeActionClass::InteractionQos);
    slot.source_mask = u16::MAX;
    slot.world_utility_q = i16::MAX;
    slot.world_quality_q = u16::MAX;
    slot.causal_confidence_q = u16::MAX;
    slot.gpu_tiebreak_q = i8::MAX;
    slot.mpc_compatibility_q = i8::MIN;
    slot.markov_transition_q = u16::MAX;
    advice.global_nars_drift_q = u16::MAX;

    assert!(engine.attach_model_advice(advice));
    let advice = engine
        .active_episode()
        .unwrap()
        .model_advice
        .as_ref()
        .unwrap();
    assert!(advice.serialized_len() <= MAX_SURVIVAL_MODEL_ADVICE_BYTES);
    assert!(std::mem::size_of::<SurvivalModelAdvice>() <= MAX_SURVIVAL_MODEL_ADVICE_BYTES);
    assert!(advice.actions.iter().all(|slot| {
        slot.source_mask
            <= SURVIVAL_MODEL_SOURCE_WORLD
                | SURVIVAL_MODEL_SOURCE_CAUSAL
                | SURVIVAL_MODEL_SOURCE_GPU
                | SURVIVAL_MODEL_SOURCE_MPC
                | SURVIVAL_MODEL_SOURCE_MARKOV
                | SURVIVAL_MODEL_SOURCE_NARS
            && (-10_000..=10_000).contains(&slot.world_utility_q)
            && slot.world_quality_q <= 10_000
            && slot.causal_confidence_q <= 10_000
            && (-1..=1).contains(&slot.gpu_tiebreak_q)
            && (-1..=1).contains(&slot.mpc_compatibility_q)
            && slot.markov_transition_q <= 10_000
    }));
    let json = serde_json::to_string(advice).unwrap().to_ascii_lowercase();
    for forbidden in ["pid", "name", "target", "title", "path", "url", "content"] {
        assert!(!json.contains(forbidden), "model advice leaked {forbidden}");
    }
}

#[test]
fn model_advice_requires_the_exact_active_episode_identity_and_generation() {
    let (mut engine, snapshot) = active_engine_with_advice_window();
    let advice = active_model_advice(&engine, &snapshot, 10, 10);
    let mut stale_generation = advice.clone();
    stale_generation.generation += 1;
    assert!(!engine.attach_model_advice(stale_generation));

    let mut stale_episode = advice.clone();
    stale_episode.episode_id += 1;
    assert!(!engine.attach_model_advice(stale_episode));

    let mut stale_identity = advice.clone();
    stale_identity.identity.revision += 1;
    assert!(!engine.attach_model_advice(stale_identity));
    assert!(engine.attach_model_advice(advice));
}

#[test]
fn attached_model_advice_is_carried_to_requests_and_result_masks_are_recomputed() {
    let (mut engine, snapshot) = active_engine_with_advice_window();
    let mut advice = active_model_advice(&engine, &snapshot, 10, 10);
    advice.available_source_mask = SURVIVAL_MODEL_SOURCE_WORLD
        | SURVIVAL_MODEL_SOURCE_CAUSAL
        | SURVIVAL_MODEL_SOURCE_GPU
        | SURVIVAL_MODEL_SOURCE_MPC
        | SURVIVAL_MODEL_SOURCE_MARKOV;
    let available_source_mask = advice.available_source_mask;
    let slot = advice.action_mut(SafeActionClass::InteractionQos);
    slot.source_mask = available_source_mask;
    slot.world_exact = true;
    slot.world_quality_q = 9_000;
    slot.world_utility_q = 10_000;
    slot.causal_confidence_q = 10_000;
    slot.gpu_tiebreak_q = 1;
    slot.mpc_compatibility_q = 1;
    slot.markov_transition_q = 10_000;
    assert!(engine.attach_model_advice(advice));

    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 30_011, &[]);
    let request = engine
        .take_simulation_request(
            &snapshot,
            30_012,
            40_000,
            &[
                StrategyStep::new(
                    SafeActionClass::InteractionQos,
                    StrategyTiming::Onset,
                    6_000,
                    2_000,
                ),
                safe_step(SafeActionClass::ReduceSpeculation),
            ],
        )
        .unwrap();
    assert!(request.model_advice.is_some());
    assert_ne!(request.advice_digest, 0);
    assert_eq!(
        request.available_source_mask,
        request.model_advice.as_ref().unwrap().available_source_mask
    );

    let first = simulate_request(&request);
    let second = simulate_request(&request);
    assert_eq!(first, second);
    assert_eq!(first.advice_digest, request.advice_digest);
    assert_eq!(first.available_source_mask, request.available_source_mask);
    assert!(first.consumed_source_mask & SURVIVAL_MODEL_SOURCE_WORLD != 0);
    assert!(first.consumed_source_mask & SURVIVAL_MODEL_SOURCE_CAUSAL != 0);
    assert_eq!(
        first.decisive_source_mask & !first.available_source_mask,
        0,
        "only available sources may be reported decisive"
    );

    let mut forged = first.clone();
    forged.consumed_source_mask ^= SURVIVAL_MODEL_SOURCE_WORLD;
    assert!(!engine.accept_simulation_result(&snapshot, 30_013, forged));
}

#[test]
fn exact_world_veto_is_ablated_but_high_nars_drift_downgrades_it_to_opposition() {
    let (mut engine, snapshot) = active_engine_with_advice_window();
    let mut advice = active_model_advice(&engine, &snapshot, 10, 10);
    advice.available_source_mask = SURVIVAL_MODEL_SOURCE_WORLD;
    let slot = advice.action_mut(SafeActionClass::InteractionQos);
    slot.source_mask = SURVIVAL_MODEL_SOURCE_WORLD;
    slot.world_exact = true;
    slot.world_quality_q = 9_000;
    slot.world_utility_q = -10_000;
    slot.world_veto = true;
    assert!(engine.attach_model_advice(advice));
    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 30_011, &[]);
    let request = engine
        .take_simulation_request(
            &snapshot,
            30_012,
            40_000,
            &[StrategyStep::new(
                SafeActionClass::InteractionQos,
                StrategyTiming::Onset,
                6_000,
                2_000,
            )],
        )
        .unwrap();
    let vetoed = simulate_request(&request);
    assert!(vetoed.steps.is_empty());
    assert_eq!(vetoed.decisive_source_mask, SURVIVAL_MODEL_SOURCE_WORLD);

    let (mut drifted, snapshot) = active_engine_with_advice_window();
    let mut advice = active_model_advice(&drifted, &snapshot, 10, 10);
    advice.available_source_mask = SURVIVAL_MODEL_SOURCE_WORLD | SURVIVAL_MODEL_SOURCE_NARS;
    advice.global_nars_drift_q = 9_000;
    let slot = advice.action_mut(SafeActionClass::InteractionQos);
    slot.source_mask = SURVIVAL_MODEL_SOURCE_WORLD;
    slot.world_exact = true;
    slot.world_quality_q = 9_000;
    slot.world_utility_q = -10_000;
    slot.world_veto = true;
    assert!(drifted.attach_model_advice(advice));
    observe_at_cycle(&mut drifted, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut drifted, &snapshot, 12, 30_011, &[]);
    let request = drifted
        .take_simulation_request(
            &snapshot,
            30_012,
            40_000,
            &[StrategyStep::new(
                SafeActionClass::InteractionQos,
                StrategyTiming::Onset,
                6_000,
                2_000,
            )],
        )
        .unwrap();
    let opposed = simulate_request(&request);
    assert!(!opposed.steps.is_empty());
    assert!(opposed.uncertainty_q > vetoed.uncertainty_q);
}

#[test]
fn absent_model_evidence_is_exactly_neutral_to_the_cpu_oracle() {
    let (mut baseline, snapshot) = active_engine_with_advice_window();
    let (mut advised, _) = active_engine_with_advice_window();
    let advice = active_model_advice(&advised, &snapshot, 10, 10);
    assert_eq!(advice.available_source_mask, 0);
    assert!(advised.attach_model_advice(advice));

    for engine in [&mut baseline, &mut advised] {
        observe_at_cycle(engine, &snapshot, 11, 11, &[]);
        observe_at_cycle(engine, &snapshot, 12, 30_011, &[]);
    }
    let candidates = [
        StrategyStep::new(
            SafeActionClass::InteractionQos,
            StrategyTiming::Onset,
            6_000,
            2_000,
        ),
        safe_step(SafeActionClass::ReduceSpeculation),
    ];
    let baseline_request = baseline
        .take_simulation_request(&snapshot, 30_012, 40_000, &candidates)
        .unwrap();
    let advised_request = advised
        .take_simulation_request(&snapshot, 30_012, 40_000, &candidates)
        .unwrap();

    let baseline_result = simulate_request(&baseline_request);
    let advised_result = simulate_request(&advised_request);
    assert_eq!(advised_result.available_source_mask, 0);
    assert_eq!(advised_result.consumed_source_mask, 0);
    assert_eq!(advised_result.decisive_source_mask, 0);
    assert_eq!(advised_result.steps, baseline_result.steps);
    assert_eq!(
        advised_result.predicted_outcome_q,
        baseline_result.predicted_outcome_q
    );
    assert_eq!(advised_result.uncertainty_q, baseline_result.uncertainty_q);
    assert_eq!(
        advised_result.explored_candidates,
        baseline_result.explored_candidates
    );
}

#[test]
fn decisive_mask_omits_sources_when_bounded_ablation_keeps_the_winner() {
    let (mut engine, snapshot) = active_engine_with_advice_window();
    let mut advice = active_model_advice(&engine, &snapshot, 10, 10);
    advice.available_source_mask = SURVIVAL_MODEL_SOURCE_CAUSAL;
    let slot = advice.action_mut(SafeActionClass::InteractionQos);
    slot.source_mask = SURVIVAL_MODEL_SOURCE_CAUSAL;
    slot.causal_confidence_q = 10_000;
    assert!(engine.attach_model_advice(advice));
    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 30_011, &[]);
    let request = engine
        .take_simulation_request(
            &snapshot,
            30_012,
            40_000,
            &[StrategyStep::new(
                SafeActionClass::InteractionQos,
                StrategyTiming::Onset,
                6_000,
                2_000,
            )],
        )
        .unwrap();

    let result = simulate_request(&request);
    assert!(result.consumed_source_mask & SURVIVAL_MODEL_SOURCE_CAUSAL != 0);
    assert_eq!(result.decisive_source_mask, 0);
}

#[test]
fn gpu_advice_is_a_bounded_bronze_tiebreak_without_catalog_or_authority() {
    let (mut baseline, snapshot) = active_engine_with_advice_window();
    let (mut gpu_engine, _) = active_engine_with_advice_window();
    let mut advice = active_model_advice(&gpu_engine, &snapshot, 10, 10);
    advice.available_source_mask = SURVIVAL_MODEL_SOURCE_GPU;
    for action in [
        SafeActionClass::InteractionQos,
        SafeActionClass::ReduceSpeculation,
    ] {
        let slot = advice.action_mut(action);
        slot.source_mask = SURVIVAL_MODEL_SOURCE_GPU;
        slot.gpu_tiebreak_q = 1;
    }
    assert!(gpu_engine.attach_model_advice(advice));

    for engine in [&mut baseline, &mut gpu_engine] {
        observe_at_cycle(engine, &snapshot, 11, 11, &[]);
        observe_at_cycle(engine, &snapshot, 12, 30_011, &[]);
    }
    let candidates = [
        StrategyStep::new(
            SafeActionClass::InteractionQos,
            StrategyTiming::Onset,
            6_000,
            2_000,
        ),
        safe_step(SafeActionClass::ReduceSpeculation),
    ];
    let baseline_request = baseline
        .take_simulation_request(&snapshot, 30_012, 40_000, &candidates)
        .unwrap();
    let gpu_request = gpu_engine
        .take_simulation_request(&snapshot, 30_012, 40_000, &candidates)
        .unwrap();
    let baseline_result = simulate_request(&baseline_request);
    let gpu_result = simulate_request(&gpu_request);

    assert_eq!(
        gpu_result.explored_candidates,
        baseline_result.explored_candidates
    );
    assert_eq!(gpu_result.steps, baseline_result.steps);
    assert_eq!(
        gpu_result.predicted_outcome_q,
        baseline_result.predicted_outcome_q.saturating_add(1)
    );
    assert_eq!(gpu_result.consumed_source_mask, SURVIVAL_MODEL_SOURCE_GPU);
    assert_eq!(gpu_result.decisive_source_mask, 0);
    assert!(gpu_result.bronze_advisory);
    assert!(gpu_engine.accept_simulation_result(&snapshot, 30_013, gpu_result));
    let strategy = gpu_engine.strategies().back().unwrap();
    assert!(strategy.bronze_advisory);
    assert_eq!(strategy.readiness, SurvivalReadiness::Shadow);
    assert_eq!(strategy.family, ActuatorFamily::Coordinated);
}

#[test]
fn strategy_family_mapping_and_legacy_json_defaults_remain_safe() {
    assert_eq!(
        safe_step(SafeActionClass::CancelOptionalCompute).original_family,
        None
    );
    assert_eq!(
        safe_step(SafeActionClass::InteractionQos).original_family,
        Some(ActuatorFamily::InteractionQos)
    );
    assert_eq!(
        safe_step(SafeActionClass::InteractiveIoRelease).original_family,
        Some(ActuatorFamily::IoShaping)
    );
    assert_eq!(
        safe_step(SafeActionClass::TemporalBoost).original_family,
        Some(ActuatorFamily::Boost)
    );

    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let episode_id = engine.episodes().back().unwrap().id;
    let strategy = engine
        .simulate_closed_episode(
            snapshot.identity,
            engine.generation(),
            episode_id,
            &[safe_step(SafeActionClass::TemporalBoost)],
        )
        .unwrap();
    assert_eq!(strategy.family, ActuatorFamily::Coordinated);

    let mut json = serde_json::to_value(engine.persisted_state()).unwrap();
    json["episodes"][0]
        .as_object_mut()
        .unwrap()
        .remove("model_advice");
    let strategy_json = json["strategies"][0].as_object_mut().unwrap();
    strategy_json.remove("family");
    strategy_json["steps"][0]
        .as_object_mut()
        .unwrap()
        .remove("original_family");
    let restored =
        SurvivalEvolutionEngine::from_persisted(serde_json::from_value(json).unwrap()).unwrap();
    assert!(restored.episodes().back().unwrap().model_advice.is_none());
    assert_eq!(
        restored.strategies().back().unwrap().family,
        ActuatorFamily::Coordinated
    );
    assert_eq!(
        restored.strategies().back().unwrap().steps[0].original_family,
        None
    );
}

#[test]
fn deterministic_beam_simulation_is_bounded_and_bronze_advisory_only() {
    let snapshot = world(1);
    let mut first = SurvivalEvolutionEngine::new();
    let mut second = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut first, &snapshot);
    close_memory_episode(&mut second, &snapshot);
    let candidates: Vec<_> = (0..(MAX_CANDIDATES + 12))
        .map(|index| {
            safe_step(match index % 6 {
                0 => SafeActionClass::CancelOptionalCompute,
                1 => SafeActionClass::ReduceSpeculation,
                2 => SafeActionClass::TuneBudget,
                3 => SafeActionClass::InteractionQos,
                4 => SafeActionClass::InteractiveIoRelease,
                _ => SafeActionClass::TemporalBoost,
            })
        })
        .collect();
    let first_id = first.episodes().back().unwrap().id;
    let second_id = second.episodes().back().unwrap().id;
    let first_result = first
        .simulate_closed_episode(snapshot.identity, first.generation(), first_id, &candidates)
        .unwrap();
    let second_result = second
        .simulate_closed_episode(
            snapshot.identity,
            second.generation(),
            second_id,
            &candidates,
        )
        .unwrap();

    assert_eq!(first_result, second_result);
    assert!(first_result.steps.len() <= SIMULATION_HORIZON);
    assert_eq!(first_result.readiness, SurvivalReadiness::Shadow);
    assert!(first_result.bronze_advisory);
    assert!(first.simulation_status().explored_candidates <= MAX_CANDIDATES);
    assert_eq!(first.simulation_status().beam_width, SIMULATION_BEAM_WIDTH);
}

#[test]
fn restore_censors_active_records_and_keeps_only_bounded_history_and_strategies() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let mut persisted = engine.persisted_state();
    persisted.episodes[0].closure = None;
    persisted.strategies = (0..(MAX_STRATEGIES + 3))
        .map(|index| {
            let mut strategy = engine
                .simulate_closed_episode(
                    snapshot.identity,
                    engine.generation(),
                    engine.episodes().back().unwrap().id,
                    &[safe_step(SafeActionClass::TemporalBoost)],
                )
                .unwrap();
            strategy.id = index as u64 + 1;
            strategy
        })
        .collect();

    let restored = SurvivalEvolutionEngine::from_persisted(persisted).unwrap();
    assert_eq!(restored.status().lifecycle, SurvivalLifecycle::Idle);
    assert_eq!(
        restored.episodes()[0].closure,
        Some(EpisodeClosure::Censored(CensorReason::RestoredActive))
    );
    assert_eq!(restored.strategies().len(), MAX_STRATEGIES);
}

#[test]
fn readiness_requires_healthy_cycles_duration_p95_and_regression_limit_before_prearm() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    assert_eq!(engine.status().readiness, SurvivalReadiness::Shadow);

    for cycle in 0..499 {
        engine.observe(&snapshot, cycle * 2_000, &[], 40.0);
    }
    assert_eq!(engine.status().readiness, SurvivalReadiness::Shadow);
    engine.observe(&snapshot, 15 * 60 * 1_000, &[], 40.0);
    assert_eq!(engine.status().readiness, SurvivalReadiness::Prearm);

    engine.observe(&snapshot, 15 * 60 * 1_000 + 1, &[], 44.1);
    assert_eq!(engine.status().readiness, SurvivalReadiness::Shadow);
}

#[test]
fn recognized_recurrence_keeps_prearm_advice_through_active_and_recovering() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        1,
        1,
        &[signal(IncidentKind::Memory, 1)],
    );
    observe_at_cycle(&mut engine, &snapshot, 2, 2, &[]);
    observe_at_cycle(&mut engine, &snapshot, 3, RECOVERY_MS + 2, &[]);
    let episode_id = engine.episodes().back().unwrap().id;
    assert!(engine
        .simulate_closed_episode(
            snapshot.identity,
            engine.generation(),
            episode_id,
            &[safe_step(SafeActionClass::CancelOptionalCompute)],
        )
        .is_some());

    for cycle in 4..=503 {
        engine.observe_at_cycle(&snapshot, cycle, cycle * 2_000, &[], 40.0);
    }
    assert_eq!(engine.status().readiness, SurvivalReadiness::Prearm);

    let active = engine.observe_at_cycle(
        &snapshot,
        504,
        1_010_000,
        &[signal(IncidentKind::Memory, 1_010_000)],
        40.0,
    );
    assert_eq!(active.status.lifecycle, SurvivalLifecycle::Active);
    assert!(active.prearm_intent.is_some());

    let recovering = engine.observe_at_cycle(&snapshot, 505, 1_010_001, &[], 40.0);
    assert_eq!(recovering.status.lifecycle, SurvivalLifecycle::Recovering);
    assert!(recovering.prearm_intent.is_some());
}

#[test]
fn pending_simulation_is_latest_wins_and_has_capacity_one() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let first_id = engine.episodes().back().unwrap().id;
    engine.observe(
        &snapshot,
        40_000,
        &[signal(IncidentKind::Stutter, 40_000)],
        30.0,
    );
    engine.observe(&snapshot, 40_001, &[], 30.0);
    engine.observe(&snapshot, 40_001 + RECOVERY_MS, &[], 30.0);
    let latest_id = engine.episodes().back().unwrap().id;

    assert_ne!(first_id, latest_id);
    assert_eq!(engine.pending_simulation_episode_id(), Some(latest_id));
    let request = engine
        .take_simulation_request(
            &snapshot,
            80_000,
            90_000,
            &[safe_step(SafeActionClass::TemporalBoost)],
        )
        .unwrap();
    assert_eq!(request.episode.id, latest_id);
    assert!(engine.pending_simulation_episode_id().is_none());
    assert!(engine
        .take_simulation_request(
            &snapshot,
            80_001,
            90_001,
            &[safe_step(SafeActionClass::TemporalBoost)],
        )
        .is_none());
}

#[test]
fn censored_or_invalidated_episodes_never_create_or_keep_optional_work() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    engine.observe(&snapshot, 0, &[signal(IncidentKind::Memory, 0)], 30.0);
    engine.invalidate(CensorReason::SessionBoundary);
    assert!(engine.pending_simulation_episode_id().is_none());

    engine.observe(&snapshot, 1, &[], 30.0);
    assert!(engine
        .take_simulation_request(
            &snapshot,
            2,
            10_000,
            &[safe_step(SafeActionClass::TemporalBoost)],
        )
        .is_none());

    close_memory_episode(&mut engine, &snapshot);
    assert!(engine.pending_simulation_episode_id().is_some());
    engine.invalidate(CensorReason::CapabilityBoundary);
    assert!(engine.pending_simulation_episode_id().is_none());
    assert!(!engine.has_in_flight_simulation());
}

#[test]
fn pure_simulation_is_deterministic_and_does_not_mutate_before_acceptance() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let request = engine
        .take_simulation_request(
            &snapshot,
            40_000,
            50_000,
            &[
                safe_step(SafeActionClass::TemporalBoost),
                safe_step(SafeActionClass::CancelOptionalCompute),
            ],
        )
        .unwrap();

    let first = simulate_request(&request);
    let second = simulate_request(&request);
    assert_eq!(first, second);
    assert_eq!(engine.strategies().len(), 0);
    assert_eq!(engine.status().simulations_completed, 0);
    assert!(engine.accept_simulation_result(&snapshot, 45_000, first));
    assert_eq!(engine.strategies().len(), 1);
    assert_eq!(engine.status().simulations_completed, 1);
}

#[test]
fn stale_deadline_or_incompatible_current_identity_result_is_rejected_without_learning() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let request = engine
        .take_simulation_request(
            &snapshot,
            40_000,
            40_001,
            &[safe_step(SafeActionClass::TemporalBoost)],
        )
        .unwrap();
    let mut result = simulate_request(&request);
    // The worker itself overran: it reports finishing at 40_002 against a
    // 40_001 deadline. This assertion used to be made with the *receive*
    // timestamp instead, which is a different claim - the 2026-09-09 audit
    // showed a search finishing in 20 ms being discarded because the daemon
    // loop took another half second to read the channel. An overrunning
    // worker is still refused; a late reader no longer counts as one.
    result.completed_mono_ms = 40_002;
    assert!(!engine.accept_simulation_result(&snapshot, 40_002, result));
    assert_eq!(engine.strategies().len(), 0);

    let mut incompatible_worlds = Vec::new();
    incompatible_worlds.push(world(4));
    let mut changed_process = world(2);
    changed_process.identity.process_revision += 1;
    incompatible_worlds.push(changed_process);
    let mut changed_session = world(2);
    changed_session.identity.session_revision += 1;
    incompatible_worlds.push(changed_session);
    let mut changed_capability = world(2);
    changed_capability.identity.capability_revision += 1;
    incompatible_worlds.push(changed_capability);

    for (index, current) in incompatible_worlds.into_iter().enumerate() {
        close_memory_episode(&mut engine, &snapshot);
        let request = engine
            .take_simulation_request(
                &snapshot,
                80_000 + index as u64 * 10_000,
                90_000 + index as u64 * 10_000,
                &[safe_step(SafeActionClass::TemporalBoost)],
            )
            .unwrap();
        let result = simulate_request(&request);
        assert!(!engine.accept_simulation_result(&current, 80_001 + index as u64 * 10_000, result));
    }
    assert_eq!(engine.strategies().len(), 0);
    assert!(engine.status().rejected_stale_results >= 5);
}

#[test]
fn pair_gold_validates_only_a_clean_exact_single_component_recurrence() {
    let snapshot = world(1);
    let mut engine = gold_engine(gold_state(&snapshot, false), &snapshot);

    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(41)),
        SurvivalGoldJoinOutcome::Validated
    );
    let strategy = engine.strategies().front().expect("strategy retained");
    assert_eq!(strategy.component_evidence.len(), 1);
    assert!(strategy.whole_strategy_gold);
    assert_eq!(engine.status().validated_components_total, 1);
    assert_eq!(engine.status().whole_strategy_gold_total, 1);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_301, gold_observation(41)),
        SurvivalGoldJoinOutcome::Rejected
    );
}

#[test]
fn pair_gold_rejects_wrong_origin_family_class_and_harmful_observations() {
    let snapshot = world(1);
    let cases = [
        {
            let mut observation = gold_observation(42);
            observation.treatment_decision_id = DecisionId(999);
            observation
        },
        {
            let mut observation = gold_observation(43);
            observation.origin_installation_id = 78;
            observation
        },
        {
            let mut observation = gold_observation(44);
            observation.family = ActuatorFamily::Boost;
            observation
        },
        {
            let mut observation = gold_observation(45);
            observation.action_class = ActionClass::Natural;
            observation
        },
        {
            let mut observation = gold_observation(46);
            observation.harmful = true;
            observation
        },
    ];
    for observation in cases {
        let mut engine = gold_engine(gold_state(&snapshot, false), &snapshot);
        assert_eq!(
            engine.join_pair_gold(InstallationId(77), 1_300, observation),
            SurvivalGoldJoinOutcome::Rejected
        );
    }
}

#[test]
fn pair_gold_waits_for_an_unprojected_active_receipt_but_rejects_unknown_closed_id() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();
    observe_at_cycle(
        &mut engine,
        &snapshot,
        10,
        10,
        &[signal(IncidentKind::Memory, 10)],
    );
    let mut in_window = gold_observation(46);
    in_window.observed_cycle = 10;
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, in_window),
        SurvivalGoldJoinOutcome::Pending
    );
    let mut stale = gold_observation(47);
    stale.observed_cycle = 9;
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, stale),
        SurvivalGoldJoinOutcome::Rejected
    );
    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 11 + RECOVERY_MS, &[]);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, in_window),
        SurvivalGoldJoinOutcome::Rejected
    );
}

#[test]
fn pair_gold_rejects_censored_health_regressed_insufficient_or_zero_baseline_recovery() {
    let snapshot = world(1);

    let mut censored = gold_state(&snapshot, false);
    censored.episodes[1].closure = Some(EpisodeClosure::Censored(CensorReason::Timeout));
    let mut engine = gold_engine(censored, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(47)),
        SurvivalGoldJoinOutcome::Rejected
    );

    let mut health_regressed = gold_state(&snapshot, false);
    health_regressed.episodes[1].health_at_close = Some(health(1));
    let mut engine = gold_engine(health_regressed, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(48)),
        SurvivalGoldJoinOutcome::Rejected
    );

    let mut insufficient = gold_state(&snapshot, false);
    insufficient.episodes[1].recovery_started_mono_ms = Some(1_096);
    let mut engine = gold_engine(insufficient, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(49)),
        SurvivalGoldJoinOutcome::Rejected
    );

    let mut zero_baseline = gold_state(&snapshot, false);
    zero_baseline.episodes[0].recovery_started_mono_ms = Some(100);
    let mut engine = gold_engine(zero_baseline, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(50)),
        SurvivalGoldJoinOutcome::Rejected
    );
}

#[test]
fn mixed_survival_components_keep_component_gold_without_whole_strategy_gold() {
    let snapshot = world(1);
    let mut engine = gold_engine(gold_state(&snapshot, true), &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(51)),
        SurvivalGoldJoinOutcome::Validated
    );
    let strategy = engine.strategies().front().unwrap();
    assert_eq!(strategy.component_evidence.len(), 1);
    assert!(!strategy.whole_strategy_gold);
    assert_eq!(engine.status().whole_strategy_gold_total, 0);
}

#[test]
fn whole_strategy_gold_recomputes_false_when_a_second_real_class_arrives() {
    let snapshot = world(1);
    let mut engine = gold_engine(gold_state(&snapshot, false), &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(52)),
        SurvivalGoldJoinOutcome::Validated
    );
    assert!(engine.strategies().front().unwrap().whole_strategy_gold);

    let mut second_tag = support_tag(&snapshot, 1, 9, 101, 202, 1_001, 1_002);
    second_tag.action_class = SafeActionClass::TemporalBoost;
    assert!(engine.attach_projected_decisions(
        snapshot.identity,
        engine.generation(),
        1_300,
        [ProjectedDecision {
            decision_id: DecisionId(902),
            disposition: DecisionDisposition::Applied,
            authority_eligible: true,
            proposed_cycle: 1_001,
            observed_cycle: 1_004,
            observed_mono_ms: 1_004,
            survival_support: Some(second_tag),
        }],
    ));

    let strategy = engine.strategies().front().unwrap();
    assert_eq!(strategy.component_evidence.len(), 1);
    assert!(!strategy.whole_strategy_gold);
}

#[test]
fn pair_gold_requires_authoritative_treatment_and_matching_strategy_context() {
    let snapshot = world(1);

    let mut no_authority = gold_state(&snapshot, false);
    no_authority.episodes[1].decisions[0].authority_eligible = false;
    let mut engine = gold_engine(no_authority, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(53)),
        SurvivalGoldJoinOutcome::Rejected
    );

    // A restored checkpoint with only the terminal disposition and legacy
    // authority bit is NOT proof of the original Applied parent, every
    // EffectLedger mutation being undone, and a broker ACK. Do not credit it.
    let mut reverted_claim = gold_state(&snapshot, false);
    reverted_claim.episodes[1].decisions[0].disposition = DecisionDisposition::Reverted;
    reverted_claim.episodes[1].decisions[0].authority_eligible = true;
    let mut engine = gold_engine(reverted_claim, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(54)),
        SurvivalGoldJoinOutcome::Rejected
    );

    let mut reverted_without_proof = gold_state(&snapshot, false);
    reverted_without_proof.episodes[1].decisions[0].disposition = DecisionDisposition::Reverted;
    reverted_without_proof.episodes[1].decisions[0].authority_eligible = false;
    let mut engine = gold_engine(reverted_without_proof, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(55)),
        SurvivalGoldJoinOutcome::Rejected
    );

    let mut missing_step = gold_state(&snapshot, false);
    missing_step.strategies[0].steps = vec![safe_step(SafeActionClass::TemporalBoost)];
    let mut engine = gold_engine(missing_step, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(56)),
        SurvivalGoldJoinOutcome::Rejected
    );

    let mut mismatched_recurrence = gold_state(&snapshot, false);
    mismatched_recurrence.episodes[1].fingerprint.kind = IncidentKind::Stutter;
    let mut engine = gold_engine(mismatched_recurrence, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(57)),
        SurvivalGoldJoinOutcome::Rejected
    );

    let mut weak_context = gold_state(&snapshot, false);
    weak_context.episodes[1].decisions[0]
        .survival_support
        .as_mut()
        .unwrap()
        .context_match_q = 7_499;
    let mut engine = gold_engine(weak_context, &snapshot);
    assert_eq!(
        engine.join_pair_gold(InstallationId(77), 1_300, gold_observation(58)),
        SurvivalGoldJoinOutcome::Rejected
    );
}

#[test]
fn persisted_component_evidence_is_revalidated_bounded_and_private() {
    let snapshot = world(1);
    let mut state = gold_state(&snapshot, false);
    let template = SurvivalComponentEvidence {
        strategy_id: 9,
        action_class: SafeActionClass::InteractionQos,
        pair_id: 1,
        replication_fingerprint: 1_001,
        treatment_decision_id: DecisionId(901),
        source_episode_id: 101,
        recurrence_episode_id: 202,
        effect_micros: 25,
        recovery_time_gain_bps: 1_000,
        severity_auc_gain_bps: 2_800,
        peak_gain_bps: 2_000,
        validated_cycle: 1_300,
    };
    state.strategies[0].component_evidence.push(template);
    state.strategies[0].whole_strategy_gold = true;
    let restored = sanitize_persisted_state(state.clone()).expect("valid persisted evidence");
    assert_eq!(restored.strategies[0].component_evidence.len(), 1);
    assert!(restored.strategies[0].whole_strategy_gold);

    let mut forged = state;
    forged.strategies[0].component_evidence[0].severity_auc_gain_bps = 10_000;
    let forged = sanitize_persisted_state(forged).expect("forged checkpoint is sanitized");
    assert!(forged.strategies[0].component_evidence.is_empty());
    assert!(!forged.strategies[0].whole_strategy_gold);

    let encoded = serde_json::to_string(&restored).unwrap();
    for private_marker in ["pid", "target", "title", "path", "url", "content"] {
        assert!(!encoded.contains(private_marker));
    }

    let mut legacy = restored;
    legacy.schema_version = 1;
    let migrated = sanitize_persisted_state(legacy).expect("v1 remains descriptive");
    assert!(migrated.strategies[0].component_evidence.is_empty());
    assert!(!migrated.strategies[0].whole_strategy_gold);
}

#[test]
fn descriptive_restore_never_keeps_component_gold_but_contextual_restore_requires_exact_metadata() {
    let snapshot = world(1);
    let evidence = SurvivalComponentEvidence {
        strategy_id: 9,
        action_class: SafeActionClass::InteractionQos,
        pair_id: 73,
        replication_fingerprint: 1_073,
        treatment_decision_id: DecisionId(901),
        source_episode_id: 101,
        recurrence_episode_id: 202,
        effect_micros: 25,
        recovery_time_gain_bps: 1_000,
        severity_auc_gain_bps: 2_800,
        peak_gain_bps: 2_000,
        validated_cycle: 1_300,
    };
    let mut state = gold_state(&snapshot, false);
    state.origin = InstallationId(77);
    state.capability_revision = snapshot.identity.capability_revision;
    state.context_schema_version = 1;
    state.strategies[0].component_evidence.push(evidence);
    state.strategies[0].whole_strategy_gold = true;

    let descriptive = SurvivalEvolutionEngine::from_persisted(state.clone())
        .expect("descriptive restore remains readable");
    assert!(descriptive
        .strategies()
        .iter()
        .all(|strategy| strategy.component_evidence.is_empty() && !strategy.whole_strategy_gold));

    let contextual = SurvivalEvolutionEngine::from_persisted_for_context(
        state.clone(),
        InstallationId(77),
        snapshot.identity.capability_revision,
        1,
    )
    .expect("exact local context restores validated evidence");
    assert_eq!(
        contextual.strategies()[0].component_evidence,
        vec![evidence]
    );
    assert!(contextual.strategies()[0].whole_strategy_gold);

    let mut mismatched_tag = state.clone();
    mismatched_tag.episodes[1].decisions[0]
        .survival_support
        .as_mut()
        .unwrap()
        .capability_revision += 1;
    let contextual = SurvivalEvolutionEngine::from_persisted_for_context(
        mismatched_tag,
        InstallationId(77),
        snapshot.identity.capability_revision,
        1,
    )
    .expect("mismatched provenance remains descriptive");
    assert!(contextual.strategies()[0].component_evidence.is_empty());
    assert!(!contextual.strategies()[0].whole_strategy_gold);

    let mut legacy_schema = state;
    legacy_schema.schema_version = SURVIVAL_SCHEMA_VERSION - 1;
    let legacy_contextual = SurvivalEvolutionEngine::from_persisted_for_context(
        legacy_schema,
        InstallationId(77),
        snapshot.identity.capability_revision,
        1,
    )
    .expect("legacy state remains descriptive");
    assert!(legacy_contextual.strategies().is_empty());
}

#[test]
fn persisted_duplicate_ids_invalidate_authority_support_and_component_gold() {
    let snapshot = world(1);
    for disposition in [DecisionDisposition::Failed, DecisionDisposition::Blocked] {
        let pair_id = if disposition == DecisionDisposition::Failed {
            80
        } else {
            81
        };
        let mut state = gold_state(&snapshot, false);
        let original = state.episodes[1].decisions[0].clone();
        state.episodes[1].decisions.push(ProjectedDecision {
            disposition,
            authority_eligible: false,
            survival_support: None,
            ..original
        });
        state.strategies[0]
            .component_evidence
            .push(SurvivalComponentEvidence {
                strategy_id: 9,
                action_class: SafeActionClass::InteractionQos,
                pair_id,
                replication_fingerprint: 1_000 + pair_id,
                treatment_decision_id: DecisionId(901),
                source_episode_id: 101,
                recurrence_episode_id: 202,
                effect_micros: 25,
                recovery_time_gain_bps: 1_000,
                severity_auc_gain_bps: 2_800,
                peak_gain_bps: 2_000,
                validated_cycle: 1_300,
            });
        let sanitized = sanitize_persisted_state(state).expect("ambiguous receipt is descriptive");
        assert!(sanitized.episodes[1]
            .decisions
            .iter()
            .filter(|decision| decision.decision_id == DecisionId(901))
            .all(|decision| !decision.authority_eligible && decision.survival_support.is_none()));
        assert!(sanitized.strategies[0].component_evidence.is_empty());
        assert!(!sanitized.strategies[0].whole_strategy_gold);
    }

    let mut cross_episode = gold_state(&snapshot, false);
    let duplicate = cross_episode.episodes[1].decisions[0].clone();
    cross_episode.episodes[0].decisions.push(duplicate);
    cross_episode.strategies[0]
        .component_evidence
        .push(SurvivalComponentEvidence {
            strategy_id: 9,
            action_class: SafeActionClass::InteractionQos,
            pair_id: 90,
            replication_fingerprint: 1_090,
            treatment_decision_id: DecisionId(901),
            source_episode_id: 101,
            recurrence_episode_id: 202,
            effect_micros: 25,
            recovery_time_gain_bps: 1_000,
            severity_auc_gain_bps: 2_800,
            peak_gain_bps: 2_000,
            validated_cycle: 1_300,
        });
    let sanitized =
        sanitize_persisted_state(cross_episode).expect("cross episode duplicate is descriptive");
    assert!(sanitized
        .episodes
        .iter()
        .flat_map(|episode| &episode.decisions)
        .all(|decision| {
            decision.decision_id != DecisionId(901)
                || (!decision.authority_eligible && decision.survival_support.is_none())
        }));
    assert!(sanitized.strategies[0].component_evidence.is_empty());

    let mut hidden_by_capacity = gold_state(&snapshot, false);
    let original = hidden_by_capacity.episodes[1].decisions[0].clone();
    hidden_by_capacity.episodes[1].decisions.insert(
        0,
        ProjectedDecision {
            disposition: DecisionDisposition::Failed,
            authority_eligible: false,
            proposed_cycle: 1_000,
            observed_cycle: 1_000,
            observed_mono_ms: 1_000,
            survival_support: None,
            ..original.clone()
        },
    );
    for offset in 0..(MAX_DECISIONS_PER_EPISODE - 1) {
        hidden_by_capacity.episodes[1]
            .decisions
            .push(ProjectedDecision {
                decision_id: DecisionId(10_000 + offset as u64),
                disposition: DecisionDisposition::NoOp,
                authority_eligible: false,
                proposed_cycle: 1_001,
                observed_cycle: 1_004 + offset as u64,
                observed_mono_ms: 1_004 + offset as u64,
                survival_support: None,
            });
    }
    hidden_by_capacity.strategies[0]
        .component_evidence
        .push(SurvivalComponentEvidence {
            strategy_id: 9,
            action_class: SafeActionClass::InteractionQos,
            pair_id: 91,
            replication_fingerprint: 1_091,
            treatment_decision_id: original.decision_id,
            source_episode_id: 101,
            recurrence_episode_id: 202,
            effect_micros: 25,
            recovery_time_gain_bps: 1_000,
            severity_auc_gain_bps: 2_800,
            peak_gain_bps: 2_000,
            validated_cycle: 1_300,
        });
    let sanitized =
        sanitize_persisted_state(hidden_by_capacity).expect("pre-cap duplicate is descriptive");
    let retained = sanitized.episodes[1]
        .decisions
        .iter()
        .find(|decision| decision.decision_id == original.decision_id)
        .expect("newer duplicate survives only as descriptive data");
    assert!(!retained.authority_eligible);
    assert!(retained.survival_support.is_none());
    assert!(sanitized.strategies[0].component_evidence.is_empty());
}

#[test]
fn persisted_duplicate_episode_or_strategy_ids_are_discarded_conservatively() {
    let snapshot = world(1);
    let mut state = gold_state(&snapshot, false);
    state.episodes.push(state.episodes[1].clone());
    state.strategies.push(state.strategies[0].clone());
    let sanitized = sanitize_persisted_state(state).expect("duplicates are contained");
    assert!(sanitized.episodes.iter().all(|episode| episode.id != 202));
    assert!(sanitized.strategies.iter().all(|strategy| strategy.id != 9));
}

#[test]
fn persisted_component_gold_requires_a_treatment_that_precedes_validation() {
    let snapshot = world(1);
    let mut state = gold_state(&snapshot, false);
    state.strategies[0]
        .component_evidence
        .push(SurvivalComponentEvidence {
            strategy_id: 9,
            action_class: SafeActionClass::InteractionQos,
            pair_id: 100,
            replication_fingerprint: 1_100,
            treatment_decision_id: DecisionId(901),
            source_episode_id: 101,
            recurrence_episode_id: 202,
            effect_micros: 25,
            recovery_time_gain_bps: 1_000,
            severity_auc_gain_bps: 2_800,
            peak_gain_bps: 2_000,
            validated_cycle: 1_002,
        });
    let sanitized = sanitize_persisted_state(state).expect("impossible timestamp is discarded");
    assert!(sanitized.strategies[0].component_evidence.is_empty());
    assert!(!sanitized.strategies[0].whole_strategy_gold);
}

#[test]
fn persisted_component_evidence_is_capped_without_trusting_serialized_whole_gold() {
    let snapshot = world(1);
    let mut state = gold_state(&snapshot, false);
    let recurrence = &mut state.episodes[1];
    for offset in 0..=MAX_SURVIVAL_COMPONENT_EVIDENCE {
        let decision_id = DecisionId(901 + offset as u64);
        if offset > 0 {
            let mut tag = recurrence.decisions[0]
                .survival_support
                .clone()
                .expect("fixture support tag");
            tag.action_class = SafeActionClass::InteractionQos;
            recurrence.decisions.push(ProjectedDecision {
                decision_id,
                disposition: DecisionDisposition::Applied,
                authority_eligible: true,
                proposed_cycle: 1_001,
                observed_cycle: 1_003,
                observed_mono_ms: 1_003,
                survival_support: Some(tag),
            });
        }
        state.strategies[0]
            .component_evidence
            .push(SurvivalComponentEvidence {
                strategy_id: 9,
                action_class: SafeActionClass::InteractionQos,
                pair_id: offset as u128 + 1,
                replication_fingerprint: 2_000 + offset as u128,
                treatment_decision_id: decision_id,
                source_episode_id: 101,
                recurrence_episode_id: 202,
                effect_micros: 25,
                recovery_time_gain_bps: 1_000,
                severity_auc_gain_bps: 2_800,
                peak_gain_bps: 2_000,
                validated_cycle: 1_300,
            });
    }
    state.strategies[0].whole_strategy_gold = true;
    let restored = sanitize_persisted_state(state).expect("bounded evidence state");
    assert_eq!(
        restored.strategies[0].component_evidence.len(),
        MAX_SURVIVAL_COMPONENT_EVIDENCE
    );
    assert!(restored.strategies[0].whole_strategy_gold);
}

#[test]
fn persisted_reverted_treatment_keeps_history_but_cannot_restore_causal_gold() {
    let snapshot = world(1);
    let evidence = SurvivalComponentEvidence {
        strategy_id: 9,
        action_class: SafeActionClass::InteractionQos,
        pair_id: 91,
        replication_fingerprint: 1_091,
        treatment_decision_id: DecisionId(901),
        source_episode_id: 101,
        recurrence_episode_id: 202,
        effect_micros: 25,
        recovery_time_gain_bps: 1_000,
        severity_auc_gain_bps: 2_800,
        peak_gain_bps: 2_000,
        validated_cycle: 1_300,
    };

    let mut reverted = gold_state(&snapshot, false);
    reverted.origin = InstallationId(77);
    reverted.capability_revision = snapshot.identity.capability_revision;
    reverted.context_schema_version = 1;
    reverted.episodes[1].decisions[0].disposition = DecisionDisposition::Reverted;
    reverted.episodes[1].decisions[0].authority_eligible = true;
    reverted.strategies[0].component_evidence.push(evidence);
    reverted.strategies[0].whole_strategy_gold = true;
    let reverted =
        sanitize_persisted_state(reverted).expect("historical rollback remains readable");
    let restored = SurvivalEvolutionEngine::from_persisted_for_context(
        reverted,
        InstallationId(77),
        snapshot.identity.capability_revision,
        1,
    )
    .expect("historical rollback survives an engine restore");
    let roundtrip = sanitize_persisted_state(restored.persisted_state())
        .expect("historical rollback survives a checkpoint roundtrip");
    assert_eq!(
        roundtrip.episodes[1].decisions[0].disposition,
        DecisionDisposition::Reverted
    );
    assert!(!roundtrip.episodes[1].decisions[0].authority_eligible);
    assert!(roundtrip.strategies[0].component_evidence.is_empty());
    assert!(!roundtrip.strategies[0].whole_strategy_gold);

    for disposition in [DecisionDisposition::Failed, DecisionDisposition::Blocked] {
        let mut invalid = gold_state(&snapshot, false);
        invalid.episodes[1].decisions[0].disposition = disposition;
        invalid.strategies[0].component_evidence.push(evidence);
        invalid.strategies[0].whole_strategy_gold = true;
        let invalid = sanitize_persisted_state(invalid).expect("invalid evidence is sanitized");
        assert!(invalid.strategies[0].component_evidence.is_empty());
        assert!(!invalid.strategies[0].whole_strategy_gold);
    }
}

/// A scar closed on one cycle must still reach simulation when the scheduler
/// grants the permit on the next.
///
/// `take_simulation_request_for_identity` compared `pending.identity` — the
/// identity captured when the episode closed — against the identity of the
/// cycle asking for the work, with `!=`. The world revision advances every
/// cycle by construction, so the permit the scheduler granted at N+1 could
/// never match the episode closed at N, and the work was counted as
/// `dropped_optional_work` and thrown away. Every scar the daemon ever closed
/// took that path.
///
/// `WorldIdentity::accepts_recent_result_for` already draws the right line and
/// its own contract test exercises it at an age of two: every authoritative
/// boundary must match exactly, and only `revision` may advance.
#[test]
fn a_permit_one_revision_after_closure_still_reaches_simulation() {
    let closing = world(40);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &closing);
    assert!(engine.pending_simulation_episode_id().is_some());

    // The next cycle: the world advances one revision and the scheduler hands
    // over the permit.
    let granting = world(41);
    engine.observe(&granting, RECOVERY_MS + 2, &[], 30.0);

    let request = engine.take_simulation_request(
        &granting,
        RECOVERY_MS + 3,
        RECOVERY_MS + 10_000,
        &[safe_step(SafeActionClass::ReduceSpeculation)],
    );
    assert!(
        request.is_some(),
        "a scar closed at revision 40 must survive the permit arriving at 41"
    );
}

/// What refuses a permit is a crossed authority boundary, not elapsed time.
///
/// This test used to assert that twenty revisions of drift refused the permit,
/// on the reasoning that it "is not the same machine". That reasoning was
/// wrong: `revision` advances every cycle by construction, so twenty of them
/// is about two seconds, and whether the machine changed is carried by six
/// other fields that are checked exactly. The 2026-09-09 audit produced the
/// counterexample — with a permit necessarily arriving at least one cycle
/// after closure, a two-revision window gave every local scar roughly two
/// cycles to be picked up before being charged to `dropped_optional_work` and
/// discarded for good.
///
/// So the assertion moves to the boundary that means something.
#[test]
fn a_permit_across_an_authority_boundary_is_refused() {
    let closing = world(40);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &closing);

    // Same clock drift the old test used, but the capability graph was
    // rebuilt: what the scar recorded describes hardware that is no longer
    // the hardware this simulation would run against.
    let mut reconfigured = world(60);
    reconfigured.identity.capability_revision = 4;
    engine.observe(&reconfigured, RECOVERY_MS + 2, &[], 30.0);

    assert!(
        engine
            .take_simulation_request(
                &reconfigured,
                RECOVERY_MS + 3,
                RECOVERY_MS + 10_000,
                &[safe_step(SafeActionClass::ReduceSpeculation)],
            )
            .is_none(),
        "a rebuilt capability graph is a different machine, whatever the clock says"
    );
}

/// A scar that survives a restart must still be able to reach simulation.
///
/// Episodes are persisted; the selection of which one to simulate was not.
/// `pending_simulation` is a runtime field that comes back `None` from
/// `Self::new()`, so after a restart the daemon held every closed scar and
/// offered none of them. The scars survived and the work they existed for did
/// not.
#[test]
fn a_scar_that_survives_a_restart_is_offered_for_simulation_again() {
    let snapshot = world(5);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    assert!(engine.pending_simulation_episode_id().is_some());

    let persisted = engine.persisted_state();
    let mut restored = SurvivalEvolutionEngine::from_persisted(persisted).expect("state restores");
    restored.observe(&snapshot, RECOVERY_MS + 2, &[], 30.0);

    assert!(
        restored
            .take_simulation_request(
                &snapshot,
                RECOVERY_MS + 3,
                RECOVERY_MS + 10_000,
                &[safe_step(SafeActionClass::ReduceSpeculation)],
            )
            .is_some(),
        "a closed, unprocessed scar must be selectable after a restart"
    );
}

/// And only once. An episode whose simulation already answered — with a
/// strategy or with nothing worth advising — must not be re-offered on every
/// boot for as long as it is retained.
#[test]
fn an_already_answered_scar_is_not_offered_again() {
    let snapshot = world(5);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let request = engine
        .take_simulation_request(
            &snapshot,
            RECOVERY_MS + 2,
            RECOVERY_MS + 10_000,
            &[safe_step(SafeActionClass::ReduceSpeculation)],
        )
        .expect("first offer");
    let result = simulate_request(&request);
    assert!(engine.accept_simulation_result(&snapshot, RECOVERY_MS + 3, result));

    let persisted = engine.persisted_state();
    let mut restored = SurvivalEvolutionEngine::from_persisted(persisted).expect("state restores");
    restored.observe(&snapshot, RECOVERY_MS + 4, &[], 30.0);

    assert!(
        restored
            .take_simulation_request(
                &snapshot,
                RECOVERY_MS + 5,
                RECOVERY_MS + 10_000,
                &[safe_step(SafeActionClass::ReduceSpeculation)],
            )
            .is_none(),
        "a scar whose simulation already answered is settled"
    );
}

/// A key identifies the run, not just the episode.
///
/// The receive path compares it before spending the in-flight permit. Without
/// that, a late result from a cancelled run consumed the permit belonging to a
/// newer job: the old result was rejected as stale, but the fresh permit had
/// already been taken and closed as cancelled, and the work it was granted for
/// could never complete.
#[test]
fn a_job_key_distinguishes_a_resubmission_from_the_run_it_replaced() {
    let snapshot = world(9);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let first = engine
        .take_simulation_request(
            &snapshot,
            RECOVERY_MS + 2,
            RECOVERY_MS + 10_000,
            &[safe_step(SafeActionClass::ReduceSpeculation)],
        )
        .expect("first run");
    let first_key = SurvivalJobKey::for_request(&first);
    assert_eq!(
        SurvivalJobKey::for_result(&simulate_request(&first)),
        first_key,
        "a result carries the key of the run that produced it"
    );

    // Cancel and re-offer the same episode under a later deadline: the same
    // scar, a different run.
    engine.cancel_in_flight_simulation();
    let second = engine
        .take_simulation_request(
            &snapshot,
            RECOVERY_MS + 3,
            RECOVERY_MS + 20_000,
            &[safe_step(SafeActionClass::ReduceSpeculation)],
        )
        .expect("second run");
    let second_key = SurvivalJobKey::for_request(&second);

    assert_eq!(second_key.episode_id, first_key.episode_id);
    assert_ne!(
        second_key, first_key,
        "the re-submission must not answer to the cancelled run's key"
    );
}

// ── Contraejemplos de la auditoría de integridad del aprendizaje (2026-09-09) ──
// Reproducciones del audit, trasladadas aquí desde docs/reviews/ para que dejen
// de ser un artefacto suelto compilado a mano y pasen a ser contrato del crate.
// Rojos a propósito hasta que C1/C2 los cierren.

#[test]
fn adversarial_restored_backlog_is_visible_before_a_permit() {
    let snapshot = world(5);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let origin = InstallationId(77);
    let archived = engine.persisted_state_for(origin, snapshot.identity.capability_revision);
    let mut restored = SurvivalEvolutionEngine::from_persisted_for_context(
        archived,
        origin,
        snapshot.identity.capability_revision,
        1,
    )
    .unwrap();
    restored.observe(&snapshot, RECOVERY_MS + 2, &[], 30.0);
    assert!(
        restored.pending_simulation_episode_id().is_some(),
        "the scheduler must see pending work BEFORE it grants a permit"
    );
}

#[test]
fn adversarial_fresh_permission_can_process_an_old_local_scar() {
    let closing = world(40);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &closing);
    let granting = world(60);
    engine.observe(&granting, RECOVERY_MS + 2, &[], 30.0);
    assert!(
        engine
            .take_simulation_request(
                &granting,
                RECOVERY_MS + 3,
                RECOVERY_MS + 1_003,
                &[safe_step(SafeActionClass::ReduceSpeculation)]
            )
            .is_some(),
        "archived evidence age is not the freshness of its execution permission"
    );
}

#[test]
fn adversarial_historical_advice_is_not_discarded_at_n_plus_one() {
    let (mut engine, snapshot) = active_engine_with_advice_window();
    let mut advice = active_model_advice(&engine, &snapshot, 10, 10);
    advice.available_source_mask = SURVIVAL_MODEL_SOURCE_WORLD | SURVIVAL_MODEL_SOURCE_CAUSAL;
    let mask = advice.available_source_mask;
    let slot = advice.action_mut(SafeActionClass::InteractionQos);
    slot.source_mask = mask;
    slot.world_exact = true;
    slot.world_quality_q = 9_000;
    slot.world_utility_q = 10_000;
    slot.causal_confidence_q = 10_000;
    assert!(engine.attach_model_advice(advice));
    observe_at_cycle(&mut engine, &snapshot, 11, 11, &[]);
    observe_at_cycle(&mut engine, &snapshot, 12, 30_011, &[]);
    let next = world(snapshot.identity.revision + 1);
    observe_at_cycle(&mut engine, &next, 13, 30_012, &[]);
    let request = engine
        .take_simulation_request(
            &next,
            30_012,
            31_012,
            &[
                StrategyStep::new(
                    SafeActionClass::InteractionQos,
                    StrategyTiming::Onset,
                    6_000,
                    2_000,
                ),
                safe_step(SafeActionClass::ReduceSpeculation),
            ],
        )
        .unwrap();
    assert_ne!(request.available_source_mask, 0);
    let result = simulate_request(&request);
    assert_ne!(
        result.consumed_source_mask, 0,
        "Bronze historical advice must be validated against its episode, not the live revision"
    );
}

#[test]
fn adversarial_worker_finishes_in_budget_but_receipt_is_delayed() {
    let snapshot = world(9);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &snapshot);
    let now = RECOVERY_MS + 2;
    let request = engine
        .take_simulation_request(
            &snapshot,
            now,
            now + 1_000,
            &[safe_step(SafeActionClass::ReduceSpeculation)],
        )
        .unwrap();
    let started = std::time::Instant::now();
    let result = simulate_request(&request);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    let next = world(10);
    assert!(
        engine.accept_simulation_result(&next, now + 1_500, result),
        "receive delay must not masquerade as worker execution duration"
    );
}
#[test]
fn local_scar_survives_a_real_daemon_epoch_change() {
    let old = world(5);
    let origin = InstallationId(77);
    let mut engine = SurvivalEvolutionEngine::new();
    close_memory_episode(&mut engine, &old);
    for (installation, epoch_delta, capability_delta, eligible) in [
        (origin, 1, 0, true),
        (InstallationId(78), 1, 0, false),
        (InstallationId(78), 0, 0, false),
        (origin, 1, 1, false),
    ] {
        let archived = engine.persisted_state_for(origin, old.identity.capability_revision);
        let mut restored = SurvivalEvolutionEngine::from_persisted_for_context(
            archived,
            installation,
            old.identity.capability_revision,
            1,
        )
        .unwrap();
        let mut restarted = world(6);
        restarted.identity.daemon_epoch += epoch_delta;
        restarted.identity.capability_revision += capability_delta;
        restored.observe(&restarted, RECOVERY_MS + 2, &[], 30.0);
        assert_eq!(
            restored
                .take_simulation_request(
                    &restarted,
                    RECOVERY_MS + 3,
                    RECOVERY_MS + 1_003,
                    &[safe_step(SafeActionClass::ReduceSpeculation)]
                )
                .is_some(),
            eligible
        );
    }
}
#[test]
fn worker_verified_result_preserves_freshness_and_matches_the_oracle() {
    use apollo_engine::engine::survival_evolution::VerifiedSurvivalSimulation;
    for stale in [false, true] {
        let snapshot = world(5);
        let mut engine = SurvivalEvolutionEngine::new();
        close_memory_episode(&mut engine, &snapshot);
        let request = engine
            .take_simulation_request(
                &snapshot,
                RECOVERY_MS + 2,
                RECOVERY_MS + 1_002,
                &[safe_step(SafeActionClass::ReduceSpeculation)],
            )
            .unwrap();
        let expected = simulate_request(&request);
        let mut verified = VerifiedSurvivalSimulation::run(request);
        assert_eq!(verified.result(), &expected);
        verified.set_completion_time(RECOVERY_MS + 3);
        let mut current = snapshot.clone();
        if stale {
            current.identity.daemon_epoch += 1;
        }
        assert_eq!(
            engine.accept_verified_simulation(&current, RECOVERY_MS + 4, verified),
            !stale
        );
        assert_eq!(engine.strategies().len(), usize::from(!stale));
    }
}

/// Three different refusals that used to share one counter, and the
/// investigation each one should start.
///
/// Production read 1,136 "stale results" against a single completed
/// simulation. Taken literally that says workers keep returning answers too
/// old to use, more than a thousand times - a serious fault. What was actually
/// happening was the scheduler asking and there being nothing closed to work
/// on, which is a different problem with a different fix.
#[test]
fn a_refused_work_request_says_which_refusal_it_was() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();

    // Adopt the world first, or the identity branch answers instead.
    engine.observe(&snapshot, 10, &[], 30.0);

    // Nothing has closed: not stale, not busy, just no work.
    let before = engine.status();
    assert!(engine
        .take_simulation_request(
            &snapshot,
            20,
            1_020,
            &[safe_step(SafeActionClass::ReduceSpeculation)],
        )
        .is_none());
    let after = engine.status();
    assert_eq!(
        after.work_requests_no_pending,
        before.work_requests_no_pending + 1,
        "there was no closed scar, which is its own answer"
    );
    assert_eq!(
        after.rejected_stale_results, before.rejected_stale_results,
        "no worker returned anything, so nothing can have been stale"
    );

    // A world the engine has not adopted yet is a different refusal again.
    let unobserved = world(500);
    let before = engine.status();
    assert!(engine
        .take_simulation_request(
            &unobserved,
            30,
            1_030,
            &[safe_step(SafeActionClass::ReduceSpeculation)],
        )
        .is_none());
    let after = engine.status();
    assert_eq!(
        after.work_requests_unobserved_world,
        before.work_requests_unobserved_world + 1,
        "asked about a world it has not looked at yet"
    );
    assert_eq!(
        after.rejected_stale_results, before.rejected_stale_results,
        "still nothing stale about it"
    );
}

/// A scar that already closed is work that already exists. Whether the machine
/// is *currently* inside a different incident says nothing about whether that
/// older scar can be replayed - and on 2026-09-12 production sat in
/// `recovering` for four hours, declined 1,136 requests, and completed one
/// simulation, because those two facts were checked as if they were one.
///
/// The guards that decide whether simulating is *safe* live in the daemon and
/// are far better than a lifecycle flag: speculation allowed, profile matched,
/// no kill switch, not sleeping, fresh pressure under 0.70, p95 under 75ms and
/// thermal headroom. None of them is weakened here.
#[test]
fn a_closed_scar_can_be_simulated_while_a_new_episode_is_active() {
    let snapshot = world(1);
    let mut engine = SurvivalEvolutionEngine::new();

    // A scar closes and becomes pending work.
    close_memory_episode(&mut engine, &snapshot);
    engine.observe(&snapshot, RECOVERY_MS + 2, &[], 30.0);
    assert!(
        engine.pending_simulation_episode_id().is_some(),
        "precondition: a closed scar is waiting"
    );

    // A new, unrelated incident starts. The engine is no longer Idle.
    let signals = [signal(IncidentKind::Memory, RECOVERY_MS + 10)];
    engine.observe(&snapshot, RECOVERY_MS + 10, &signals, 30.0);
    assert_ne!(
        engine.status().lifecycle,
        SurvivalLifecycle::Idle,
        "precondition: a different episode is in progress"
    );

    let request = engine.take_simulation_request(
        &snapshot,
        RECOVERY_MS + 20,
        RECOVERY_MS + 1_020,
        &[safe_step(SafeActionClass::ReduceSpeculation)],
    );
    assert!(
        request.is_some(),
        "the older scar had already closed; a newer incident does not unclose it"
    );
}

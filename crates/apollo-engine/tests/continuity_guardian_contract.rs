use std::time::Duration;

use apollo_engine::engine::action_types::RootAction;
use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::capability_graph::{
    CapabilityGraph, CapabilityId, CapabilityNode, CapabilityState, CapacityUnit,
};
use apollo_engine::engine::continuity::{
    media_active_from_signals, ActionRisk, AuthorityPurpose, ContinuityBlocker, ContinuityGuardian,
    ContinuityIdentity, ContinuityInput, ContinuityOutcomeSample, ContinuityRolloutPhase,
    ContinuityState, DirectActionTarget, EmergencyEvidence, PurgeCircuitState,
};
use apollo_engine::engine::memory_regime::{MemoryRegime, MemoryRegimeEvidence};
use apollo_engine::engine::types::RuntimeMetrics;

const GIB: u64 = 1024 * 1024 * 1024;

fn graph(memory_gib: u64, workers: u64, revision: u64) -> CapabilityGraph {
    CapabilityGraph::try_new(
        revision,
        "test-platform",
        vec![
            CapabilityNode::capacity(
                CapabilityId::CpuInteractive,
                CapabilityState::Verified,
                Some(workers),
                CapacityUnit::Workers,
            ),
            CapabilityNode::capacity(
                CapabilityId::CpuUtility,
                CapabilityState::Verified,
                Some(workers),
                CapacityUnit::Workers,
            ),
            CapabilityNode::capacity(
                CapabilityId::UnifiedMemory,
                CapabilityState::Verified,
                Some(memory_gib * GIB),
                CapacityUnit::Bytes,
            ),
        ],
    )
    .expect("valid capability graph")
}

fn identity(cycle: u64, now_ms: u64) -> ContinuityIdentity {
    ContinuityIdentity {
        cycle,
        daemon_epoch: 7,
        capability_revision: 11,
        monotonic_ms: now_ms,
    }
}

fn healthy(cycle: u64, now_ms: u64) -> ContinuityInput {
    ContinuityInput {
        identity: identity(cycle, now_ms),
        pressure_fresh: true,
        thermal_fresh: true,
        context_fresh: true,
        p95_cycle_ms: 40.0,
        idle_cpu_percent: 0.4,
        ..ContinuityInput::default()
    }
}

fn crisis() -> MemoryRegimeEvidence {
    MemoryRegimeEvidence {
        regime: MemoryRegime::Crisis,
        generation: 44,
        confidence: 1.0,
        normalized_score: 0.95,
        swap_fraction_of_ram: 0.8,
        swap_growth_fraction_per_minute: 0.02,
        adverse_flow: true,
        sustained: true,
        vm_work_saturation: Some(1.0),
    }
}

fn boost(pid: u32) -> RootAction {
    RootAction::BoostProcess {
        pid,
        name: format!("process-{pid}"),
        reason: "test".to_string(),
        decision_reason: DecisionReason::InteractiveFocus,
        start_sec: 10,
        start_usec: 2,
    }
}

fn freeze(pid: u32) -> RootAction {
    RootAction::freeze_full(
        pid,
        format!("process-{pid}"),
        "test",
        10,
        2,
        DecisionReason::PressureContext,
    )
}

/// Read off this host on 2026-09-09: continuity sat in `Protected` with reason
/// `media-active` for 98 consecutive cycles while `coreaudiod` was at 0.0%
/// CPU. What held it there was a Brave helper keeping the output device open —
/// `kAudioDevicePropertyDeviceIsRunningSomewhere` is equally true for a tab
/// with an idle AudioContext, a paused video whose pipeline is still up, or a
/// chat app at rest. An open handle is not playback.
///
/// The signal that separates the two already existed:
/// `coreaudio_active::coreaudiod_is_moving_audio` — coreaudiod is
/// event-driven and only burns CPU while samples move (measured on this host:
/// 2.5-3.3% playing, exactly 0.00% idle). It was computed every cycle and read
/// by nothing but the purge gate.
///
/// So a device handle no longer speaks on its own. A call, a direct audio
/// session reading, and coreaudiod actually working each still do — those are
/// positive evidence rather than an open file descriptor.
/// Half of the wiring the predicate above depends on, pinned where it can
/// break silently. The daemon's continuity preflight runs before the process
/// table exists, so it reads last cycle's `coreaudiod` verdict out of
/// `RuntimeMetrics`. Drop or rename that field and `playback_moving` is
/// permanently `false` — which puts an open output device back in charge of
/// the decision, the exact bug this replaced, while every assertion above
/// still passes.
///
/// This pins the published name only. That main.rs assigns it each cycle is
/// checked in production, against `apollo-optimizerctl status`.
#[test]
fn the_playback_signal_is_published_where_the_preflight_reads_it() {
    let mut metrics = RuntimeMetrics::default();
    assert!(
        !metrics.user_media_playback_active,
        "an unwritten field must read as silence, never as playback"
    );
    metrics.user_media_playback_active = true;
    let json = serde_json::to_value(&metrics).expect("RuntimeMetrics serializes");
    assert_eq!(
        json.get("user_media_playback_active")
            .and_then(|v| v.as_bool()),
        Some(true),
        "the next cycle and the operator both read this out of runtime_metrics.json"
    );
}

#[test]
fn an_open_output_device_without_audio_flowing_is_not_media_active() {
    // (call_in_progress, audio_session_active, output_device_running, playback_moving)
    assert!(
        !media_active_from_signals(false, false, false, false),
        "silence is silence"
    );
    assert!(
        !media_active_from_signals(false, false, true, false),
        "an open device with coreaudiod idle is the case that parked this host"
    );
    assert!(
        media_active_from_signals(false, false, true, true),
        "samples moving through an open device is playback"
    );
    assert!(
        media_active_from_signals(false, false, false, true),
        "coreaudiod working stands alone when the session agent has no reading"
    );
    assert!(
        media_active_from_signals(true, false, false, false),
        "a call is media even before the device reading catches up"
    );
    assert!(
        media_active_from_signals(false, true, false, false),
        "a direct audio-session reading stands on its own"
    );
}

/// Why the predicate above is worth a contract test: `Protected` clears
/// `speculation_allowed`, which closes the Markov prewarm resource gate, which
/// is the only path that could have tested the 76% prediction Apollo was
/// making about the very browser holding the device open. The blocked
/// predictor and the blocker were the same application.
#[test]
fn an_idle_audio_device_leaves_speculation_running() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    guardian.observe_preflight(&graph, healthy(1, 0));
    assert_eq!(
        guardian.observe_preflight(&graph, healthy(2, 30_000)).state,
        ContinuityState::Nominal,
        "precondition: the guardian has left startup recovery"
    );

    let mut open_device = healthy(3, 31_000);
    open_device.media_active = media_active_from_signals(false, false, true, false);
    let idle = guardian.observe_preflight(&graph, open_device);
    assert_eq!(idle.state, ContinuityState::Nominal);
    assert!(
        idle.speculation_allowed,
        "prewarm needs speculation to test its own predictions"
    );

    let mut playing = healthy(4, 32_000);
    playing.media_active = media_active_from_signals(false, false, true, true);
    let protected = guardian.observe_preflight(&graph, playing);
    assert_eq!(protected.state, ContinuityState::Protected);
    assert_eq!(protected.reason, "media-active");
    assert!(
        !protected.speculation_allowed,
        "real playback still parks speculation, immediately"
    );
}

#[test]
fn fluidity_risk_alone_keeps_prewarm_speculation_open() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    guardian.observe_preflight(&graph, healthy(1, 0));
    assert_eq!(
        guardian.observe_preflight(&graph, healthy(2, 30_000)).state,
        ContinuityState::Nominal
    );

    let mut fluidity = healthy(3, 31_000);
    fluidity.fluidity_degraded = true;
    let budget = guardian.observe_preflight(&graph, fluidity);
    assert_eq!(budget.state, ContinuityState::Protected);
    assert_eq!(budget.reason, "fluidity-risk");
    assert!(
        budget.speculation_allowed,
        "fluidity-risk must not starve Markov prewarm speculation"
    );
    assert!(
        !budget.persistence_allowed,
        "disruptive persistence stays parked under fluidity-risk"
    );
}

#[test]
fn startup_and_wake_hold_recovery_for_thirty_stable_seconds() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));

    assert_eq!(
        guardian.observe_preflight(&graph, healthy(1, 0)).state,
        ContinuityState::Recovery
    );
    assert_eq!(
        guardian.observe_preflight(&graph, healthy(2, 29_999)).state,
        ContinuityState::Recovery
    );
    assert_eq!(
        guardian.observe_preflight(&graph, healthy(3, 30_000)).state,
        ContinuityState::Nominal
    );

    guardian.note_wake(identity(4, 31_000));
    assert_eq!(
        guardian.observe_preflight(&graph, healthy(4, 31_000)).state,
        ContinuityState::Recovery
    );
    assert_eq!(
        guardian.observe_preflight(&graph, healthy(5, 61_000)).state,
        ContinuityState::Nominal
    );
}

#[test]
fn stale_or_sensitive_context_escalates_immediately_and_recovers_slowly() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    guardian.observe_preflight(&graph, healthy(1, 30_000));

    let mut stale = healthy(2, 31_000);
    stale.pressure_fresh = false;
    let protected = guardian.observe_preflight(&graph, stale);
    assert_eq!(protected.state, ContinuityState::Protected);
    assert_eq!(protected.reason, "pressure-stale");
    assert!(!protected.speculation_allowed);

    assert_eq!(
        guardian.observe_preflight(&graph, healthy(3, 31_001)).state,
        ContinuityState::Protected
    );
    assert_eq!(
        guardian.observe_preflight(&graph, healthy(4, 61_001)).state,
        ContinuityState::Nominal
    );

    for mut sensitive in [healthy(5, 62_000), healthy(6, 63_000), healthy(7, 64_000)] {
        match sensitive.identity.cycle {
            5 => sensitive.media_active = true,
            6 => sensitive.visual_contention = true,
            _ => {
                sensitive.interactive_build = true;
                sensitive.stutter_risk = true;
            }
        }
        assert_eq!(
            guardian.observe_preflight(&graph, sensitive).state,
            ContinuityState::Protected
        );
        guardian.observe_preflight(
            &graph,
            healthy(
                sensitive.identity.cycle + 100,
                sensitive.identity.monotonic_ms + 30_000,
            ),
        );
    }
}

#[test]
fn capability_budget_scales_without_chip_names_and_remains_bounded() {
    let mut eight = ContinuityGuardian::new(identity(0, 0));
    let mut sixteen = ContinuityGuardian::new(identity(0, 0));
    let mut thirty_two = ContinuityGuardian::new(identity(0, 0));
    let b8 = eight.observe_preflight(&graph(8, 2, 11), healthy(1, 30_000));
    let b16 = sixteen.observe_preflight(&graph(16, 4, 11), healthy(1, 30_000));
    let b32 = thirty_two.observe_preflight(&graph(32, 8, 11), healthy(1, 30_000));

    assert!(b8.max_workers <= b16.max_workers);
    assert!(b16.max_workers <= b32.max_workers);
    assert!(b8.optional_rss_bytes <= b16.optional_rss_bytes);
    assert!(b16.optional_rss_bytes <= b32.optional_rss_bytes);
    assert!(b32.max_workers <= 4);
    assert!(b32.optional_rss_bytes <= 64 * 1024 * 1024);
}

#[test]
fn protected_allows_only_restorative_and_two_soft_actions() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    let mut input = healthy(1, 30_000);
    input.media_active = true;
    guardian.observe_preflight(&graph, input);

    assert_eq!(
        ActionRisk::for_root_action(&boost(1)),
        ActionRisk::SoftReversible
    );
    assert_eq!(
        ActionRisk::for_root_action(&freeze(2)),
        ActionRisk::Disruptive
    );
    let thaw = RootAction::unfreeze_full(
        3,
        "process-3",
        "restore",
        10,
        2,
        DecisionReason::PressureContext,
    );
    assert_eq!(ActionRisk::for_root_action(&thaw), ActionRisk::Restorative);

    assert!(guardian
        .authorize_root_action(&boost(1), AuthorityPurpose::Normal)
        .is_ok());
    assert!(guardian
        .authorize_root_action(&boost(2), AuthorityPurpose::Normal)
        .is_ok());
    assert_eq!(
        guardian.authorize_root_action(&boost(3), AuthorityPurpose::Normal),
        Err(ContinuityBlocker::SoftActionBudget)
    );
    assert_eq!(
        guardian.authorize_root_action(&freeze(4), AuthorityPurpose::Normal),
        Err(ContinuityBlocker::ProtectedState)
    );
    assert!(guardian
        .authorize_root_action(&thaw, AuthorityPurpose::Restore)
        .is_ok());
}

#[test]
fn one_target_and_one_disruptive_settlement_are_enforced() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    guardian.observe_preflight(&graph, healthy(1, 30_000));

    assert!(guardian
        .authorize_root_action(&boost(8), AuthorityPurpose::Normal)
        .is_ok());
    assert_eq!(
        guardian.authorize_root_action(&freeze(8), AuthorityPurpose::Normal),
        Err(ContinuityBlocker::TargetAlreadyModified)
    );
    assert!(guardian
        .authorize_root_action(&freeze(9), AuthorityPurpose::Normal)
        .is_ok());
    assert_eq!(
        guardian.authorize_root_action(&freeze(10), AuthorityPurpose::Normal),
        Err(ContinuityBlocker::DisruptiveSettling)
    );
}

#[test]
fn purge_authority_is_serialized_with_every_global_disruption() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    guardian.observe_preflight(&graph, healthy(1, 30_000));

    assert!(guardian
        .authorize_root_action(&freeze(9), AuthorityPurpose::Normal)
        .is_ok());
    assert!(guardian
        .corroborate_emergency(
            identity(1, 30_000),
            EmergencyEvidence {
                pressure_sample_fresh: true,
                raw_pressure: 0.91,
                kernel_critical: false,
                memory_regime: crisis(),
                p_oom_30s: 0.91,
            },
        )
        .is_none());
    assert_eq!(guardian.counters().stacked_actions_prevented, 1);

    guardian.observe_preflight(&graph, healthy(2, 60_001));
    assert!(guardian
        .manual_purge_authority(identity(2, 60_001))
        .is_some());
    assert_eq!(
        guardian.authorize_root_action(&freeze(10), AuthorityPurpose::Normal),
        Err(ContinuityBlocker::DisruptiveSettling)
    );
}

#[test]
fn default_output_overrun_adds_protection_without_certifying_underrun_health() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    let overload = ContinuityInput {
        audio_output_overload: true,
        media_underruns_fresh: false,
        ..healthy(1, 30_000)
    };
    let budget = guardian.observe_preflight(&graph, overload);
    assert_eq!(budget.state, ContinuityState::Protected);
    assert_eq!(budget.reason, "audio-output-overload");
    assert!(!budget.speculation_allowed);
    assert!(guardian
        .manual_purge_authority(identity(1, 30_000))
        .is_none());
    let media = ContinuityInput {
        media_active: true,
        media_underruns_fresh: false,
        ..healthy(2, 32_000)
    };
    assert_eq!(
        guardian.observe_preflight(&graph, media).reason,
        "media-active"
    );
    assert_eq!(guardian.rollout_blocker(), "audio-health-unavailable");
}

#[test]
fn manual_purge_cannot_bypass_a_protected_workload() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    let mut media = healthy(1, 30_000);
    media.media_active = true;
    guardian.observe_preflight(&graph, media);

    assert!(guardian
        .manual_purge_authority(identity(1, 30_000))
        .is_none());
    assert_eq!(guardian.counters().purge_blocked, 1);
}

#[test]
fn direct_effects_share_the_same_target_and_state_budget() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    let mut protected = healthy(1, 30_000);
    protected.media_active = true;
    guardian.observe_preflight(&graph, protected);
    let target = DirectActionTarget {
        pid: 77,
        start_sec: 10,
        start_usec: 2,
    };

    assert!(guardian
        .authorize_direct_effect(ActionRisk::SoftReversible, target, AuthorityPurpose::Normal)
        .is_ok());
    assert_eq!(
        guardian.authorize_direct_effect(ActionRisk::Disruptive, target, AuthorityPurpose::Normal),
        Err(ContinuityBlocker::ProtectedState)
    );
    assert!(guardian
        .authorize_direct_effect(ActionRisk::Restorative, target, AuthorityPurpose::Restore)
        .is_ok());
    assert_eq!(
        guardian.authorize_direct_effect(
            ActionRisk::SoftReversible,
            DirectActionTarget {
                pid: 78,
                start_sec: 0,
                start_usec: 0,
            },
            AuthorityPurpose::Normal,
        ),
        Err(ContinuityBlocker::IdentityMismatch)
    );
}

#[test]
fn automatic_page_reclaim_is_disabled_by_continuity_policy() {
    assert!(!apollo_engine::engine::page_reclaim::PageReclaim::automatic_policy_enabled());
}

#[test]
fn emergency_requires_every_independent_piece_of_fresh_evidence() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    guardian.observe_preflight(&graph, healthy(1, 30_000));
    let mut evidence = EmergencyEvidence {
        pressure_sample_fresh: true,
        raw_pressure: 0.91,
        kernel_critical: false,
        memory_regime: crisis(),
        p_oom_30s: 0.91,
    };

    evidence.pressure_sample_fresh = false;
    assert!(guardian
        .corroborate_emergency(identity(1, 30_000), evidence.clone())
        .is_none());
    evidence.pressure_sample_fresh = true;
    evidence.p_oom_30s = 0.79;
    assert!(guardian
        .corroborate_emergency(identity(1, 30_000), evidence.clone())
        .is_none());
    evidence.p_oom_30s = 0.91;
    evidence.memory_regime.adverse_flow = false;
    assert!(guardian
        .corroborate_emergency(identity(1, 30_000), evidence.clone())
        .is_none());
    evidence.memory_regime = crisis();

    let authority = guardian
        .corroborate_emergency(identity(1, 30_000), evidence)
        .expect("fully corroborated crisis mints exactly one authority");
    assert_eq!(guardian.state(), ContinuityState::Emergency);
    assert!(authority.is_automatic());
    assert!(guardian
        .corroborate_emergency(
            identity(1, 30_000),
            EmergencyEvidence {
                pressure_sample_fresh: true,
                raw_pressure: 0.95,
                kernel_critical: true,
                memory_regime: crisis(),
                p_oom_30s: 0.95,
            },
        )
        .is_none());
}

#[test]
fn manual_purge_is_typed_and_harmful_outcome_opens_circuit() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    guardian.observe_preflight(&graph, healthy(1, 30_000));
    let authority = guardian
        .manual_purge_authority(identity(1, 30_000))
        .expect("manual authority");
    assert!(!authority.is_automatic());

    guardian.begin_purge_outcome(
        authority,
        ContinuityOutcomeSample {
            pressure: 0.90,
            swap_bytes: 4 * GIB,
            p95_ms: 40.0,
            jitter_ms: 2.0,
            refaults_per_sec: 1_000.0,
            media_underruns: 0,
        },
    );
    guardian.observe_purge_outcome(
        60_000,
        ContinuityOutcomeSample {
            pressure: 0.88,
            swap_bytes: 3 * GIB,
            p95_ms: 70.0,
            jitter_ms: 5.0,
            refaults_per_sec: 2_000.0,
            media_underruns: 1,
        },
    );
    assert!(matches!(
        guardian.purge_circuit_state(60_000),
        PurgeCircuitState::Open { .. }
    ));
}

#[test]
fn purge_outcomes_are_sampled_once_at_five_fifteen_and_thirty_seconds() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    guardian.observe_preflight(&graph, healthy(1, 30_000));
    let authority = guardian
        .manual_purge_authority(identity(1, 30_000))
        .expect("manual authority");
    let baseline = ContinuityOutcomeSample {
        pressure: 0.9,
        swap_bytes: 1024,
        p95_ms: 40.0,
        jitter_ms: 2.0,
        refaults_per_sec: 100.0,
        media_underruns: 0,
    };
    guardian.begin_purge_outcome(authority, baseline);

    assert!(guardian.observe_purge_outcome(34_999, baseline).is_none());
    assert_eq!(
        guardian
            .observe_purge_outcome(35_000, baseline)
            .expect("5s sample")
            .horizon_ms,
        5_000
    );
    assert!(guardian.observe_purge_outcome(40_000, baseline).is_none());
    assert_eq!(
        guardian
            .observe_purge_outcome(45_000, baseline)
            .expect("15s sample")
            .horizon_ms,
        15_000
    );
    assert!(guardian.observe_purge_outcome(55_000, baseline).is_none());
    assert_eq!(
        guardian
            .observe_purge_outcome(60_000, baseline)
            .expect("30s sample")
            .horizon_ms,
        30_000
    );
    assert!(guardian.observe_purge_outcome(61_000, baseline).is_none());
}

#[test]
fn quiescence_parks_only_after_rollout_and_event_wakes_immediately() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=520 {
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 2_000));
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Canary);
    for case in 1..=5_000 {
        let cycle = 520 + case;
        guardian.observe_preflight(&graph, healthy(cycle, 1_000_000 + case * 1_000));
        if guardian.rollout_phase() == ContinuityRolloutPhase::Active {
            break;
        }
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Active);

    let budget = guardian.observe_preflight(&graph, healthy(6_000, 6_100_000));
    assert_eq!(budget.state, ContinuityState::Quiescent);
    assert!(budget.deep_models_parked);
    assert_eq!(budget.fallback_poll, Duration::from_secs(10));

    let mut event = healthy(6_001, 6_100_001);
    event.wake_event = true;
    event.useful_proposals = true;
    let awake = guardian.observe_preflight(&graph, event);
    assert_eq!(awake.state, ContinuityState::Nominal);
    assert!(!awake.deep_models_parked);
}

#[test]
fn adaptive_budget_rolls_back_to_shadow_on_p95_regression_over_baseline() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=520 {
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 2_000));
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Canary);

    let mut regressed = healthy(521, 1_040_100);
    regressed.p95_cycle_ms = 50.0;
    guardian.observe_preflight(&graph, regressed);
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
}

#[test]
fn shadow_health_window_restarts_after_stutter() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=500 {
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 2_000));
    }
    let mut stutter = healthy(501, 1_002_000);
    stutter.stutter_risk = true;
    guardian.observe_preflight(&graph, stutter);
    for cycle in 502..=520 {
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 2_000));
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
}

#[test]
fn duplicate_preflight_does_not_shorten_shadow_cycle_requirement() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=300 {
        let input = healthy(cycle, cycle * 4_000);
        guardian.observe_preflight(&graph, input);
        guardian.observe_preflight(&graph, input);
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
}

#[test]
fn older_preflight_cannot_make_the_current_cycle_count_again() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=300 {
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 4_000));
        guardian.observe_preflight(&graph, healthy(cycle - 1, cycle * 4_000));
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 4_000));
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
}

#[test]
fn duplicate_preflight_does_not_shorten_canary_case_requirement() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=520 {
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 2_000));
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Canary);
    for cycle in 521..=770 {
        let input = healthy(cycle, cycle * 2_000);
        guardian.observe_preflight(&graph, input);
        guardian.observe_preflight(&graph, input);
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Canary);
}

#[test]
fn active_media_without_underrun_measurements_cannot_validate_rollout() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=520 {
        let mut input = healthy(cycle, cycle * 2_000);
        input.media_active = true;
        guardian.observe_preflight(&graph, input);
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
    assert_eq!(guardian.rollout_blocker(), "audio-health-unavailable");
}

#[test]
fn late_bad_preflight_still_cancels_rollout_and_good_repeat_cannot_repair_it() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=520 {
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 2_000));
    }
    let input = healthy(521, 1_042_000);
    guardian.observe_preflight(&graph, input);
    guardian.observe_preflight(
        &graph,
        ContinuityInput {
            stutter_risk: true,
            ..input
        },
    );
    guardian.observe_preflight(&graph, input);
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
    assert_eq!(guardian.rollout_blocker(), "health-regression");
    for cycle in 522..=1_020 {
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 2_000));
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
    guardian.observe_preflight(&graph, healthy(1_021, 2_042_000));
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Canary);
}

#[test]
fn fresh_audio_counter_detects_increments_and_resets_but_not_missing_placeholder_zero() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=520 {
        let input = ContinuityInput {
            media_underruns_fresh: true,
            media_underruns_total: 5,
            ..healthy(cycle, cycle * 2_000)
        };
        guardian.observe_preflight(&graph, input);
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Canary);
    let mut input = healthy(521, 1_042_000);
    input.media_active = true;
    input.media_underruns_fresh = true;
    input.media_underruns_total = 5;
    guardian.observe_preflight(&graph, input);
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Canary);
    input.identity = identity(522, 1_044_000);
    input.media_underruns_total = 6;
    guardian.observe_preflight(&graph, input);
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
    assert_eq!(guardian.rollout_blocker(), "health-regression");
    // Silence without a measurement must not overwrite the observed counter.
    guardian.observe_preflight(&graph, healthy(523, 1_046_000));
    input.identity = identity(524, 1_048_000);
    guardian.observe_preflight(&graph, input);
    assert_ne!(guardian.rollout_blocker(), "health-regression");
    input.identity = identity(525, 1_050_000);
    input.media_underruns_total = 0;
    guardian.observe_preflight(&graph, input);
    assert_eq!(guardian.rollout_blocker(), "health-regression");
}

#[test]
fn measured_audio_without_a_nominal_baseline_cannot_promote_the_budget() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));
    for cycle in 1..=520 {
        let input = ContinuityInput {
            media_active: true,
            media_underruns_fresh: true,
            ..healthy(cycle, cycle * 2_000)
        };
        guardian.observe_preflight(&graph, input);
    }
    assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
    assert_eq!(guardian.rollout_blocker(), "baseline-pending");
}

#[test]
fn authority_boundary_changes_and_wake_reset_rollout_evidence() {
    for boundary in 0..3 {
        let graph = graph(16, 4, 11);
        let mut guardian = ContinuityGuardian::new(identity(0, 0));
        for cycle in 1..=520 {
            guardian.observe_preflight(&graph, healthy(cycle, cycle * 2_000));
        }
        assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Canary);
        let mut input = healthy(520, 1_040_001);
        match boundary {
            0 => input.identity.daemon_epoch += 1,
            1 => input.identity.capability_revision += 1,
            _ => input.system_wake = true,
        }
        guardian.observe_preflight(&graph, input);
        assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
        input.system_wake = false;
        for cycle in 521..=540 {
            input.identity.cycle = cycle;
            input.identity.monotonic_ms = cycle * 2_000;
            guardian.observe_preflight(&graph, input);
        }
        assert_eq!(guardian.rollout_phase(), ContinuityRolloutPhase::Shadow);
    }
}

/// `continuity_purges_blocked_total` reads as "purges Apollo wanted and was
/// refused". Measured on the live daemon 2026-09-05, it is the cycle counter
/// wearing another name:
///
/// ```text
/// cycles= 12909  purge_blocked= 12908  delta= 1
/// cycles= 12911  purge_blocked= 12910  delta= 1
/// ```
///
/// `corroborate_emergency` runs every cycle, finds no OOM emergency — which is
/// the healthy answer — and counts that as a blocked purge. A dashboard then
/// shows `B12k` on an idle machine, and a reader has no way to tell an alarming
/// number from an inevitable one.
///
/// A refusal is a refusal of something wanted. No emergency is not a refusal.
#[test]
fn no_emergency_is_not_a_blocked_purge() {
    let graph = graph(16, 4, 11);
    let mut guardian = ContinuityGuardian::new(identity(0, 0));

    let calm = EmergencyEvidence {
        pressure_sample_fresh: true,
        raw_pressure: 0.31,
        kernel_critical: false,
        memory_regime: crisis(),
        p_oom_30s: 0.01,
    };

    for cycle in 1..=50u64 {
        guardian.observe_preflight(&graph, healthy(cycle, cycle * 1_000));
        assert!(
            guardian
                .corroborate_emergency(identity(cycle, cycle * 1_000), calm.clone())
                .is_none(),
            "a calm cycle must not mint purge authority"
        );
    }

    assert_eq!(
        guardian.counters().purge_blocked,
        0,
        "50 healthy cycles are 50 non-events, not 50 blocked purges"
    );
}
#[test]
fn gpu_game_protection_uses_fraction_and_requires_interaction_without_media() {
    use apollo_engine::engine::continuity::interactive_gpu_workload;

    assert!(!interactive_gpu_workload(0.349, 0.10, false));
    assert!(interactive_gpu_workload(0.35, 0.10, false));
    assert!(interactive_gpu_workload(1.0, 1.0, false));
    assert!(!interactive_gpu_workload(35.0, 1.0, false));
    assert!(!interactive_gpu_workload(f64::NAN, 1.0, false));
    assert!(!interactive_gpu_workload(0.8, 0.09, false));
    assert!(!interactive_gpu_workload(0.8, 1.0, true));
}

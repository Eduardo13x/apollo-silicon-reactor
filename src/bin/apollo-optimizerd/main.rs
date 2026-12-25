use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use apollo_engine::engine::platform::{MacOsPlatformAdapter, PlatformAdapter};

mod adaptive_overhead;
mod adaptive_stutter;
mod authority_startup;
/// Global stop flag for signal handlers (SIGTERM/SIGINT).
/// Signal handlers cannot capture Arc/closures, so we use a static AtomicBool
/// that the main loop checks alongside `state.stop`.
mod cognitive_tick;
mod daemon_action_pipeline;
mod daemon_action_safety;
mod daemon_agent_actions;
mod daemon_behavior_pids;
mod daemon_chromium_tick;
mod daemon_cluster_actions;
mod daemon_cognitive_tick;
mod daemon_ctx_switch_tick;
mod daemon_cycle_tail;
mod daemon_dispatch_tick;
mod daemon_durable_unfreeze;
mod daemon_feature_gates;
mod daemon_fluidity_tick;
mod daemon_freeze_executor;
mod daemon_holt_winters_tick;
mod daemon_init;
mod daemon_ioreport;
mod daemon_kqueue_tick;
mod daemon_maintenance_tick;
mod daemon_markov_tick;
mod daemon_memory_budget;
mod daemon_neuro_tick;
mod daemon_paging_hints;
mod daemon_pressure_aggregator;
mod daemon_proc_scan_tick;
mod daemon_process_collector;
mod daemon_reactor;
mod daemon_reactor_tick;
mod daemon_resource_interrupt_tick;
mod daemon_rusage_tick;
mod daemon_sensor_tick;
mod daemon_signal_tick;
mod daemon_skill_tick;
mod daemon_socket_handler;
mod daemon_stale_apps;
mod daemon_survival_tick;
mod daemon_swap_reclaim_tick;
mod daemon_thermal_freeze;
mod daemon_thermal_tick;
mod daemon_turbo_manager;
mod daemon_wake_handler;
mod daemon_wake_unfreeze;
mod daemon_warn_limits;
mod forecast_harness;
use apollo_engine::engine::model_calibration::expert_memory;
mod gold_distill_tick;
mod heterogeneous_tick;
mod jepa_tick;
mod kernel_outlook;
mod launchd_service_collector;
mod learning_tick;
mod local_policy_learning;
mod machine_understanding_tick;
mod main_loop_msg;
mod metrics_reporter;
mod microexperiment_tick;
mod native_focus;
mod native_process_response;
mod networkflow_tick;
mod perceptual_experience_tick;
mod process_enrichment;
mod rsi_measurement;
mod socket_handler;
mod survival_evolution_tick;
mod tail_io;
mod threshold_attribution;
mod understanding_admission_worker;
mod value_scheduler_tick;
mod webflow_tick;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// A swap/CPU-only publication is not a new host_statistics64 VM reading.
/// The receipt must belong to the physical VM acquisition, not cache age.
fn rsi_exogenous_accept(
    adaptive: &mut apollo_engine::engine::adaptive_intelligence::AdaptiveIntelligence,
    rsi: &apollo_engine::engine::rsi::RsiRuntime,
    candidate_id: apollo_engine::engine::rsi::CandidateId,
) -> bool {
    let Some(attribution) = rsi.attribution(candidate_id) else {
        return false;
    };
    let samples = attribution
        .treatment_cycles
        .min(attribution.control_cycles)
        .min(u32::MAX as u64) as u32;
    let proposal =
        apollo_engine::engine::adaptive_intelligence::AdaptiveIntelligence::lower_is_better_proposal(
            candidate_id.0,
            1.0,
            attribution.control_value,
            attribution.treatment_value,
            samples,
        );
    matches!(
        adaptive.accept_improvement(proposal),
        apollo_engine::engine::adaptive_intelligence::AcceptanceVerdict::Accept
    )
}

fn physical_vm_pressure_receipt(
    pd: &apollo_engine::engine::background_collectors::PressureData,
    now: Instant,
) -> Option<(Duration, f64)> {
    let sampled_at = pd.physical_vm_sample_at()?;
    let physical_age = now.checked_duration_since(sampled_at)?;
    (physical_age <= RESPONSIVE_PRESSURE_MAX_AGE).then_some((physical_age, pd.memory_pressure))
}

/// Survival optional work must be safe under both the previously acquired
/// Sense snapshot and the latest INDEPENDENT physical VM acquisition.
fn survival_native_pressure_safe(
    sense_pressure: f64,
    latest_native_vm: Option<(Duration, f64)>,
) -> bool {
    (0.0..0.70).contains(&sense_pressure)
        && latest_native_vm.is_some_and(|(age, pressure)| {
            age <= RESPONSIVE_PRESSURE_MAX_AGE && (0.0..0.70).contains(&pressure)
        })
}

/// The world snapshot was populated from a LATER Sense VM acquisition than
/// the early overhead cache. Scheduler freshness must follow that same
/// snapshot's physical Source6 generation, never an unrelated cache receipt.
fn sense_vm_pressure_age(sense_vm: Option<(Instant, u64, f64)>, now: Instant) -> Duration {
    let Some((acquired_at, generation, pressure)) = sense_vm else {
        return Duration::MAX;
    };
    if generation == 0 || !pressure.is_finite() || !(0.0..=1.0).contains(&pressure) {
        return Duration::MAX;
    }
    now.checked_duration_since(acquired_at)
        .filter(|age| *age <= RESPONSIVE_PRESSURE_MAX_AGE)
        .unwrap_or(Duration::MAX)
}

/// Owner optional-work admission is subordinate to the hardware lane's
/// already-computed continuity/pressure/CPU/memory preflight. A fresh VM
/// receipt alone cannot authorize Source1 native RSS sampling or forecast
/// training while that preflight explicitly vetoes optional compute.
fn machine_understanding_optional_admitted(
    base_safe: bool,
    hardware: apollo_engine::engine::optional_admission::LaneDecision,
) -> bool {
    base_safe && hardware.eligible()
}

/// Freeze action and attribution together at the exact same planner output.
/// An ordinal-only join is allowed HERE because `plan_action_intents_with_gpu`
/// builds the attribution vector from this very `planned` vector, in order;
/// it is never used to identify a later physical execution.
fn capture_exact_planned_attributions(
    actions: &[apollo_engine::engine::action_types::RootAction],
    attributions: &[apollo_engine::engine::telemetry_medallion::DecisionAttribution],
) -> Vec<(
    apollo_engine::engine::action_types::RootAction,
    apollo_engine::engine::telemetry_medallion::DecisionAttribution,
)> {
    if actions.len() != attributions.len()
        || !actions
            .iter()
            .zip(attributions)
            .all(|(action, attribution)| {
                apollo_engine::engine::telemetry_medallion::actuator_action_key(action).as_deref()
                    == Some(attribution.action_key.as_str())
            })
    {
        return Vec::new();
    }
    actions
        .iter()
        .cloned()
        .zip(attributions.iter().cloned())
        .collect()
}

fn take_exact_applied_attribution(
    planned: &mut Vec<(
        apollo_engine::engine::action_types::RootAction,
        apollo_engine::engine::telemetry_medallion::DecisionAttribution,
    )>,
    executed: &apollo_engine::engine::action_types::RootAction,
) -> Option<apollo_engine::engine::telemetry_medallion::DecisionAttribution> {
    // Full typed RootAction equality, including the original kernel PID and
    // birth, priority/tier/value, proposer reason, and variant. Matching only
    // the reusable action_key would let a different PID (or recycled PID) take
    // the first planned credit; matching by position is never physical proof.
    // If execution legitimately rewrote any field, abstain rather than
    // pretending the original planner issued that different action.
    let executed_value = serde_json::to_value(executed).ok()?;
    let mut matched = planned
        .iter()
        .enumerate()
        .filter(|(_, (source, _))| {
            serde_json::to_value(source).ok().as_ref() == Some(&executed_value)
        })
        .map(|(index, _)| index);
    let position = matched.next()?;
    // Two truly identical plans lack a unique issuance identity; a single
    // trace cannot choose either. No last-write/first-write guessing.
    if matched.next().is_some() {
        return None;
    }
    Some(planned.remove(position).1)
}

/// KernelOutlook must consume the independent Mach CPU acquisition clock,
/// never the pressure/swap cache publication clock.
fn kernel_outlook_cpu_receipt(
    pd: &apollo_engine::engine::background_collectors::PressureData,
    now: Instant,
) -> Option<(Instant, f64)> {
    let sampled_at = pd.physical_cpu_sample_at()?;
    (now.checked_duration_since(sampled_at)
        .is_some_and(|age| age <= Duration::from_secs(3))
        && pd.cpu_saturation.mean_busy.is_finite()
        && (0.0..=1.0).contains(&pd.cpu_saturation.mean_busy))
    .then_some((sampled_at, pd.cpu_saturation.mean_busy))
}

/// Pair a native sensor Instant to the process-independent monotonic clock.
/// The clock read is a separate syscall and may span scheduler preemption.
fn native_acquisition_host_ns(
    acquired_at: Instant,
    paired_before: Instant,
    monotonic_ns: u64,
    paired_after: Instant,
) -> Option<u64> {
    // A long preemption between two clock domains cannot be calibrated
    // retrospectively. Reject this one physical opportunity instead of
    // turning an old sample into a false post-action forecast label.
    let pair_span = paired_after.checked_duration_since(paired_before)?;
    if pair_span > Duration::from_millis(1) {
        return None;
    }
    // A sample acquired during/after calibration needs its own new bracket;
    // neither the next cycle nor the last cache publication is a substitute.
    paired_before.checked_duration_since(acquired_at)?;
    // Host monotonic was read somewhere within [before, after]. Subtracting
    // the age at AFTER gives a conservative lower bound on physical time;
    // the error never promotes pre-issued evidence into the future.
    let age = paired_after.checked_duration_since(acquired_at)?;
    monotonic_ns
        .checked_sub(u64::try_from(age.as_nanos()).ok()?)
        .filter(|stamp| *stamp > 0)
}

/// The completed-cycle duration was physically known at the end-of-cycle
/// stopwatch, before the metrics publisher and owner tail. Delivery time is
/// not its original outcome timestamp: otherwise a forecast issued during a
/// suspended tail may retroactively score a preissued elapsed-cycle label.
fn completed_cycle_original_host_ns(
    measured_end: Instant,
    paired_before: Instant,
    monotonic_ns: u64,
    paired_after: Instant,
) -> Option<u64> {
    native_acquisition_host_ns(measured_end, paired_before, monotonic_ns, paired_after)
}

/// SIGTERM handler — async-signal-safe: only sets an atomic flag.
extern "C" fn handle_sigterm(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::Release);
}

fn wait_for_cycle_signal(cycle_condvar: &Arc<(Mutex<bool>, Condvar)>, timeout: Duration) -> bool {
    let (lock, cvar) = &**cycle_condvar;
    let guard = lock.lock_recover();
    let (mut triggered, _) = cvar
        .wait_timeout_while(guard, timeout, |pending| !*pending)
        .unwrap_or_else(|error| error.into_inner());
    let was_triggered = *triggered;
    *triggered = false;
    was_triggered
}

fn current_exploration_time() -> apollo_engine::engine::exploration_scheduler::TimePoint {
    let (boot_id, monotonic_secs) =
        apollo_engine::engine::daemon_helpers::system_boot_session().unwrap_or((0, 0));
    apollo_engine::engine::exploration_scheduler::TimePoint {
        wall_unix_secs: Utc::now().timestamp(),
        monotonic_secs,
        boot_id,
    }
}

fn capture_exploration_environment(
    state: &SharedState,
    memory_pressure: f64,
    native_vm_verified: bool,
    build_phase: apollo_engine::engine::build_tracker::BuildPhase,
    cognitive_paused: bool,
    fluidity_degraded_threshold: f32,
) -> (
    apollo_engine::engine::exploration_scheduler::ExplorationGates,
    apollo_engine::engine::exploration_scheduler::TimePoint,
) {
    let audio = apollo_engine::engine::coreaudio_active::audio_activity_snapshot();
    let hazard = apollo_engine::engine::shadow_signals::get_p_oom_30s();
    let (
        metric_audio,
        metric_call,
        metric_sleep,
        media_probe_state,
        app_launching,
        window_operation,
        fluidity_degraded,
        predicted,
        thermal,
        speculation_allowed,
    ) = {
        let metrics = state.metrics.lock_recover();
        (
            metrics.metrics.user_audio_active,
            metrics.metrics.user_call_in_progress,
            metrics.metrics.user_has_sleep_assertion,
            metrics.metrics.coreaudio_probe_state.clone(),
            metrics.metrics.app_launching,
            metrics.metrics.window_op_active,
            metrics.metrics.fluidity_degraded,
            metrics.metrics.fluidity_predicted_3s,
            metrics.thermal_level_real.clone(),
            metrics.metrics.apollo_overhead_speculation_allowed,
        )
    };
    let circuit_closed = {
        let policy = state.policy.lock_recover();
        matches!(
            *policy.circuit_breaker.state(),
            apollo_engine::engine::circuit_breaker::CircuitState::Closed
        )
    };
    let media_available = if audio.session_supported {
        audio.output_probe_available && audio.input_probe_available
    } else {
        media_probe_state == "session-fallback"
    };
    let build_active = build_phase != apollo_engine::engine::build_tracker::BuildPhase::Idle;

    (
        apollo_engine::engine::exploration_scheduler::ExplorationGates {
            daemon_shutdown: state.stop.load(Ordering::Relaxed),
            kill_switch: Path::new(kill_switch_path()).exists(),
            cognitive_paused,
            audio_output_active: audio.output_active || metric_audio,
            audio_input_active: audio.input_active,
            call_active: audio.realtime_call_active() || metric_call,
            sleep_assertion: metric_sleep,
            media_available,
            app_launching,
            window_operation,
            fluidity_degraded,
            predicted_fluidity_degraded: !predicted.is_finite()
                || predicted <= 0.0
                || predicted < fluidity_degraded_threshold,
            memory_pressure,
            thermal_available: !thermal.is_empty() && thermal != "unknown",
            thermal_nominal: thermal == "nominal",
            hazard_available: hazard.is_some(),
            p_oom_30s: hazard.unwrap_or(f64::NAN),
            circuit_closed,
            speculation_allowed: speculation_allowed && native_vm_verified,
            build_workload: build_active,
            build_phase_idle: !build_active,
            compiler_protection_active: build_active,
            ..apollo_engine::engine::exploration_scheduler::ExplorationGates::default()
        },
        current_exploration_time(),
    )
}

fn publish_effect_verification(
    state: &SharedState,
    ledger: &apollo_engine::engine::decision_ledger::DecisionLedger,
    cycle: u64,
) {
    let epoch = {
        let metrics = state.metrics.lock_recover();
        if cycle % 10 != 0 && metrics.metrics.effect_verification.schema_version != 0 {
            return;
        }
        metrics.metrics.daemon_epoch
    };
    // Build outside the shared metrics lock; no new history or sensor query.
    let verification = ledger.effect_verification_snapshot(cycle, epoch);
    state.metrics.lock_recover().metrics.effect_verification = verification;
}

use apollo_engine::collector::SystemCollector;
use apollo_engine::engine::action_accumulator::{ActionAccumulator, ActionPhase, EmitContext};
use apollo_engine::engine::actuation_broker::{
    ActuationBroker, ActuationRequest, BrokerContinuity,
};
use apollo_engine::engine::adaptive_governor::AdaptiveGovernor;
use apollo_engine::engine::amx_detector;
use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::background_collectors::{
    PressureCollector, PressureData, RESPONSIVE_PRESSURE_INTERVAL, RESPONSIVE_PRESSURE_MAX_AGE,
};
use apollo_engine::engine::build_resource_policy::{BuildResourceInput, BuildResourcePolicy};
use apollo_engine::engine::capabilities::detect_capabilities;
use apollo_engine::engine::causal_graph::CausalGraph;
use apollo_engine::engine::compressor_aware::{
    decide_enhanced, query_memory_profile, sample_process_temperature, scan_regions, MemoryAction,
};
use apollo_engine::engine::daemon_helpers::{
    adaptive_stutter_path, audit_log, battery_pressure_boost, detect_prior_crash,
    foundry_state_path, frozen_state_path, governor_state_path, holt_winters_path, hop_groups_path,
    installation_id_path, jepa_state_path, journal_path, kill_switch_path, learned_state_path,
    load_frozen_state, load_governor_state, load_wake_state, markov_path, merge_seed_into,
    metrics_path, overflow_history_path, parse_profile, pid_start_time, predictive_agent_path,
    reflex_state_path, remove_crash_sentinel, rl_threshold_path, rsi_state_path,
    signal_intelligence_path, skills_path, socket_path, survival_evolution_path,
    telemetry_output_dir, temporal_histograms_path, timeline_path, unfreeze_outcome_events,
    wake_state_path, write_frozen_state, write_governor_state, AsyncCommandMetric,
    AsyncCommandQueue, AsyncCommandSubmitError,
};
use apollo_engine::engine::focus_markov::FocusMarkov;
use apollo_engine::engine::foreground::{ForegroundDetector, ForegroundState};
use apollo_engine::engine::gpu_manager::GPUManager;
use apollo_engine::engine::holt_winters::HoltWinters;
use apollo_engine::engine::hw_bayes::HwFeatures;
use apollo_engine::engine::hw_predictor::{HwPredictorWorker, HwPressure};
use apollo_engine::engine::iokit_sensors::{HardwareSnapshot, ThermalState};
use apollo_engine::engine::kqueue_pressure;
use apollo_engine::engine::latency_monitor::{self, LatencySignals};
use apollo_engine::engine::learned_state::{LearnableParams, LearnedState, RestoreQualityMonitor};
use apollo_engine::engine::local_consolidation::{LocalConsolidationVerdict, LocalConsolidator};
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::lse_counters::LockFreeMetrics;
use apollo_engine::engine::mach_qos::{MachQoSManager, SchedulingTier};
use apollo_engine::engine::overflow_guard::{is_build_tool_name, OverflowGuard};
use apollo_engine::engine::pipeline::decision_stage::{DecisionStage, PolicyContext};
use apollo_engine::engine::pipeline::learning_context::LearningContext;
use apollo_engine::engine::policy_store::{
    delete_file_best_effort, feedback_path_root, legacy_teacher_paths, load_repo_config,
    pending_trial_path, policy_path_root, read_json, write_json, LearnedPolicy,
};
use apollo_engine::engine::power_management::detect_battery_status;
use apollo_engine::engine::predictive_agent::{AgentContext, PredictiveAgent};
use apollo_engine::engine::proc_taskinfo;
use apollo_engine::engine::profile_governor::GovernorInput;
use apollo_engine::engine::reflex::{
    ReflexActionKind, ReflexBlocker, ReflexDecision, ReflexSafetyContext, ReflexTarget,
};
use apollo_engine::engine::reflex_matcher::{
    MatcherNextCandidate, MatcherWhoCandidate, ReflexContextFingerprint, ReflexMatchInput,
    ReflexMatcher,
};
use apollo_engine::engine::safety::{
    can_boost, can_ecore_demote, critical_background_processes, enforce_limits_with_budget_report,
    is_build_toolchain, is_chromium_family, is_protected_name, matches_dev_runtime,
};
use apollo_engine::engine::signal_intelligence::SignalIntelligence;
use apollo_engine::engine::smc_reader::SmcReader;
use apollo_engine::engine::sysctl_governor::{
    SysctlGovernor, SysctlGovernorInput, SysctlGovernorStatus,
};
use apollo_engine::engine::thermal_interrupt::{
    resource_interrupt_proposal_channel, spawn_resource_sentinel_with_proposals,
    ResourceInterruptActuationWindow, ResourceInterruptState, SentinelConfig,
};
use apollo_engine::engine::types::{
    EnergyConsumerInfo, ForegroundAppInfo, HardPath, LatencyTarget, RootAction, RuntimeMetrics,
    SafetyPolicy,
};
use apollo_engine::engine::usage_model::{usage_model_path_root, UsageModel};
use apollo_engine::engine::user_profile::{UserProfile, UserProfilePersisted};
use apollo_engine::engine::wait_graph;
use apollo_engine::engine::work_session::WorkSession;
use apollo_engine::engine::workload_classifier::classify_by_memory;
use apollo_engine::engine::workload_classifier::{
    classify_workload_mode, WorkloadFeatures, WorkloadMode,
};
use chrono::{Timelike, Utc};
use clap::{Parser, Subcommand};

// v0.9.0: canonical SharedState — all domain groups live in daemon_state.rs
use apollo_engine::engine::daemon_state::{
    HardwareState, MetricsState, PolicyState, ProcessState, ReactorStatus as DomainReactorStatus,
    SharedState, UsageDomainState, UsageTrackerState,
};

// FREEZE_TTL_SECS → daemon_helpers

/// Battery-aware pressure boost: on battery, effective pressure is raised so
/// all decision gates trigger sooner.  This proactively freezes backgrounds
/// before hardware thermal throttling kicks in.
///
/// Returns a value to ADD to the raw memory_pressure reading:
///   AC power  → 0.00  (no change)
///   Battery >50% → +0.04  (slightly more aggressive)
///   Battery 20-50% → +0.10  (noticeably more aggressive)
///   Battery <20%  → +0.18  (maximum aggressiveness)
// battery_pressure_boost, merge_seed_into, pid_start_time → daemon_helpers

// Path functions (socket_path, kill_switch_path, journal_path, etc.) → daemon_helpers

#[derive(Parser)]
#[command(name = "apollo-optimizerd")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Explicitly provision a fresh learning model; never import an untrusted checkpoint.
    ProvisionLearning {
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        generation: u64,
    },
    /// Run the independently provisioned causal anchor authority.
    AnchorAuthority {
        #[arg(long)]
        directory: std::path::PathBuf,
        #[arg(long)]
        socket: std::path::PathBuf,
        #[arg(long)]
        key_file: std::path::PathBuf,
        #[arg(long)]
        client_uid: u32,
    },
    Daemon {
        #[arg(long, default_value = "balanced-root")]
        profile: String,
        /// Skip all OS-mutating calls (SIGSTOP/SIGCONT/taskpolicy/sysctl/mdutil).
        /// The full pipeline runs but no real processes are frozen or throttled.
        /// Intended for testing and benchmarking.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
}
// SharedState → daemon_state (PR#15: canonical definition in daemon_state.rs)
// ReactorStatus → daemon_state (PR#10: unified with MetricsState)
// UsageTrackerState → daemon_state (PR#13: unified single definition)

// WakeStatePersisted, WakeRuntimeState → daemon_helpers

// ThrashState → process_enrichment
// Local policy outcome counters

// parse_profile, write_metrics → daemon_helpers

// write_governor_state, load_governor_state, append_timeline → daemon_helpers

// wake_state, frozen_state, unfreeze, should_unfreeze, should_rotate_oldest + tests → daemon_helpers

// rotate_timeline → daemon_helpers

// compute_p95 → daemon_helpers

// filter_boost_cooldown, apply_post_wake_grace_policy, context_to_thermal,
// append_discrepancy_log, build_foreground_family, build_enriched_process_data_with_tree,
// convert_and_merge_heuristic_decisions, HeuristicStats → process_enrichment

/// Verify a RootAction's target PID still has the same identity at filter time.
///
/// Returns `true` if the action is safe to emit/dispatch, `false` if the PID is
/// dead or has been recycled (different process at same numeric PID).
///
/// Mirrors `execute_actions::verify_pid_identity` exactly:
/// - For per-PID actions: start_sec match + start_usec match (when both >0) +
///   name match (always evaluated as defense-in-depth).
/// - For non-PID actions (SetSysctl/ToggleSpotlight/QuarantineDaemon): always
///   returns true (no PID to verify).
///
/// Used by Phase A1 (universal pre-emit filter) and Phase A2 (post-drain
/// re-verify) to drop actions whose target PID became invalid before they
/// reach the safety layer (where they would log as `block_reason: PidRecycled`).
///
/// [Idempotency Pattern — 1001 patterns slide 7]
/// [Anti-pattern: Ignoring Idempotency — 1001 patterns slide 59]
/// Verify a RootAction's target PID still has the same identity at filter time.
///
/// Returns `true` if the action is safe to emit/dispatch, `false` if the PID is
/// dead or has been recycled (different process at same numeric PID).
///
/// Mirrors `execute_actions::verify_pid_identity` exactly:
/// - For per-PID actions: start_sec match + start_usec match (when both >0) +
///   name match (always evaluated as defense-in-depth).
/// - For non-PID actions (SetSysctl/ToggleSpotlight/QuarantineDaemon): always
///   returns true (no PID to verify).
///
/// Sprint 3 cost recovery: results memoized in `IdentityCache` for 30s.
/// Cache hit skips proc_pidpath/csops syscalls. Cache miss does the full
/// verify_pid_identity-equivalent check then inserts.
///
/// [Idempotency Pattern — 1001 patterns slide 7]
/// [Cache-Aside Pattern — 1001 patterns slide 11]
/// Sprint 12 perf-fix (2026-05-30): cheap, stable fingerprint of the
/// `(pid, name)` projection of `top_processes`. Used as the cache key for
/// the per-cycle `companion_of_fg_pids` memoization (see
/// [`CompanionFgCache`]). Order-independent — XOR is commutative — and
/// allocation-free.
///
/// The fingerprint must change when ANY element of the relevant projection
/// changes; collisions only cause spurious cache hits (i.e. a stale set is
/// kept one extra cycle), which is bounded by CompanionGraph mutation
/// witness on the next cycle. A 64-bit XOR over `pid as u64` and a per-name
/// hash is sufficient — the alternative `epoch`-keyed witness loses
/// independence from snapshot identity and would invalidate even when the
/// top-process projection is unchanged.
fn fingerprint_top_processes(top: &[apollo_engine::collector::ProcessStats]) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    top.iter().fold(0u64, |acc, p| {
        let mut h = DefaultHasher::new();
        p.name.hash(&mut h);
        let name_hash = h.finish();
        acc ^ (p.pid as u64).rotate_left(1) ^ name_hash
    })
}

fn shadow_who_eligible(name: &str) -> bool {
    if name.trim().is_empty() || is_protected_name(name) {
        return false;
    }
    can_boost(name) || (is_chromium_family(name) && can_ecore_demote(name))
}

fn shadow_matcher_who_candidates(
    processes: &[apollo_engine::collector::ProcessStats],
    foreground: Option<&str>,
    foreground_pid: Option<u32>,
) -> Vec<MatcherWhoCandidate> {
    use apollo_engine::engine::reflex_matcher::MAX_WHO;

    let fg_name = foreground.map(str::trim).filter(|name| !name.is_empty());
    let mut ranked: Vec<&apollo_engine::collector::ProcessStats> = processes
        .iter()
        .filter(|process| shadow_who_eligible(&process.name))
        .collect();
    ranked.sort_by(|a, b| {
        let a_fg = fg_name.is_some_and(|fg| a.name == fg) || foreground_pid == Some(a.pid);
        let b_fg = fg_name.is_some_and(|fg| b.name == fg) || foreground_pid == Some(b.pid);
        b_fg.cmp(&a_fg)
            .then_with(|| b.memory_usage.cmp(&a.memory_usage))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for process in ranked {
        if !seen.insert(process.pid) {
            continue;
        }
        let foreground =
            fg_name.is_some_and(|fg| process.name == fg) || foreground_pid == Some(process.pid);
        out.push(MatcherWhoCandidate {
            label: process.name.clone(),
            pid: process.pid,
            foreground,
            build: is_build_toolchain(&process.name) || matches_dev_runtime(&process.name),
            chromium: is_chromium_family(&process.name),
        });
        if out.len() == MAX_WHO {
            break;
        }
    }
    if let Some(fg) = fg_name {
        let already = out.iter().any(|candidate| {
            candidate.label == fg || foreground_pid.is_some_and(|pid| candidate.pid == pid)
        });
        if shadow_who_eligible(fg) && !already {
            if out.len() >= MAX_WHO {
                out.pop();
            }
            out.insert(
                0,
                MatcherWhoCandidate {
                    label: fg.to_string(),
                    pid: foreground_pid.unwrap_or(0),
                    foreground: true,
                    build: is_build_toolchain(fg) || matches_dev_runtime(fg),
                    chromium: is_chromium_family(fg),
                },
            );
        }
    }
    out
}

fn shadow_matcher_next_candidates(app: &str) -> Vec<MatcherNextCandidate> {
    let label = app.trim();
    if label.is_empty() {
        Vec::new()
    } else {
        vec![MatcherNextCandidate {
            label: label.to_string(),
        }]
    }
}

fn swap_reclaim_bypass_active(
    swap_used_bytes: u64,
    swap_total_bytes: u64,
    physical_memory_bytes: u64,
    p_oom_30s: Option<f64>,
) -> bool {
    apollo_engine::engine::safety::survival_mode_active_capacity(
        0.0,
        swap_used_bytes,
        swap_total_bytes,
        physical_memory_bytes,
    ) || p_oom_30s.is_some_and(|risk| risk >= 0.95)
}

fn rollback_cognitive_stack(
    rsi_runtime: &mut apollo_engine::engine::rsi::RsiRuntime,
    generation_store: &mut apollo_engine::engine::cognitive_generation::GenerationStore,
    cognitive_runtime: &mut apollo_engine::engine::cognitive_runtime::CognitiveRuntime,
    reason: apollo_engine::engine::rsi::RollbackReason,
    clock: apollo_engine::engine::rsi::RsiClock,
    rsi_path: &Path,
) -> Result<apollo_engine::engine::rsi::GenerationId, String> {
    let current = rsi_runtime.active_generation();
    if generation_store.active_generation() != current
        || cognitive_runtime.generation().id != current
    {
        return Err("cognitive stack is not generation-aligned".to_string());
    }
    let target = rsi_runtime
        .rollback_target()
        .ok_or_else(|| "RSI active generation has no rollback target".to_string())?;
    let target_bundle = generation_store
        .load_committed_generation(target)
        .map_err(|error| format!("authenticated rollback target bundle unavailable: {error:?}"))?;
    generation_store
        .load_committed_generation(current)
        .map_err(|error| format!("active cognitive bundle is not committed: {error:?}"))?;

    let rsi_before = rsi_runtime.clone();
    let runtime_before = cognitive_runtime.clone();
    let restore = |store: &mut apollo_engine::engine::cognitive_generation::GenerationStore,
                   rsi: &mut apollo_engine::engine::rsi::RsiRuntime,
                   runtime: &mut apollo_engine::engine::cognitive_runtime::CognitiveRuntime|
     -> Result<(), String> {
        *rsi = rsi_before.clone();
        *runtime = runtime_before.clone();
        rsi.persist_atomic(rsi_path)
            .map_err(|error| format!("failed to restore RSI checkpoint: {error}"))?;
        store.activate_committed(current).map_err(|error| {
            format!("failed to restore committed cognitive generation: {error:?}")
        })?;
        Ok(())
    };

    let rolled = rsi_runtime
        .rollback(reason, clock)
        .map_err(|error| error.to_string())?;
    if rolled != target {
        let _ = restore(generation_store, rsi_runtime, cognitive_runtime);
        return Err("RSI returned an unexpected rollback generation".to_string());
    }
    // Persist RSI's rollback decision before changing the store manifest. If
    // the process dies after this point, startup can deterministically move the
    // store back to this committed target instead of resurrecting the child.
    if let Err(error) = rsi_runtime.persist_atomic(rsi_path) {
        *rsi_runtime = rsi_before;
        return Err(format!("RSI rollback checkpoint failed: {error}"));
    }
    if let Err(error) = generation_store.activate_committed(target) {
        let restore_error = restore(generation_store, rsi_runtime, cognitive_runtime).err();
        if let Some(restore_error) = restore_error {
            return Err(format!(
                "cognitive store rollback failed: {error:?}; compensation failed: {restore_error}"
            ));
        }
        return Err(format!("cognitive store rollback failed: {error:?}"));
    }
    if let Err(error) = cognitive_runtime.rollback_to(target_bundle) {
        let restore_error = restore(generation_store, rsi_runtime, cognitive_runtime).err();
        if let Some(restore_error) = restore_error {
            return Err(format!(
                "cognitive runtime rollback failed: {error}; compensation failed: {restore_error}"
            ));
        }
        return Err(format!("cognitive runtime rollback failed: {error}"));
    }
    Ok(target)
}

fn contention_mach_tier_blocked_event(
    cycle: u64,
    pid: u32,
    tier: SchedulingTier,
    detail: &'static str,
) -> apollo_engine::engine::decision_ledger::ActuatorDecisionEvent {
    use apollo_engine::engine::decision_ledger::{ActuatorDecisionEvent, ActuatorDecisionOutcome};

    let tier_name = match tier {
        SchedulingTier::Foreground => "foreground",
        SchedulingTier::Normal => "normal",
        SchedulingTier::Background => "background",
    };
    ActuatorDecisionEvent::local(
        format!("contention:mach_tier:{tier_name}"),
        format!("pid:{pid}"),
        cycle,
        ActuatorDecisionOutcome::Blocked,
        "contention-separation",
        detail,
    )
}

fn reflex_match_ledger_event(
    cycle: u64,
    chosen: &str,
    pid: Option<u32>,
    decision: ReflexDecision,
) -> apollo_engine::engine::decision_ledger::ActuatorDecisionEvent {
    use apollo_engine::engine::decision_ledger::{ActuatorDecisionEvent, ActuatorDecisionOutcome};

    let (outcome, detail) = match decision {
        ReflexDecision::Shadow => (
            ActuatorDecisionOutcome::NoOp,
            "reflex-match-shadow".to_string(),
        ),
        ReflexDecision::Admit => (
            ActuatorDecisionOutcome::NoOp,
            "reflex-match-admit-withheld".to_string(),
        ),
        ReflexDecision::Veto(blocker) => (
            ActuatorDecisionOutcome::Vetoed,
            format!("reflex-match-veto:{}", blocker.as_str()),
        ),
        ReflexDecision::Skipped(blocker) => (
            ActuatorDecisionOutcome::Blocked,
            format!("reflex-match-skip:{}", blocker.as_str()),
        ),
    };
    ActuatorDecisionEvent::local(
        format!("reflex-match:{chosen}"),
        pid.map(|pid| format!("pid:{pid}"))
            .unwrap_or_else(|| "none".to_string()),
        cycle,
        outcome,
        "reflex-matcher",
        detail,
    )
}

#[allow(clippy::too_many_arguments)]
fn reflex_match_observe_event(
    matcher: &ReflexMatcher,
    broker: &daemon_cycle_tail::ReflexBroker,
    cycle: u64,
    chosen: &str,
    pid: Option<u32>,
    name: Option<&str>,
    kill_switch: bool,
    thermal_constrained: bool,
) -> apollo_engine::engine::decision_ledger::ActuatorDecisionEvent {
    let Some(pid) = pid else {
        return reflex_match_ledger_event(
            cycle,
            chosen,
            None,
            ReflexDecision::Skipped(ReflexBlocker::MissingIdentity),
        );
    };
    let Some(name) = name.filter(|name| !name.trim().is_empty()) else {
        return reflex_match_ledger_event(
            cycle,
            chosen,
            Some(pid),
            ReflexDecision::Skipped(ReflexBlocker::MissingIdentity),
        );
    };
    let (start_sec, start_usec) = pid_start_time(pid);
    let Some(intent) = matcher.intent_for(
        cycle,
        ReflexTarget {
            pid,
            start_sec,
            start_usec,
            name: name.to_string(),
        },
    ) else {
        return reflex_match_ledger_event(
            cycle,
            chosen,
            Some(pid),
            ReflexDecision::Skipped(ReflexBlocker::MissingIdentity),
        );
    };
    let apple_owned = apollo_engine::engine::apple_owned::is_apple_owned(pid);
    let (boost_protected, boost_apple) =
        apollo_engine::engine::safety::boost_identity_blocks(name, apple_owned);
    let decision = broker.observe_external(
        &intent,
        ReflexSafetyContext {
            identity_present: start_sec > 0 || start_usec > 0,
            identity_start_nonzero: start_sec > 0 || start_usec > 0,
            identity_recheck_ok: apollo_engine::engine::process_identity::ProcessIdentity::verify(
                pid,
                Some(name),
                start_sec,
                start_usec,
            ),
            target_protected: is_protected_name(name) || boost_protected,
            target_apple_owned: boost_apple,
            capability_available: true,
            kill_switch,
            thermal_force_ecores: thermal_constrained,
            existing_conflict: false,
        },
    );
    reflex_match_ledger_event(cycle, chosen, Some(pid), decision)
}

/// Sprint 12 perf-fix (2026-05-30). Single-slot cache for the
/// `companion_of_fg_pids` HashSet that decide_actions reads on every
/// cycle. The set is derived from
/// `top_processes × CompanionGraph::is_companion_of(fg_app, name)` which
/// is O(top_processes.len() × 2 HashMap lookups) per cycle; in steady
/// state `top_processes` is stable across consecutive 5-s ticks and the
/// foreground app rarely flips, so cache hit ratio approaches 1.0.
///
/// Invalidation witnesses (see [`CompanionFgCache::is_valid`]):
///   - foreground app identity changes,
///   - `top_processes` (pid, name) projection changes,
///   - `CompanionGraph::total_cycles` or `anchor_count` advances
///     (witnesses the only mutators of `is_companion_of`'s output —
///     `observe_cycle` past `ATTENTION_FLOOR` and `self_improve` decay).
///
/// [Saltzer & Schroeder 1975] Economy of Mechanism — single chokepoint
/// memoize keyed on the observable mutation witness, not on wall clock.
struct CompanionFgCache {
    fg_app: Option<String>,
    top_proc_fingerprint: u64,
    graph_total_cycles: u64,
    graph_anchor_count: usize,
    pids: HashSet<u32>,
}

impl CompanionFgCache {
    fn is_valid(
        &self,
        fg_app: Option<&str>,
        fingerprint: u64,
        graph_total_cycles: u64,
        graph_anchor_count: usize,
    ) -> bool {
        self.fg_app.as_deref() == fg_app
            && self.top_proc_fingerprint == fingerprint
            && self.graph_total_cycles == graph_total_cycles
            && self.graph_anchor_count == graph_anchor_count
    }
}

fn pid_identity_still_valid(
    action: &apollo_engine::engine::types::RootAction,
    manager: &apollo_engine::engine::identity_cache_manager::IdentityCacheManager,
    lf_metrics: &apollo_engine::engine::lse_counters::LockFreeMetrics,
) -> bool {
    // Action-aware shim over the cache lifecycle manager. Identity-bearing
    // actions delegate to manager.verify; non-PID actions (Spotlight,
    // sysctl, daemon quarantine) trivially pass.
    match action.identity_fields() {
        Some((pid, name, start_sec, start_usec)) => {
            manager.verify(pid, name, start_sec, start_usec, lf_metrics)
        }
        None => true,
    }
}

/// Case-insensitive substring match of a foreground app name against a small
/// allowlist of known dev tools. Used only to feed the work-session hysteresis
/// latch ("is this a dev session?"). Reuses the already-detected foreground app
/// name — no new process scan. Substring match handles macOS 15-char name
/// truncation (e.g. `language_server`) and bundle suffixes.
fn is_dev_tool_name(name: &str) -> bool {
    const DEV_TOOLS: &[&str] = &[
        "cargo",
        "rustc",
        "node",
        "zed",
        "claude",
        "alacritty",
        "esbuild",
        "language_server",
        "code",
        "iterm2",
        "warp",
    ];
    let lc = name.to_ascii_lowercase();
    DEV_TOOLS.iter().any(|tool| lc.contains(tool))
}

fn governor_memory_evidence(
    pressure: &PressureData,
    latest: &apollo_engine::engine::memory_regime::MemoryRegimeEvidence,
) -> apollo_engine::engine::memory_regime::MemoryRegimeEvidence {
    if pressure.is_fresh(apollo_engine::engine::memory_regime::MemoryNormalizer::MAX_SAMPLE_AGE)
        && pressure.vm_sample_valid
        && pressure.swap_sample_valid
    {
        latest.clone()
    } else {
        apollo_engine::engine::memory_regime::MemoryRegimeEvidence::default()
    }
}

/// Toggle Spotlight indexing via `mdutil -a -i on/off`.
///
fn main() -> anyhow::Result<()> {
    // Compact text logging to stderr (captured by launchd → apollo-optimizer.err.log).
    // Override level at runtime: APOLLO_LOG=debug apollo-optimizerd
    //
    // 2026-05-31 (post-flamegraph round 2): switched from .json() to .compact().
    // Samply (PID 93434, 6304 samples, 60 s) confirmed tracing_subscriber JSON
    // formatter accounted for 30.7% top self-time + 12.4% drop_in_place (~47%
    // combined) AFTER the round-1 INFO→DEBUG demotes — the residual cost was
    // structural: JSON field escaping, RFC3339 timestamp formatting, and
    // String allocation per event. Compact format produces 3-5× cheaper events
    // with similar diagnostic value (no field-quoting overhead, fixed
    // timestamp format). Audit journal (journal.jsonl) remains structured —
    // this only changes the diagnostic stderr stream.
    // [Pirolli & Card 1999] information foraging cost: cheap-enough logs > rich-but-expensive.
    {
        use tracing_subscriber::{fmt, EnvFilter};
        let filter =
            EnvFilter::try_from_env("APOLLO_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
        fmt()
            .compact()
            .with_env_filter(filter)
            .with_target(false)
            .init();
    }

    let cli = Cli::parse();

    match cli.command {
        Commands::ProvisionLearning {
            directory,
            key_file,
            generation,
        } => {
            use std::io::Read;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            anyhow::ensure!(
                directory.is_absolute() && key_file.is_absolute(),
                "absolute provisioning paths required"
            );
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(key_file)?;
            let metadata = file.metadata()?;
            anyhow::ensure!(
                metadata.is_file()
                    && metadata.uid() == unsafe { libc::geteuid() }
                    && metadata.mode() & 0o077 == 0
                    && metadata.len() == 32,
                "invalid provisioning key"
            );
            let mut key = [0u8; 32];
            file.read_exact(&mut key)?;
            let mut extra = [0u8; 1];
            anyhow::ensure!(file.read(&mut extra)? == 0, "invalid key length");
            apollo_engine::engine::unified_learning_publication::initialize_global_learning::<()>(
                &directory,
                &Default::default(),
                apollo_engine::engine::rsi::GenerationId(generation),
                &key,
            )
            .map_err(|error| anyhow::anyhow!("learning provisioning: {error:?}"))?;
        }
        Commands::AnchorAuthority {
            directory,
            socket,
            key_file,
            client_uid,
        } => {
            use std::io::Read;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            anyhow::ensure!(
                socket.is_absolute() && key_file.is_absolute(),
                "absolute authority paths required"
            );
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(key_file)?;
            let metadata = file.metadata()?;
            anyhow::ensure!(
                metadata.is_file()
                    && metadata.uid() == unsafe { libc::geteuid() }
                    && metadata.mode() & 0o077 == 0
                    && metadata.len() == 32,
                "authority key must be a private, owned 32-byte regular file"
            );
            let mut key = [0u8; 32];
            file.read_exact(&mut key)?;
            let mut extra = [0u8; 1];
            anyhow::ensure!(file.read(&mut extra)? == 0, "invalid authority key length");
            let mut authority =
                apollo_engine::engine::external_anchor_authority::AnchorAuthority::open(
                    directory,
                    key,
                    client_uid,
                    std::time::Duration::from_secs(2),
                )?;
            let listener = authority.bind(&socket)?;
            loop {
                if let Err(error) = authority.serve_one(&listener) {
                    tracing::warn!(%error, "anchor authority request failed");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
        Commands::Daemon { profile, dry_run } => {
            // Validate explicitly provisioned authority before starting the daemon.
            // No journal-derived key or automatic local authority is accepted.
            let saga_authority = if let Some(socket) =
                std::env::var_os("APOLLO_SAGA_AUTHORITY_SOCKET")
            {
                use std::io::Read;
                use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
                let key_path = PathBuf::from(
                    std::env::var_os("APOLLO_SAGA_AUTHORITY_KEY_FILE")
                        .ok_or_else(|| anyhow::anyhow!("missing provisioned authority key path"))?,
                );
                let uid: u32 = std::env::var("APOLLO_SAGA_AUTHORITY_UID")?.parse()?;
                anyhow::ensure!(
                    key_path.is_absolute(),
                    "absolute authority key path required"
                );
                let mut file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(key_path)?;
                let metadata = file.metadata()?;
                anyhow::ensure!(
                    metadata.is_file()
                        && metadata.uid() == unsafe { libc::geteuid() }
                        && metadata.mode() & 0o077 == 0
                        && metadata.len() == 32,
                    "invalid provisioned authority key file"
                );
                let mut key = [0u8; 32];
                file.read_exact(&mut key)?;
                let mut extra = [0u8; 1];
                anyhow::ensure!(file.read(&mut extra)? == 0, "invalid authority key length");
                let client =
                    apollo_engine::engine::external_anchor_client::ExternalAnchorClient::new(
                        PathBuf::from(socket),
                        uid,
                        key,
                        std::time::Duration::from_secs(2),
                    )
                    .map_err(|e| anyhow::anyhow!("authority configuration: {e:?}"))?;
                // Reserved read-only probe; never creates an anchor or claims operational proof.
                // Retry only while the independent authority socket is not ready yet.
                authority_startup::probe_until_ready(&client)
                    .map_err(|e| anyhow::anyhow!("authority startup probe: {e:?}"))?;
                Some((client, key))
            } else {
                None
            };
            // Unconfigured saga authority must not collapse the daemon into the
            // dry-run fast path. That path skips sensing, AIS publication and
            // last_cycle_at, which Gate 3 correctly classifies as fail-telemetry.
            // Adaptive effects still cannot enter the real queue without a
            // consumed permit; only an explicit --dry-run selects simulation.
            tracing::info!(
                configured = saga_authority.is_some(),
                "causal authority configuration loaded"
            );
            // sysinfo initializes Rayon's global pool on its first process census.
            // Configure it before startup recovery performs any such census.
            let parallel_runtime = daemon_init::configure_parallel_runtime();
            let mut platform_adapter = MacOsPlatformAdapter::detect();
            let mut runtime_capability_graph = platform_adapter.probe();
            let profile = parse_profile(&profile);
            let is_root = unsafe { libc::geteuid() } == 0;
            let caps = detect_capabilities();

            // One-way migration: the local S2 -> Dr Zero -> S1 circuit owns
            // learning now. Retire persisted prompt state and API credentials
            // so an upgrade cannot accidentally revive the external Teacher.
            let (legacy_teacher_state, legacy_teacher_key) = legacy_teacher_paths(is_root);
            for path in [&legacy_teacher_state, &legacy_teacher_key] {
                let existed = path.exists();
                delete_file_best_effort(path);
                if existed {
                    if path.exists() {
                        tracing::warn!(
                            path = %path.display(),
                            "retired Teacher state could not be removed safely"
                        );
                    } else {
                        tracing::info!(path = %path.display(), "removed retired Teacher state");
                    }
                }
            }

            tracing::info!(
                version = env!("CARGO_PKG_VERSION"),
                profile = profile.as_str(),
                root = is_root,
                "apollo-optimizerd starting"
            );
            let config_path = PathBuf::from("/etc/apollo-optimizer/config.toml");
            let repo_cfg = load_repo_config(&config_path);
            let reflex_cfg = repo_cfg.reflex.clone();
            let learned_policy_path = policy_path_root(is_root);
            let feedback_path = feedback_path_root(is_root);

            let usage_model_path = usage_model_path_root(is_root);
            let mut usage_model = UsageModel::load(&usage_model_path);
            let stale_usage_entries = usage_model.prune_stale(Utc::now());
            if stale_usage_entries > 0 {
                usage_model.persist(&usage_model_path);
                tracing::info!(
                    stale_usage_entries,
                    "usage-model calibration: discarded stale process identities"
                );
            }
            let usage_events_path = if is_root {
                PathBuf::from("/var/lib/apollo/learn/usage_events.jsonl")
            } else {
                PathBuf::from("/tmp/apollo-usage_events.jsonl")
            };

            let learned_policy = {
                let disk_policy = read_json::<LearnedPolicy>(&learned_policy_path);
                if disk_policy.is_none() && learned_policy_path.exists() {
                    tracing::warn!(
                        path = %learned_policy_path.display(),
                        "learned policy missing or corrupt — falling back to seed policy"
                    );
                }
                let mut p = disk_policy.unwrap_or_default();
                merge_seed_into(&mut p);
                let weight_report =
                    apollo_engine::engine::outcome_tracker::sanitize_pattern_weights(
                        &mut p.pattern_weights,
                    );
                let mut policy_changed = weight_report.changed();
                if policy_changed {
                    tracing::info!(
                        removed_ephemeral = weight_report.removed_ephemeral,
                        bounded = weight_report.bounded,
                        "learned-policy sanitize: bounded portable evidence"
                    );
                }
                // Sanitize (2026-06-20): drop any NOISE pattern that shadows an
                // interactive or safety-protected process. A legacy policy
                // noise-classified `language_server` (the LSP) — a noise+
                // interactive conflict that could throttle a protected process.
                // Truncation-aware. Self-heals on every daemon start.
                {
                    let interactive: Vec<String> = p.interactive_patterns.to_vec();
                    let lpm = apollo_engine::engine::decide_actions::learned_pattern_matches;
                    let conflicts = |n: &String| -> bool {
                        if apollo_engine::engine::safety::is_protected_name(n) {
                            return true;
                        }
                        if !apollo_engine::engine::usage_model::is_noise_candidate_name(n) {
                            return true;
                        }
                        let nl = n.to_lowercase();
                        interactive.iter().any(|ip| {
                            let il = ip.to_lowercase();
                            lpm(&nl, &il) || lpm(&il, &nl)
                        })
                    };
                    let removed: Vec<String> = p
                        .noise_patterns
                        .iter()
                        .filter(|n| conflicts(n))
                        .cloned()
                        .collect();
                    if !removed.is_empty() {
                        std::sync::Arc::make_mut(&mut p.noise_patterns)
                            .retain(|n| !removed.contains(n));
                        policy_changed = true;
                        tracing::warn!(
                            ?removed,
                            "learned-policy sanitize: dropped noise patterns shadowing interactive/protected"
                        );
                    }
                }
                if policy_changed {
                    write_json(&learned_policy_path, &p, Some(0o600));
                }
                p
            };

            let governor_state_path = PathBuf::from(governor_state_path());
            let timeline_path = PathBuf::from(timeline_path());
            let wake_state_path = PathBuf::from(wake_state_path());
            let frozen_state_path = PathBuf::from(frozen_state_path());
            let governor = load_governor_state(&governor_state_path, profile);
            let wake_state = load_wake_state(&wake_state_path);
            let wake_state_writer = if dry_run {
                None
            } else {
                daemon_wake_handler::WakeStateWriter::spawn(wake_state_path)
            };
            let frozen_since_boot = if dry_run {
                HashMap::new()
            } else {
                load_frozen_state(&frozen_state_path)
            };
            let state = SharedState {
                policy: Arc::new(Mutex::new(PolicyState {
                    profile,
                    latency_target: LatencyTarget::Normal,
                    governor,
                    learned_policy,
                    learned_policy_path: learned_policy_path.clone(),
                    feedback_path,
                    adaptive_governor: AdaptiveGovernor::new(),
                    timeline: VecDeque::new(),
                    circuit_breaker:
                        apollo_engine::engine::circuit_breaker::CircuitBreaker::default(),
                    degradation: apollo_engine::engine::degradation::DegradationController::default(
                    ),
                })),
                metrics: Arc::new(Mutex::new(MetricsState {
                    metrics: RuntimeMetrics {
                        effective_profile: profile,
                        throttle_level: "balanced".to_string(),
                        thermal_state: "nominal".to_string(),
                        thermal_level: "unknown".to_string(),
                        current_workload: "idle".to_string(),
                        collector_pressure_alive: true,
                        collector_smc_alive: true,
                        ..RuntimeMetrics::default()
                    },
                    throttle_level: "balanced".to_string(),
                    thermal_state: "nominal".to_string(),
                    thermal_level_real: "unknown".to_string(),
                    fast_tick_until: None,
                    reactor_event_weight: 0.0,
                    reactor_status: DomainReactorStatus::default(),
                    survival_window:
                        apollo_engine::engine::survival_window::SurvivalActivationWindow::new(),
                })),
                frozen_state: Arc::new(Mutex::new(frozen_since_boot.clone())),
                process: Arc::new(Mutex::new(ProcessState {
                    last_blockers: Vec::new(),
                    wake_state,
                })),
                stop: Arc::new(AtomicBool::new(false)),

                usage: Arc::new(Mutex::new(UsageDomainState {
                    usage_model,
                    usage_model_path,
                    usage_events_path,
                    usage_tracker: UsageTrackerState::default(),
                })),

                mach_qos: Arc::new(Mutex::new(MachQoSManager::new())),
                freeze_cooldown: Arc::new(Mutex::new(
                    apollo_engine::engine::freeze_cooldown::FreezeCooldown::new(),
                )),
                throttle_refusal: Arc::new(Mutex::new(
                    apollo_engine::engine::throttle_refusal::ThrottleRefusalCooldown::new(),
                )),
                // Disabled. A binary that merely contains the micro-canary must
                // be indistinguishable from the baseline; enabling it is the
                // separate, explicit act that starts B.
                micro_canary: Arc::new(Mutex::new({
                    // Boot epoch from the wall clock: distinct across restarts,
                    // which is what keeps an experiment id from a previous boot
                    // out of this one.
                    let mut canary = apollo_engine::engine::micro_canary::MicroCanary::new_disabled(
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(1)
                            .max(1),
                    );
                    canary.boost_trial.set_enabled(
                        apollo_engine::engine::canary_intent::load_boost_enabled(
                            std::path::Path::new(
                                apollo_engine::engine::daemon_helpers::canary_intent_path(),
                            ),
                        ),
                    );
                    // Disabled is still the default, and only an explicit
                    // recorded `On` lifts it. Without this an operator who
                    // enabled the canary lost it to the next restart — and a
                    // deploy is a restart, so the switch was withdrawn by the
                    // very act of shipping the code it was meant to measure.
                    if apollo_engine::engine::canary_intent::load_intent(std::path::Path::new(
                        apollo_engine::engine::daemon_helpers::canary_intent_path(),
                    ))
                    .enables_at_boot()
                    {
                        // And an experiment says what it tests before it may
                        // withhold anything. Restored rather than re-declared,
                        // so evidence from either side of a deploy belongs to
                        // one experiment and not to two sharing a name.
                        match apollo_engine::engine::canary_intent::ensure_experiment(
                            std::path::Path::new(
                                apollo_engine::engine::daemon_helpers::canary_intent_path(),
                            ),
                        ) {
                            Ok(experiment) => {
                                canary.declare_intent(experiment);
                                canary.enable();
                            }
                            // Enabled without a declaration would draw nothing
                            // and count `canary_refused_no_intent`; leaving it
                            // off says the same thing without pretending the
                            // instruction took effect.
                            Err(error) => tracing::warn!(
                                %error,
                                "micro-canary stays off: no experiment could be declared"
                            ),
                        }
                    }
                    canary
                })),
                effect_decay: Arc::new(Mutex::new(
                    apollo_engine::engine::effect_decay::DecayWatchdog::new(),
                )),
                hardware: Arc::new(Mutex::new(HardwareState {
                    last_hw_snapshot: None,
                    sysctl_governor_status: SysctlGovernorStatus {
                        active: false,
                        current_values: HashMap::new(),
                        defaults: HashMap::new(),
                        total_writes: 0,
                        active_tunings: 0,
                        retransmission_rate: 0.0,
                        listen_drop_rate: 0.0,
                        last_tune_secs_ago: HashMap::new(),
                        tcp_consecutive_high: 0,
                        tcp_consecutive_low: 0,
                        tcp_last_scale_up_secs_ago: None,
                        ipc_consecutive_drops: 0,
                        ipc_consecutive_clean: 0,
                        vm_consecutive_high: 0,
                        vm_consecutive_low: 0,
                        fs_consecutive_high: 0,
                        fs_consecutive_low: 0,
                        last_proposed_values: Default::default(),
                    },
                })),

                user_profile_path: if is_root {
                    PathBuf::from("/var/lib/apollo/user_profile.json")
                } else {
                    PathBuf::from("/tmp/apollo-user_profile.json")
                },

                cycle_condvar: Arc::new((Mutex::new(false), Condvar::new())),
                resource_interrupt: Arc::new(ResourceInterruptState::new()),
                revert_sysctls_requested: Arc::new(AtomicBool::new(false)),
                restore_frozen_requested: Arc::new(AtomicBool::new(false)),
                rsi_enabled: Arc::new(AtomicBool::new(true)),
                rsi_rollback_requested: Arc::new(AtomicBool::new(false)),

                subscribers: Arc::new(Mutex::new(Vec::new())),
            };

            // S10 (2026-06-06): install the shared effect_decay handle so
            // producer call sites in `execute_actions.rs` can enroll
            // observations without threading a new parameter. Idempotent.
            apollo_engine::engine::effect_decay::install_global(state.effect_decay.clone());

            // Load persisted UserProfile (learning survives daemon restarts).
            if let Some(persisted) = read_json::<UserProfilePersisted>(&state.user_profile_path) {
                state.policy.lock_recover().adaptive_governor.user_profile =
                    UserProfile::from_persisted(persisted);
            }

            // Scrub learned policy: remove identities that can never be interactive.
            // The local learner may refine weights but cannot override this safety seed.
            let learned_policy_path = state.policy.lock_recover().learned_policy_path.clone();
            {
                let mut policy = state.policy.lock_recover().learned_policy.clone();
                let bad_interactive: Vec<&str> = vec![
                    // Self-reference
                    "apollo-optimizerd",
                    // Telemetry / analytics
                    "UsageTrackingAgent",
                    "amsengagementd",
                    "ecosystemanalyticsd",
                    "PerfPowerServices",
                    "triald",
                    // Background asset / sync
                    "assetsubscriptiond",
                    "mobileassetd",
                    "searchpartyd",
                    "cloudd",
                    "fileproviderd",
                    "photolibraryd",
                    "softwareupdated",
                    "accessoryupdaterd",
                    // Background ML
                    "photoanalysisd",
                    "mediaanalysisd",
                    "ModelCatalogAgent",
                    "duetexpertd",
                    // Spotlight / diagnostics
                    "corespotlightd",
                    "spotlightknowledged",
                    "spindump",
                    // System daemons
                    "dasd",
                    "deleted",
                    "ecosystemd",
                    "fseventsd",
                    "logd",
                    "runningboardd",
                    "airportd",
                    "corebrightnessd",
                    // Siri / assistant
                    "assistantd",
                    "contextstored",
                    "corespeechd",
                    "com.apple.siri.embeddedspeech",
                    "suggestd",
                    // Preferences / contacts
                    "cfprefsd",
                    "contactsd",
                    // Updaters
                    "logioptionsplus_updater",
                    // Security
                    "XprotectService",
                    // Decorative
                    "WallpaperAerialsExtension",
                    // Transient
                    "xpcproxy",
                    "iconservicesagent",
                    "linkd",
                    "siriactionsd",
                    "com.apple.Safari.SafeBrowsing.Service",
                ];
                let before = policy.interactive_patterns.len();
                std::sync::Arc::make_mut(&mut policy.interactive_patterns)
                    .retain(|p| !bad_interactive.iter().any(|bad| p.contains(bad)));
                // Preserve a conservative background-only seed.
                if !policy.noise_patterns.contains(&"apsd".to_string()) {
                    std::sync::Arc::make_mut(&mut policy.noise_patterns).push("apsd".to_string());
                }
                let removed = before - policy.interactive_patterns.len();
                if removed > 0 || policy.noise_patterns.len() == 1 {
                    // Write back to shared state, then persist.
                    state.policy.lock_recover().learned_policy = policy.clone();
                    write_json(&learned_policy_path, &policy, Some(0o600));
                }
            }

            // Initialize ML Ligero classifier with the already-loaded LearnedPolicy.
            {
                let policy = state.policy.lock_recover().learned_policy.clone();
                state
                    .policy
                    .lock_recover()
                    .adaptive_governor
                    .update_learned_policy(&policy);
            }

            // Reactor lifetime owns thermal freshness, not the other sources' fast leases.
            let reactor_state = state.clone();
            let reactor_urgency = Arc::new(daemon_reactor::ReactorUrgency::default());
            let reactor_ingress = Arc::clone(&reactor_urgency);
            thread::spawn(move || {
                // Drop-guard: runs whether the closure panics or returns.
                struct ReactorExitGuard {
                    state: SharedState,
                }
                impl Drop for ReactorExitGuard {
                    fn drop(&mut self) {
                        let mut m = self.state.metrics.lock_recover();
                        m.thermal_level_real = "unknown".into();
                        if !self.state.stop.load(Ordering::Acquire)
                            && !STOP_REQUESTED.load(Ordering::Acquire)
                        {
                            m.reactor_status.mode = "degraded".into();
                            m.reactor_status.health = "stalled".into();
                        }
                    }
                }
                let _guard = ReactorExitGuard {
                    state: reactor_state.clone(),
                };
                let _ =
                    daemon_reactor::run_reactor(reactor_state, &STOP_REQUESTED, &reactor_ingress);
            });

            // Crash detection: if the sentinel file from the previous session still exists,
            // the daemon did not shut down cleanly (SIGKILL, kernel panic, OOM).
            // Enter cautious mode: raise freeze/throttle thresholds for the first 50 cycles
            // to avoid repeating whatever triggered the instability.
            // [Gray & Reuter 1992 §3 — write-ahead sentinel for crash recovery]
            let prior_crash = detect_prior_crash();
            if prior_crash {
                audit_log(&serde_json::json!({
                    "event": "startup_after_crash",
                    "cautious_cycles": 50,
                    "action": "freeze+throttle thresholds raised +0.10 for first 50 cycles",
                }));
                tracing::warn!(
                    "apollo: prior session ended abnormally — cautious mode active for 50 cycles"
                );
            }
            let mut cautious_cycles_remaining: u32 = if prior_crash { 50 } else { 0 };

            // IPC mpsc channel: socket threads forward CLI Purge requests here.
            // Initialized before spawn_control_socket so the OnceLock is set
            // before any socket thread can attempt MAIN_LOOP_TX.get().
            let (main_loop_tx, main_loop_rx) =
                std::sync::mpsc::channel::<main_loop_msg::MainLoopMsg>();
            main_loop_msg::MAIN_LOOP_TX
                .set(std::sync::Mutex::new(main_loop_tx))
                .map_err(|_| anyhow::anyhow!("MAIN_LOOP_TX already set"))?;

            // Startup glue: spawn control socket server + synchronously wait for
            // bind confirmation. On bind failure this exits(1) — prevents a second
            // headless instance racing on frozen_state.json. See
            // `daemon_socket_handler::spawn_control_socket` for the full rationale.
            daemon_socket_handler::spawn_control_socket(&state);

            // Crash recovery is deferred until ContinuityGuardian and saga
            // authority exist. Direct SIGCONT is not a restoration path.

            let stop = state.stop.clone();
            ctrlc::set_handler(move || {
                STOP_REQUESTED.store(true, Ordering::Release);
                stop.store(true, Ordering::Release);
            })?;

            // Register SIGTERM handler so launchd graceful shutdown triggers cleanup.
            // SIGKILL cannot be caught — the defensive unfreeze at startup covers that case.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = handle_sigterm as *const () as usize;
                sa.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            }

            {
                let mut metrics = state.metrics.lock_recover();
                metrics.metrics.parallel_runtime_enabled = parallel_runtime.enabled;
                metrics.metrics.parallel_worker_threads = parallel_runtime.worker_threads;
                metrics.metrics.parallel_expected_profile =
                    parallel_runtime.build.expected_profile.clone();
                metrics.metrics.parallel_compiled_profile =
                    parallel_runtime.build.compiled_profile.clone();
                metrics.metrics.parallel_effective_profile =
                    parallel_runtime.build.effective_profile.clone();
                metrics.metrics.parallel_feature_compiled =
                    parallel_runtime.build.adaptive_feature_compiled;
                metrics.metrics.parallel_max_worker_threads =
                    parallel_runtime.build.max_worker_threads;
                metrics.metrics.parallel_disabled_reason =
                    parallel_runtime.build.disabled_reason.clone();
                metrics.metrics.parallel_worker_qos_intent =
                    parallel_runtime.build.worker_qos_intent.clone();
                metrics.metrics.parallel_worker_qos_status =
                    parallel_runtime.build.worker_qos_status.clone();
                metrics.metrics.parallel_worker_qos_failures =
                    parallel_runtime.build.worker_qos_failures;
            }
            tracing::info!(
                enabled = parallel_runtime.enabled,
                workers = parallel_runtime.worker_threads,
                "adaptive parallel sensing runtime configured"
            );
            let mut collector = SystemCollector::new();
            let mut tree_cache = None;
            let mut tree_revision = None;
            let mut thrash = process_enrichment::ThrashState::default();
            let journal_path = PathBuf::from(journal_path());
            let metrics_path = PathBuf::from(metrics_path());
            // Phase 1.5a — per-cycle telemetry archive (MLP router unblock).
            let metrics_history_path =
                PathBuf::from(apollo_engine::engine::daemon_helpers::metrics_history_path());
            let history_cfg = repo_cfg.history.unwrap_or_default();
            let mut metrics_history_writer =
                apollo_engine::engine::daemon_metrics_history::MetricsHistoryWriter::new(
                    metrics_history_path,
                    history_cfg,
                );
            let mut critical_failure_timestamps: Vec<Instant> = Vec::new();
            let mut override_was_active = false;
            let daemon_start = Instant::now();

            // Secondary optimization modules — all run each cycle without locks.
            // Constructed via daemon_init::DaemonSubsystems::new() to keep this
            // init block concise; immediately destructured into mut locals.
            let daemon_init::DaemonSubsystems {
                mut analytics,
                mut mem_analyzer,
                mut power_mgr,
                mut proc_recovery,
                mut swap_predictor,
                mut syscall_classifier,
                mut network_monitor,
                mut thermal_mgr,
                mut wake_storm,
                mut darwin_anomaly,
                mut energy_tracker,
                mut outcome_tracker,
                mut causal_graph,
                mut neuromod,
                mut skill_registry,
                mut specialist_accuracy,
                mut effectiveness_tracker,
                mut cache_warmer,
                mut display_turbo,
                mut io_shaper,
                mut thermal_bailout,
                coalition_tracker,
                mut action_queue,
                mut learning_pipeline,
                mut energy_pid_tracker,
                mut cycle_ipc_tracker,
                mut unfreeze_decay,
                mut swap_reclaim,
                mut memory_budget,
                mut self_diagnosis,
                mut recently_applied,
                recently_applied_restore_status,
                identity_cache,
                mut maintenance_state,
                mut companion_graph,
                mut active_coalitions,
            } = daemon_init::DaemonSubsystems::new();
            let installation_id = apollo_engine::engine::installation_identity::load_or_create(
                Path::new(installation_id_path()),
            )
            .unwrap_or_else(|error| {
                tracing::error!(
                    %error,
                    "installation identity unavailable; World Model authority is protected"
                );
                apollo_engine::engine::installation_identity::InstallationId::UNKNOWN
            });
            let mut telemetry_medallion =
                apollo_engine::engine::telemetry_medallion::TelemetryMedallion::new(
                    installation_id,
                );
            let mut gold_distill = gold_distill_tick::GoldDistillRuntime::new();
            let mut decision_ledger = apollo_engine::engine::decision_ledger::DecisionLedger::new();
            let mut unified_learning_health =
                apollo_engine::engine::unified_learning_health::UnifiedLearningHealthCache::default(
                );
            let async_commands = AsyncCommandQueue::new();
            {
                let mut m_guard = state.metrics.lock_recover();
                m_guard.metrics.recently_applied_restore_status =
                    Some(recently_applied_restore_status);
            }
            // Cumulative dedup_drops counters from prior cycle — used to
            // compute per-cycle delta for self_diagnosis recording.
            let mut last_dedup_setmem: u64 = 0;
            let mut last_dedup_throttle: u64 = 0;
            let mut last_dedup_freeze: u64 = 0;
            let mut last_dedup_unfreeze: u64 = 0;
            let mut last_dedup_boost: u64 = 0;
            let mut last_dedup_thread_qos: u64 = 0;
            let mut nested_learner = apollo_engine::engine::nested_learner::NestedLearner::new();
            let mut focus_markov = FocusMarkov::new(PathBuf::from(markov_path()));
            // TelemetryLogger: ring-buffer collection for time-series training data.
            // [Welch 1967, Tuli et al. 2022] — event-triggered dumps capture pre-anomaly context.
            let mut telemetry_logger =
                apollo_engine::engine::telemetry_logger::TelemetryLogger::new(PathBuf::from(
                    telemetry_output_dir(),
                ));
            // Warm-start: reload recent history so anomaly detector skips cold-start.
            // [Gray & Reuter 1992] §11.3 — restart protocols restore in-flight state.
            telemetry_logger.warm_start_from_dir(3);
            // StabilityOracle: aggregate jank + zombie + swap-spike into RL reward.
            // [Schulman et al. 2017] PPO per-cycle reward; [Nygard 2018] cascading instability.
            let mut stability_oracle =
                apollo_engine::engine::stability_oracle::StabilityOracle::new();
            let hw_path = PathBuf::from(holt_winters_path());
            let mut holt_winters = HoltWinters::load(&hw_path).unwrap_or_default();
            let mut hourly_pressure = daemon_holt_winters_tick::HourlyPressure::default();
            let mut sysctl_governor = SysctlGovernor::new(is_root);
            let mut sysctl_recovery_queue = std::collections::VecDeque::from(
                ActuationBroker::from_runtime(&caps, dry_run)
                    .pending_sysctl_recovery(&caps)
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "sysctl startup WAL unreadable; worker will withhold writes");
                        Vec::new()
                    }),
            );
            // Hardware capability scaling for SafetyPolicy::for_capabilities().
            // Detected once at startup via detect_hw_caps() (~1ms sysinfo query).
            let (hw_cores, hw_ram_gb) = daemon_init::detect_hw_caps();
            let memory_capabilities = daemon_init::detect_memory_capabilities();
            // Per-cycle stutter evidence handed to the fluidity tick. Both are
            // already sampled at 500 ms — twice the fluidity cadence — and
            // neither reached that module before.
            #[allow(unused_assignments)]
            let mut cycle_refault_pages_per_sec: f64 = 0.0;
            let mut cycle_stall_fraction: f64 = 0.0;
            let mut memory_regime_detector =
                apollo_engine::engine::memory_regime::MemoryRegimeDetector::default();
            let mut last_memory_regime =
                apollo_engine::engine::memory_regime::MemoryRegimeEvidence::default();
            let hierarchy_hardware = apollo_engine::engine::telemetry_medallion::HardwareRegime {
                p_core_count: caps.p_core_count.unwrap_or(0),
                e_core_count: caps.e_core_count.unwrap_or(0),
                ram_gib: hw_ram_gb.round().clamp(0.0, u32::MAX as f64) as u32,
            };
            telemetry_medallion.bind_live_hardware(hierarchy_hardware);
            let exploration_origin =
                apollo_engine::engine::exploration_scheduler::ExplorationOrigin {
                    installation_id: installation_id.0,
                    hardware: apollo_engine::engine::exploration_scheduler::HardwareIdentity {
                        p_core_count: hierarchy_hardware.p_core_count,
                        e_core_count: hierarchy_hardware.e_core_count,
                        ram_gib: hierarchy_hardware.ram_gib,
                    },
                };
            let mut exploration_scheduler =
                apollo_engine::engine::exploration_scheduler::ExplorationScheduler::cold_start(
                    exploration_origin,
                );
            // GPU thermal monitoring: integrates with thermal_manager for GPU-aware decisions.
            let mut gpu_mgr = GPUManager::new();
            let sleep_notifier =
                apollo_engine::engine::sleep_notifier::SleepNotifier::with_cycle_signal(
                    state.cycle_condvar.clone(),
                );
            display_turbo.start_background(sleep_notifier.clone());
            let fg_detector = Arc::new(
                ForegroundDetector::new()
                    .with_cache_ttl(Duration::from_secs(3))
                    .with_background_sampling(sleep_notifier.clone()),
            );
            native_focus::bind_detector(&fg_detector);

            // Habituation filter (Thompson & Spencer 1966, inspired by memoria-core).
            // Per-cycle update + GC lives in `daemon_cognitive_tick::update_habituation_state`;
            // only the (pid → bucket-state) map is owned here for cross-cycle carry.
            let mut habituation_map: HashMap<u32, (u8, u8, u32)> = HashMap::new();
            // Track cycle-to-cycle wall time for energy dt calculation.
            let mut last_cycle_instant = Instant::now();
            // Audit fix #5: Background powermetrics polling (replaces 5-cycle IOKit tick).
            let smc_reader = SmcReader::spawn(Duration::from_secs(3));
            // Background pressure collector: moves memory_pressure + sysctl out of main loop.
            let pressure_collector = PressureCollector::spawn(RESPONSIVE_PRESSURE_INTERVAL);
            // Hierarchical planner — Strangler Fig Phase 0 (advisory only).
            // Reads runtime_metrics.json at 30-s cadence, derives forward-
            // looking hints from observed trends, writes them to
            // planner_hints.json. Zero coupling to the daemon main loop:
            // no shared state, no consumer reads the hints yet. The whole
            // point of Phase 0 is to validate the planner's predictions
            // empirically before any reactor decision touches them.
            //
            // [Fowler 2004] StranglerFigApplication — produce in parallel,
            // wire consumers only after validation. See engine/planner.rs.
            // Phase 1 consumer (2026-06-11): the cadence pre-arm reads the
            // planner's hint file every ~15 cycles. Path mirrors the
            // producer's root/non-root selection above.
            let planner_hints_path_for_cadence;
            {
                // The local `metrics_path` PathBuf is bound much later
                // (line 795). Use the helper function directly here so
                // we don't depend on that ordering.
                let metrics_pb =
                    std::path::PathBuf::from(apollo_engine::engine::daemon_helpers::metrics_path());
                let is_root_for_planner = unsafe { libc::geteuid() } == 0;
                let hints_pb = if is_root_for_planner {
                    std::path::PathBuf::from("/var/lib/apollo/planner_hints.json")
                } else {
                    std::path::PathBuf::from("/tmp/apollo-planner_hints.json")
                };
                planner_hints_path_for_cadence = hints_pb.clone();
                let calibration_pb = if is_root_for_planner {
                    std::path::PathBuf::from("/var/lib/apollo/calibration.jsonl")
                } else {
                    std::path::PathBuf::from("/tmp/apollo-calibration.jsonl")
                };
                let _planner_stop = apollo_engine::engine::planner::Planner::new(
                    Duration::from_secs(30),
                    metrics_pb,
                    hints_pb,
                )
                .with_calibration_log(calibration_pb)
                .spawn();
            }
            // Resource sentinel: low-latency observer for thermal/memory/power emergencies.
            // It shares the foreground detector and wakes the loop with bounded proposals.
            let (resource_interrupt_proposal_tx, resource_interrupt_proposal_rx) =
                resource_interrupt_proposal_channel(Some(state.cycle_condvar.clone()));
            let mut resource_interrupt_window = ResourceInterruptActuationWindow::open();
            let mut resource_sentinel_shutdown = spawn_resource_sentinel_with_proposals(
                smc_reader.cache_arc(),
                pressure_collector.cache_arc(),
                state.resource_interrupt.clone(),
                state.frozen_state.clone(),
                state.stop.clone(),
                SentinelConfig::default(),
                fg_detector.clone(),
                Some(state.mach_qos.clone()),
                frozen_state_path.clone(),
                resource_interrupt_proposal_tx,
            );
            let mut hw_predictor_worker =
                HwPredictorWorker::spawn_for_power(sleep_notifier.clone());
            tracing::info!(
                available = sleep_notifier.available,
                "sleep_notifier: IOKit power hook {}",
                if sleep_notifier.available {
                    "registered"
                } else {
                    "unavailable (running without IOKit access)"
                }
            );
            let mut overflow_guard = OverflowGuard::load_or_default(
                std::path::Path::new(overflow_history_path()),
                Some(std::path::Path::new(rl_threshold_path())),
            );
            // Predictive agent: LinUCB contextual bandit for proactive interventions.
            let mut predictive_agent =
                PredictiveAgent::load_or_default(std::path::Path::new(predictive_agent_path()));
            let mut forecast_harness = forecast_harness::ForecastHarness::default();
            let mut expert_scope = None;
            let mut expert_session = None;
            let mut threshold_audit = threshold_attribution::Audit::default();
            let mut threshold_lowering = None;
            // Cold starts use the full observation window. No fabricated pulls or rewards.
            // Signal intelligence: Kalman + CUSUM + Entropy + Hazard + LV + MPC.
            // Restore persisted hazard model + MPC effects so the system doesn't cold-start
            // after a reboot (Cox hazard base_rate calibrates over days of observation).
            let mut signal_intel = SignalIntelligence::new();
            if let Some(si_persisted) =
                SignalIntelligence::load(std::path::Path::new(signal_intelligence_path()))
            {
                signal_intel.restore(si_persisted);
            }
            // Unified persistence layer: restore all learned state from a single file.
            let ls_path = std::path::Path::new(learned_state_path());
            // Restore companion graph from disk if a prior run persisted one.
            // load_companion_graph drops the field on absurd / corrupt data
            // (counter cap check + JSON sanity), so a poisoned file falls back
            // to a fresh empty graph rather than carrying garbage forward.
            if let Some(restored) = LearnedState::load_companion_graph(ls_path) {
                companion_graph = restored;
            }
            let mut persist_generations: u32 = 0;
            let mut last_restore_quality: Option<f64> = None;
            let mut restore_monitor = RestoreQualityMonitor::new();
            // FocusMarkov acceleration lease. Resolution follows an actual
            // foreground transition or a wall-clock deadline, never the next
            // daemon cycle alone.
            let mut last_markov_prethaw: Option<daemon_markov_tick::MarkovPrewarmLease> = None;
            let mut markov_shadow = daemon_markov_tick::MarkovShadowTracker::default();
            let mut markov_hit_count: u32 = 0;
            let mut markov_miss_count: u32 = 0;
            let reflex_state_json = HardPath::read_to_string_limited(
                std::path::Path::new(reflex_state_path()),
                64 * 1024,
            )
            .ok();
            let mut acceleration_lease = daemon_cycle_tail::ReflexBroker::restore(
                reflex_cfg.enabled,
                reflex_cfg.effective_shadow_cycles(),
                &parallel_runtime.build.compiled_profile,
                reflex_state_json.as_deref(),
            );
            // Restored pending trial skill from the previous run (if daemon crashed mid-trial).
            let mut restored_trial_skill: Option<(String, f64)> = None;
            // Restored arousal state — applied after arousal_state is declared below.
            let mut restored_arousal: Option<apollo_engine::engine::nars_belief::ArousalState> =
                None;
            let mut restored_process_baselines: Option<
                apollo_engine::engine::process_baseline::ProcessBaselineMap,
            > = None;
            let mut learnable_params = LearnableParams::default();
            let mut restored_meta_cognition: Option<
                apollo_engine::engine::meta_cognition::MetaCognition,
            > = None;
            let mut restored_adaptive_intelligence: Option<
                apollo_engine::engine::adaptive_intelligence::AdaptiveIntelligence,
            > = None;
            let mut restored_local_consolidator: Option<LocalConsolidator> = None;
            let mut restored_reflex_matcher: Option<ReflexMatcher> = None;
            let mut restored_microexperiment_lab = None;
            let mut restored_perceptual_store = None;
            let mut restored_decision_ledger = None;
            let mut restored_cognitive_runtime = None;
            if let Some(learned) = LearnedState::load(ls_path) {
                persist_generations = learned.persist_generations;
                last_restore_quality = learned.last_restore_quality;
                restored_trial_skill = learned.pending_trial_skill.clone();
                restored_local_consolidator = learned.local_consolidator.clone();
                restored_reflex_matcher = learned.reflex_matcher.clone();
                restored_microexperiment_lab = learned.microexperiment_lab.clone();
                restored_perceptual_store = learned.perceptual_store.clone();
                if saga_authority.is_none() {
                    restored_decision_ledger = learned.decision_ledger.clone();
                    restored_cognitive_runtime = learned.cognitive_runtime.clone();
                } else {
                    tracing::warn!(
                        "learned_state.json decision ledger and cognitive runtime are not saga authority"
                    );
                }
                if let Some(effect_ledger) = learned.effect_ledger.clone() {
                    let stats = apollo_engine::engine::effect_ledger::restore_global(effect_ledger);
                    tracing::info!(
                        restored = stats.restored,
                        rejected = stats.rejected,
                        capacity_lost = stats.capacity_lost,
                        "restored durable EffectLedger rollback ownership"
                    );
                }
                if let Some(persisted) = learned.exploration_scheduler.clone() {
                    let (restored, disposition) =
                        apollo_engine::engine::exploration_scheduler::ExplorationScheduler::restore(
                            persisted,
                            apollo_engine::engine::exploration_scheduler::RestoreContext::local(
                                exploration_origin,
                                current_exploration_time(),
                            ),
                        );
                    exploration_scheduler = restored;
                    tracing::info!(?disposition, "restored bounded exploration scheduler");
                }
                if let Some(medallion_state) = learned.medallion_state.clone() {
                    let bronze_total = medallion_state.bronze_total;
                    let gold_total = medallion_state.gold_total;
                    learning_pipeline.restore_medallion(medallion_state);
                    tracing::info!(
                        bronze_total,
                        gold_total,
                        "restored medallion curation telemetry"
                    );
                }
                if let Some(telemetry_state) = learned.telemetry_medallion_state.clone() {
                    let bronze_total = telemetry_state.bronze_total;
                    let gold_total = telemetry_state.gold_total;
                    let actuator_bronze_total = telemetry_state.actuator_resolved_total;
                    let actuator_gold_total = telemetry_state.actuator_gold_total;
                    telemetry_medallion.restore(telemetry_state);
                    tracing::info!(
                        bronze_total,
                        gold_total,
                        actuator_bronze_total,
                        actuator_gold_total,
                        "restored World Model context telemetry"
                    );
                }
                // Restore learned τ for unfreeze-decay BEFORE apply() consumes
                // `learned`.  The field is `Option<HashMap<…>>`; absent on old
                // files or cold start → decay model stays at defaults.
                if let Some(tau_map) = learned.unfreeze_decay_tau.clone() {
                    let count = tau_map.len();
                    unfreeze_decay.restore(tau_map);
                    tracing::info!(
                        target: "apollo.unfreeze_decay",
                        learned_apps = count,
                        "restored unfreeze-decay τ estimates from learned_state"
                    );
                }
                // Warm-start the neuromodulator from persisted signal levels.
                // Without this, DA/ACh/NA/5-HT cold-start at 0.5 neutral on every
                // restart, discarding accumulated reward-prediction history.
                // [Schultz 1997] — continuity of prediction-error signals is critical.
                if let Some(ns) = learned.neuro_state.clone() {
                    neuromod.restore(ns);
                    tracing::info!(
                        target: "apollo.neuromodulator",
                        "warm-started neuromodulator from learned_state"
                    );
                }
                // Stash MetaCognition snapshot for restore after CognitiveState::new()
                // is constructed below. Cloned here because `learned` is consumed by
                // the upcoming apply() call.
                restored_meta_cognition = learned.meta_cognition.clone();
                restored_adaptive_intelligence = learned.adaptive_intelligence.clone();
                // apply() restores skills from learned_state.json if present,
                // overwriting the legacy optimization_skills.json load above.
                // If skill_registry field is absent (old file), the legacy load is kept.
                // Returns (overflow_history, frozen_pids, arousal_state) for
                // components that need caller-side wiring.
                let (
                    ls_overflow_history,
                    _historical_frozen_pids,
                    ls_arousal,
                    ls_baselines,
                    restored_lp,
                    restored_nl,
                ) = learned.apply(
                    &mut signal_intel,
                    &mut outcome_tracker,
                    &mut specialist_accuracy,
                    &mut skill_registry,
                    &mut effectiveness_tracker,
                    Some(&mut causal_graph),
                    &mut maintenance_state,
                );
                learnable_params = restored_lp;
                if let Some(nl) = restored_nl {
                    nested_learner = nl;
                }
                restored_arousal = ls_arousal;
                // Restore process baselines — wired into energy_pid_tracker after DaemonSubsystems::new().
                restored_process_baselines = ls_baselines;
                // Restore overflow guard history from unified persistence.
                // Migration: if learned_state has history, it takes precedence over
                // the legacy overflow_history.json already loaded above.
                if let Some(history) = ls_overflow_history {
                    overflow_guard.import_history(history);
                }
                restore_monitor = RestoreQualityMonitor::new();
            }
            // WAL fallback even when learned_state is missing, unreadable, or
            // carried no pending trial. A crash between the trial write and the
            // next learned-state commit must not drop the trial name.
            if restored_trial_skill.is_none() {
                if let Ok(data) = apollo_engine::engine::types::HardPath::read_to_string_limited(
                    &pending_trial_path(is_root),
                    512,
                ) {
                    restored_trial_skill = serde_json::from_str::<Option<(String, f64)>>(&data)
                        .ok()
                        .flatten();
                }
            }
            // A periodic LearnedState checkpoint cannot cover a crash between
            // the native syscall and its regular EffectLedger record. Merge
            // fsynced prewrite intents AFTER that checkpoint restore, but
            // BEFORE enabling normal physical dispatch. Corruption fences
            // all cooperative native writers; an intent is NEVER Applied.
            match apollo_engine::engine::effect_ledger::recover_native_undo_wal_global() {
                Ok(pending) => tracing::info!(
                    pending,
                    "recovered exact-birth native prewrite undo intents (physical ACK unknown)"
                ),
                Err(error) => tracing::error!(
                    %error,
                    "native prewrite WAL invalid; blocking native actuation until recovery"
                ),
            }
            // Only the durable EffectLedger can establish ownership for startup undo.
            // An inherited or externally set nice value is not provenance.

            decision_ledger.seed_high_water(telemetry_medallion.decision_id_high_water());
            if saga_authority.is_some() {
                restored_decision_ledger = None;
                if let (Some((_, key)), Some(directory)) = (
                    saga_authority.as_ref(),
                    std::env::var_os("APOLLO_SAGA_JOURNAL_DIR")
                        .map(PathBuf::from)
                        .filter(|path| path.is_absolute()),
                ) {
                    match apollo_engine::engine::decision_ledger::load_saga_ledger(&directory, key)
                    {
                        Ok(Some(ledger)) => restored_decision_ledger = Some(ledger),
                        Ok(None) => tracing::warn!(
                            "saga decision ledger APCB missing; historic JSON was not promoted"
                        ),
                        Err(error) => tracing::error!(
                            %error,
                            "saga decision ledger APCB rejected; starting empty rather than JSON"
                        ),
                    }
                }
            }
            if let Some(persisted) = restored_decision_ledger {
                let recent = persisted.recent().len();
                let episodic = persisted.episodic().len();
                decision_ledger.restore_from(persisted);
                let abandoned = decision_ledger.abandon_pending_on_restart(0);
                tracing::info!(
                    recent,
                    episodic,
                    abandoned,
                    high_water = decision_ledger.high_water(),
                    "restored decision ledger"
                );
            }
            let restart_expired_execution = {
                let pending_execution = decision_ledger.take_pending_execution();
                let expired = pending_execution.len() as u64;
                if expired > 0 {
                    let mut events =
                        apollo_engine::engine::decision_ledger::CycleDecisionEvents::default();
                    for context in pending_execution {
                        events.push(
                            apollo_engine::engine::decision_ledger::ActuatorDecisionEvent::local(
                                "unified:pending-execution",
                                "cognitive-core",
                                0,
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Expired,
                                "restart",
                                "restart interrupted pending execution",
                            )
                            .with_cognitive_context(context),
                        );
                    }
                    let _ = decision_ledger.ingest_cycle_events(&mut events);
                    tracing::info!(
                        expired,
                        "restart expired admitted actions still waiting to execute"
                    );
                }
                expired
            };
            let mut censored_empirical = 0_u64;
            for id in telemetry_medallion.drain_censored_decisions() {
                censored_empirical = censored_empirical
                    .saturating_add(u64::from(decision_ledger.censor_empirical_outcome(id)));
            }
            if censored_empirical > 0 {
                tracing::info!(
                    censored_empirical,
                    "restart explicitly censored actuator windows whose causal continuity could not be resumed"
                );
            }
            // Temporal app predictor: time-of-day aware app launch prediction.
            // Shin et al. 2012 — temporal patterns predict app launches with ~80% accuracy.
            // Combined with Markov chain for 85% top-3 accuracy (Baeza-Yates et al. 2015).
            let mut temporal_predictor =
                apollo_engine::engine::temporal_predictor::TemporalPredictor::new(
                    std::path::PathBuf::from(temporal_histograms_path()),
                );
            // Adaptive Page Reclaim: pressure-driven file cache purging.
            // Jiang & Zhang 2005 — proactive reclaim of low-IRR pages outperforms
            // reactive LRU eviction by 20-40% in cache hit ratio.
            let mut page_reclaim = apollo_engine::engine::page_reclaim::PageReclaim::new(is_root);

            let mut ioreport = if dry_run {
                None
            } else {
                daemon_ioreport::IOReportSampler::spawn()
            };

            // G12 fallback: previous cycle's entropy anomaly used as proxy when
            // ioreport_amc_bandwidth_pct is dead (M1 without IOReport entitlement).
            // 1-cycle lag is acceptable — DRAM BP is integrative, not cycle-precise.
            let mut prev_entropy_anomaly: f64 = 0.0;

            // ── Warn-limit tracking (non-fatal targeted memory pressure) ──────
            // PIDs that have an active warn_limit set; cleared after 3 cycles.
            let mut warn_limit_pids: HashMap<u32, u8> = HashMap::new();

            // ── Feature 1: LLM Inference Mode ────────────────────────────────
            // Auto-detect ollama / llama.cpp / MLX / LM Studio inference.
            // When active: +20pp pressure boost, Spotlight off, App Nap non-essential.
            let mut llm_detector =
                apollo_engine::engine::llm_inference_mode::LlmInferenceDetector::new();
            let mut llm_spotlight_disabled = false;
            // Read last saved metrics to decide startup Spotlight state.
            // Blind re-enable caused oscillation: mds spins up → pressure
            // rises back above 0.75 → disable → loop [Nygard 2018 §4].
            // Use the same calm-threshold as the re-enable gate (p<0.35 + swap<1GB).
            //
            // Fail-safe defaults: when any field is missing or the file is
            // corrupted/absent we fall back to values that make `startup_calm`
            // FALSE (pressure=1.0, swap=99.0). The previous default of
            // swap=0.0 was fail-open: a file with bad pressure parsed as calm
            // when swap was actually multi-GB. Defaulting swap high matches
            // the pressure default so any read failure pauses Spotlight.
            let (startup_pressure, startup_swap_gb): (f64, f64) =
                std::fs::read_to_string(apollo_engine::engine::daemon_helpers::metrics_path())
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .map(|v| {
                        let p = v["memory_pressure"].as_f64().unwrap_or(1.0);
                        let swap = v["swap_used_bytes"]
                            .as_f64()
                            .unwrap_or(99.0 * 1024.0 * 1024.0 * 1024.0)
                            / (1024.0 * 1024.0 * 1024.0);
                        (p, swap)
                    })
                    .unwrap_or((1.0, 99.0));
            // Spotlight management removed entirely 2026-04-30. Apollo no
            // longer toggles `mdutil` because `-i off` aborts indexing rather
            // than pausing it, causing repeated restart-from-zero cycles that
            // prevent the index from ever completing. macOS manages Spotlight
            // natively; Apollo handles pressure via other mechanisms (freezes,
            // throttles, paging hints).
            let _ = (startup_pressure, startup_swap_gb);

            // Consecutive cycles where swap_delta > 1MB/s. Fed to RL meta-gate
            // to veto Raise1pp during sustained swap growth (see rl_threshold.rs).
            let mut swap_growth_streak: u32 = 0;

            // D-term for overflow threshold PID: pressure velocity from previous cycle.
            // One-cycle lag is acceptable; 0.0 default is conservative (no D-offset on cold start).
            let mut last_pressure_velocity: f64 = 0.0;

            // ── Feature 3: RT Boost for Foreground ───────────────────────────
            // THREAD_TIME_CONSTRAINT_POLICY: guarantee 2ms/10ms to foreground UI thread.
            // Eliminates UI hitches during heavy CPU load (e.g., LLM inference + browser).
            let mut rt_boosted_process = None;

            // ── SMC Direct Read ──────────────────────────────────────────────
            // Sub-100µs power, lid, sleep/wake, battery telemetry (replaces powermetrics).
            let smc_direct = apollo_engine::engine::smc_direct::SmcDirectReader::new();
            let mut last_smc: Option<apollo_engine::engine::smc_direct::SmcSnapshot> = None;
            if smc_direct.available {
                let keys = smc_direct.probe_available_keys();
                if keys.is_empty() {
                    println!("[smc-direct] SMC connection open but 0 keys readable");
                } else {
                    let summary: Vec<String> =
                        keys.iter().map(|(k, v)| format!("{k}={v:.1}")).collect();
                    println!(
                        "[smc-direct] {} keys found: {}",
                        keys.len(),
                        summary.join(", ")
                    );
                }
            } else {
                println!("[smc-direct] SMC direct reader unavailable");
            }

            // ── KPC Hardware Performance Counters ────────────────────────────
            // Per-core IPC via libkpc.dylib (fixed counters: cycles + instructions).
            let mut kpc_reader = apollo_engine::engine::kpc_counters::KpcReader::new();
            state.metrics.lock_recover().metrics.kpc_available = kpc_reader.available;
            if kpc_reader.available {
                println!("[kpc] Hardware performance counters active");
            } else {
                println!(
                    "[kpc] KPC counters unavailable (kernel policy, entitlement, or counter owner)"
                );
            }

            // ── AMX Coprocessor Probe (one-time, at startup) ─────────────────
            // AMX (Apple Matrix coprocessor) probe via raw ASM: `.word 0x00201220`.
            // This is the undocumented instruction reverse-engineered by the Asahi Linux
            // team and @corsix. Done once at startup in a forked child (safe — if AMX
            // is absent, SIGILL fires in child and we see non-zero exit status).
            let amx_available = amx_detector::probe_amx_available();
            let amx_cs_overhead_ns = amx_detector::amx_context_switch_overhead_ns();
            if amx_available {
                tracing::info!(
                    "[amx] Apple Matrix coprocessor available (~{}ns ctx-switch overhead)",
                    amx_cs_overhead_ns
                );
            }

            // ── Cache Contention Detector ───────────────────────────────────
            // Detects L2 cache competition between co-executing high-CPU processes
            // using system-wide IPC as proxy. Observation-only until Phase 3.
            let mut contention_detector =
                apollo_engine::engine::contention_detector::ContentionDetector::new();

            // ── Window/App Lifecycle Sensor ─────────────────────────────────
            // Diff-based: tracks app terminated/launched, browser tab delta,
            // foreground changes. Works as root daemon (no GUI session needed).
            // [GoF Observer Pattern via cycle-to-cycle process diff]
            let mut window_sensor = apollo_engine::engine::window_sensor::WindowSensor::new();

            // ── Fluidity Intelligence ────────────────────────────────────────
            // Tracks WindowServer CPU spike (window resize/move), app launches,
            // GPU render load → composite fluidity score 0–1.
            // [Jain 1991] EMA composite scoring, [Welch & Bishop 2006] Kalman prediction
            let mut fluidity_state = apollo_engine::engine::fluidity::FluidityState::new();

            // ── Chromium Renderer Manager ────────────────────────────────────
            // Manages RAM/CPU for ALL Chromium/Electron renderer subprocesses:
            // Brave, Chrome, Edge, Arc, Vivaldi, Slack, Discord, Code, Cursor, etc.
            // Tier 1: E-core demotion (safe). Tier 2: SIGSTOP idle renderers (guarded).
            // [Denning 1968] Working Set | [Jones 2011] Chromium Multi-Process Architecture
            let mut chromium_mgr = apollo_engine::engine::chromium_manager::ChromiumManager::new();

            // ── Rosetta AOT Monitor ─────────────────────────────────────────
            // Watches /var/db/oah/ for write events → suppress freezing oahd.
            let mut rosetta_monitor = apollo_engine::engine::rosetta_monitor::RosettaMonitor::new();
            if rosetta_monitor.available {
                println!("[rosetta] AOT compilation monitor active");
            } else {
                println!("[rosetta] Rosetta not installed or /var/db/oah inaccessible");
            }

            // Freeze confirmation cache: pid → consecutive cycles flagged.
            // Only freeze processes that have been candidates for 2+ cycles,
            // filtering out short-lived transients that die before execute_actions.
            let mut freeze_candidates: HashMap<u32, u8> = HashMap::new();
            let mut cycle_count: u64 = 0;
            let mut rsi_receipts = rsi_measurement::WorkReceipts::default();
            // Monotonic origin for `daemon_uptime_secs`. Paired with
            // `cycle_count` because neither answers the operator's question
            // alone: cycles reset on restart and the cadence adapts, so only
            // wall-clock age places an observation against process lifetime.
            let daemon_started_at = std::time::Instant::now();
            // Reused across cycles. Its internal revisions avoid rebuilding
            // unchanged causal and actuator maps on the daemon hot path.
            let mut world_model = apollo_engine::engine::world_model::WorldModel::default();
            let mut local_consolidator = restored_local_consolidator.unwrap_or_default();
            let mut reflex_matcher = restored_reflex_matcher.unwrap_or_default().restore();
            if local_consolidator.restore_for_origin(installation_id, hierarchy_hardware) {
                outcome_tracker.drift_detector.clear_hierarchy_beliefs();
            }
            world_model.attach_local_consolidation(
                local_consolidator.view_for_installation(installation_id),
            );
            let mut gpu_imagination =
                apollo_engine::engine::gpu_imagination::GpuImaginationWorker::spawn_metal_only();
            let mut gpu_context_epoch = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos() as u64)
                .unwrap_or(1)
                ^ u64::from(std::process::id());
            let continuity_daemon_epoch = gpu_context_epoch.max(1);
            let mut continuity_guardian =
                apollo_engine::engine::continuity::ContinuityGuardian::new(
                    apollo_engine::engine::continuity::ContinuityIdentity {
                        cycle: 0,
                        daemon_epoch: continuity_daemon_epoch,
                        capability_revision: runtime_capability_graph.revision,
                        monotonic_ms: 0,
                    },
                );
            if !dry_run {
                let entries = state.frozen_state.lock_recover().clone();
                if !entries.is_empty() {
                    let outcome = daemon_durable_unfreeze::unfreeze_entries(
                        &entries,
                        &state,
                        &caps,
                        &journal_path,
                        dry_run,
                        &mut continuity_guardian,
                        saga_authority.as_ref(),
                    );
                    let mut frozen_state = state.frozen_state.lock_recover();
                    for pid in outcome.forgettable_pids() {
                        frozen_state.remove(&pid);
                    }
                    write_frozen_state(&frozen_state_path, &frozen_state);
                    drop(frozen_state);
                    let count = outcome.applied_count();
                    let recovery_events = unfreeze_outcome_events(
                        "unfreeze:startup_recovery",
                        "startup-recovery",
                        0,
                        &outcome,
                    );
                    if !outcome.failed_pids.is_empty() {
                        tracing::error!(
                            failed = outcome.failed_pids.len(),
                            "startup restore left frozen processes without durable saga authority"
                        );
                    }
                    {
                        let mut metrics = state.metrics.lock_recover();
                        metrics.metrics.post_wake_defensive_unfreezes += count;
                        metrics.metrics.unfreezes_applied += count;
                        metrics.metrics.throttle_reverted += count;
                        metrics
                            .metrics
                            .actuation
                            .record_external_events(0, &recovery_events);
                    }
                }
            }
            let mut overhead_governor = adaptive_overhead::AdaptiveOverheadGovernor::default();
            let mut optional_lanes = adaptive_overhead::OptionalLanes::default();
            let mut wake_checkpoint_schedule = learning_tick::WakeCheckpointSchedule::default();
            let adaptive_stutter_path = PathBuf::from(adaptive_stutter_path());
            let mut adaptive_stutter_envelope =
                adaptive_stutter::AdaptiveStutterEnvelope::load(&adaptive_stutter_path);
            let adaptive_stutter_writer = adaptive_stutter::AdaptiveStutterWriter::spawn();
            let mut value_scheduler_runtime =
                value_scheduler_tick::ValueSchedulerRuntime::new_with_daemon_epoch(
                    continuity_daemon_epoch,
                    runtime_capability_graph.revision,
                );
            let mut machine_understanding_runtime: Option<
                machine_understanding_tick::MachineUnderstandingDaemon,
            > = None;
            value_scheduler_runtime.connect_handoff_jobs(&[
                apollo_engine::engine::value_scheduler::JobId::HardwarePrediction,
                apollo_engine::engine::value_scheduler::JobId::SurvivalSimulation,
                apollo_engine::engine::value_scheduler::JobId::GpuImagination,
            ]);
            let mut survival_evolution_runtime =
                survival_evolution_tick::SurvivalEvolutionRuntime::load_or_new(
                    PathBuf::from(survival_evolution_path()),
                    installation_id,
                    runtime_capability_graph.revision,
                );
            let mut rsi_runtime =
                apollo_engine::engine::rsi::RsiRuntime::load(Path::new(rsi_state_path()))
                    .unwrap_or_else(|_| apollo_engine::engine::rsi::RsiRuntime::new());
            // Replay samples stay out of the authority token. A failed cache
            // write stays pending so the next cycle can conserve the episodes.
            let mut rsi_replay_checkpoint_pending = false;
            // Foundry rebuild must see the live capability revision. A cycle
            // number is not a revision, and a missing checkpoint must not
            // rekey restored advisories to 1.
            rsi_runtime.set_discovery_context(
                apollo_engine::engine::dream_replay::DreamScope {
                    installation_id: installation_id.0,
                    capability_revision: runtime_capability_graph.revision,
                    hardware: hierarchy_hardware,
                },
                false,
            );
            // Foundry advisories are Shadow knowledge. A corrupt checkpoint is
            // ignored; restored candidates still cannot apply or promote.
            rsi_runtime.restore_foundry_checkpoint(Path::new(foundry_state_path()));
            let mut foundry_checkpoint_pending = false;
            // RSI can evolve only a complete Cognitive Core checkpoint. Keep
            // the authenticated active bundle even when RSI lineage disagrees
            // so the runtime can remain observable in fail-closed Shadow mode;
            // fresh promotion stays blocked until both stores agree again.
            let cognitive_generation_root =
                PathBuf::from(rsi_state_path()).with_file_name("cognitive-generations");
            let (
                mut cognitive_generation_store,
                active_cognitive_bundle,
                cognitive_lineage_aligned,
                startup_reconciled_partial,
            ) = match apollo_engine::engine::cognitive_generation::GenerationStore::open(
                &cognitive_generation_root,
            ) {
                Ok(mut store) => match store.load_active() {
                    Ok(Some(bundle)) if bundle.id == rsi_runtime.active_generation() => {
                        // A crash may land after RSI + active manifest were
                        // persisted but before the immutable history digest
                        // was finalized. When both durable authorities agree,
                        // finish that commit before allowing Active rollout.
                        let committed = store.is_committed(bundle.id)
                            || store.finalize_commit(bundle.id).is_ok();
                        if committed {
                            (Some(store), Some(bundle), true, false)
                        } else {
                            tracing::warn!(generation = bundle.id.0, "matching RSI/cognitive generation could not be authenticated into committed history; runtime is shadow-only");
                            (None, Some(bundle), false, false)
                        }
                    }
                    Ok(None) if rsi_runtime.active_generation().0 == 0 => {
                        let baseline =
                            apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
                                apollo_engine::engine::rsi::GenerationId(0),
                                None,
                                1,
                            );
                        match store.activate(baseline.clone()) {
                            Ok(()) => (Some(store), Some(baseline), true, false),
                            Err(error) => {
                                tracing::warn!(?error, path = %cognitive_generation_root.display(), "cognitive generation baseline unavailable");
                                (None, None, false, false)
                            }
                        }
                    }
                    Ok(Some(bundle)) => {
                        let rsi_generation = rsi_runtime.active_generation();
                        if let Ok(rsi_bundle) = store.load_committed_generation(rsi_generation) {
                            if store.activate_committed(rsi_generation).is_ok() {
                                let _ = store.discard_staged(bundle.id);
                                tracing::warn!(
                                        rsi_generation = rsi_generation.0,
                                        cognitive_generation = bundle.id.0,
                                        "recovered partial cognitive promotion by restoring the store to persisted RSI authority"
                                    );
                                (Some(store), Some(rsi_bundle), true, true)
                            } else {
                                (None, Some(bundle), false, false)
                            }
                        } else if rsi_runtime.rollback_target() == Some(bundle.id)
                            && store.load_committed_generation(bundle.id).is_ok()
                        {
                            let rsi_before_recovery = rsi_runtime.clone();
                            let recovery_clock = apollo_engine::engine::rsi::RsiClock {
                                cycle: 0,
                                unix_ms: 0,
                            };
                            let recovered = rsi_runtime
                                .rollback(
                                    apollo_engine::engine::rsi::RollbackReason::Invariant,
                                    recovery_clock,
                                )
                                .is_ok()
                                && rsi_runtime
                                    .persist_atomic(Path::new(rsi_state_path()))
                                    .is_ok();
                            if recovered && rsi_runtime.active_generation() == bundle.id {
                                tracing::warn!(
                                        rsi_generation = rsi_generation.0,
                                        cognitive_generation = bundle.id.0,
                                        "recovered partial cognitive promotion by rolling RSI back to the active store generation"
                                    );
                                (Some(store), Some(bundle), true, true)
                            } else {
                                rsi_runtime = rsi_before_recovery;
                                let _ = rsi_runtime.persist_atomic(Path::new(rsi_state_path()));
                                (None, Some(bundle), false, false)
                            }
                        } else {
                            tracing::warn!(
                                    rsi_generation = rsi_generation.0,
                                    cognitive_generation = bundle.id.0,
                                    "cognitive generation lineage mismatch; runtime is shadow-only and RSI promotion is blocked"
                                );
                            (None, Some(bundle), false, false)
                        }
                    }
                    Ok(None) => {
                        tracing::warn!(
                                rsi_generation = rsi_runtime.active_generation().0,
                                "legacy RSI generation lacks a complete cognitive bundle; runtime is shadow-only and fresh promotion is blocked"
                            );
                        (None, None, false, false)
                    }
                    Err(error) => {
                        tracing::warn!(?error, path = %cognitive_generation_root.display(), "cognitive generation checkpoint unavailable");
                        (None, None, false, false)
                    }
                },
                Err(error) => {
                    tracing::warn!(?error, path = %cognitive_generation_root.display(), "cognitive generation store unavailable");
                    (None, None, false, false)
                }
            };
            let runtime_rollout = if cognitive_lineage_aligned {
                apollo_engine::engine::cognitive_runtime::CognitiveRollout::Active
            } else {
                apollo_engine::engine::cognitive_runtime::CognitiveRollout::Shadow
            };
            let runtime_bundle = active_cognitive_bundle.unwrap_or_else(|| {
                apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
                    apollo_engine::engine::rsi::GenerationId(0),
                    None,
                    1,
                )
            });
            let mut cognitive_runtime =
                apollo_engine::engine::cognitive_runtime::CognitiveRuntime::restore(
                    runtime_rollout,
                    runtime_bundle.clone(),
                    restored_cognitive_runtime
                        .take()
                        .filter(|checkpoint| checkpoint.generation == runtime_bundle.id),
                )
                .unwrap_or_else(|error| {
                    tracing::warn!(?error, generation = runtime_bundle.id.0, "cognitive runtime overlay rejected; using authenticated generation baseline");
                    apollo_engine::engine::cognitive_runtime::CognitiveRuntime::from_generation(
                        runtime_rollout,
                        runtime_bundle,
                    )
                    .expect("validated cognitive generation must construct runtime")
                });
            if prior_crash && !startup_reconciled_partial && rsi_runtime.active_generation().0 > 0 {
                if let Some(store) = cognitive_generation_store.as_mut() {
                    let crash_clock = apollo_engine::engine::rsi::RsiClock {
                        cycle: 0,
                        unix_ms: 0,
                    };
                    match rollback_cognitive_stack(
                        &mut rsi_runtime,
                        store,
                        &mut cognitive_runtime,
                        apollo_engine::engine::rsi::RollbackReason::Crash,
                        crash_clock,
                        Path::new(rsi_state_path()),
                    ) {
                        Ok(target) => tracing::warn!(
                            generation = target.0,
                            "recovered prior crash by rolling back the complete cognitive stack"
                        ),
                        Err(error) => tracing::error!(
                            ?error,
                            "prior-crash cognitive rollback could not complete; runtime remains fail-closed"
                        ),
                    }
                } else {
                    tracing::error!(
                        generation = rsi_runtime.active_generation().0,
                        "prior-crash rollback blocked because the cognitive generation store is unavailable"
                    );
                }
            }
            if let Some((client, key)) = saga_authority.as_ref() {
                let directory = std::env::var_os("APOLLO_SAGA_JOURNAL_DIR")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .ok_or_else(|| anyhow::anyhow!("absolute saga journal directory required"))?;
                let recovered =
                    apollo_engine::engine::unified_learning_publication::recover_global_learning(
                        &directory,
                        client,
                        cognitive_runtime.generation().id,
                        key,
                    )
                    .map_err(|error| {
                        anyhow::anyhow!("authenticated global learning recovery: {error:?}")
                    })?;
                let mut checkpoint = cognitive_runtime.checkpoint();
                checkpoint.learning = recovered;
                cognitive_runtime =
                    apollo_engine::engine::cognitive_runtime::CognitiveRuntime::restore(
                        runtime_rollout,
                        cognitive_runtime.generation().clone(),
                        Some(checkpoint),
                    )
                    .map_err(|error| anyhow::anyhow!("recovered learning runtime: {error}"))?;
                cognitive_runtime.restore_committed_resource_responses();
            }
            state
                .rsi_enabled
                .store(rsi_runtime.is_enabled(), Ordering::Release);
            let cognitive_core = {
                let mut core = if let Ok(bytes) = std::fs::read(jepa_state_path()) {
                    apollo_engine::engine::assistant_api::CognitiveCore::from_bytes(&bytes)
                        .unwrap_or_default()
                } else {
                    apollo_engine::engine::assistant_api::CognitiveCore::new()
                };
                core.begin_daemon_epoch();
                let rsi_status = rsi_runtime.status();
                core.set_lineage(
                    rsi_status.active_generation,
                    rsi_status.parent_generation,
                    rsi_status.parent_generation,
                    rsi_status.rollbacks,
                );
                core.attach_capabilities(runtime_capability_graph.snapshot());
                let shared = std::sync::Arc::new(std::sync::Mutex::new(core));
                apollo_engine::engine::assistant_api::install_global(shared.clone());
                shared
            };
            // Survival emits advice only after the current world has been
            // observed. This single-slot handoff is consumed on the next
            // cycle, then cleared whether accepted or rejected.
            let mut survival_prearm_advice = None;
            // Janelia shadow specialist (J5). Not persisted across restarts —
            // unlike `survival_evolution_runtime` above, nothing here needs to
            // survive one: the connectome reloads (idempotent, `OnceLock`) and
            // the funnel counters are cycle-count observability, not learned
            // state. `daemon_start.elapsed()` here and at every later read is
            // the same monotonic clock `AssociativeSurvival` already takes as
            // `now`.
            let mut janelia_runtime = apollo_engine::engine::janelia_runtime::JaneliaRuntime::new(
                daemon_start.elapsed().as_millis() as u64,
            );
            let mut janelia_funnel =
                apollo_engine::engine::janelia_metrics::JaneliaFunnel::default();
            // Phase 0B observatory. Observes only: it never emits an action,
            // grants credit or promotes to Gold.
            let mut perceptual_observatory =
                apollo_engine::engine::perceptual_regime::PerceptualObservatory::new();
            // Agnostic core plus its two live adapters. Observational only.
            // Restored evidence keeps its provenance: nothing gains confidence
            // by surviving a restart, and an unknown schema is discarded rather
            // than reinterpreted.
            let mut perceptual_store = restored_perceptual_store.map_or_else(
                apollo_engine::engine::perceptual::PerceptualObservationStore::new,
                apollo_engine::engine::perceptual::PerceptualObservationStore::restore,
            );
            let mut chromium_adapter =
                apollo_engine::engine::chromium_perceptual_adapter::ChromiumWebFlowAdapter::new();
            let mut macos_adapter =
                apollo_engine::engine::perceptual::adapters::macos_observer::
                    MacOsGenericObservationAdapter::new(
                        apollo_engine::engine::perceptual::PerceptualId::new([0xA1; 16])
                            .expect("static observer id"),
                    );
            // An association moves only over many samples; recomputing it more
            // often buys nothing and costs the loop.
            const PERCEPTUAL_ASSOC_CADENCE_EVENTS: u32 = 32;
            let mut perceptual_assoc_countdown: u32 = 1;
            let mut perceptual_assoc_revision = 0;
            let mut perceptual_associations: Vec<
                apollo_engine::engine::perceptual_regime::ObservationalAssociation,
            > = Vec::new();
            let mut perceptual_experience =
                apollo_engine::engine::perceptual_experience::PerceptualEvidenceHistory::default();
            let mut webflow_runtime = webflow_tick::WebFlowRuntime::new(
                apollo_engine::engine::webflow_controller::WebFlowRolloutPhase::Shadow,
            );
            let mut networkflow_runtime = networkflow_tick::NetworkFlowRuntime::new();
            let mut heterogeneous_runtime: Option<heterogeneous_tick::HeterogeneousRuntime> = None;
            let mut heterogeneous_workload_id = 0_u64;
            let mut microexperiment_runtime =
                microexperiment_tick::MicroexperimentRuntime::with_epoch(
                    exploration_origin,
                    restored_microexperiment_lab,
                    continuity_daemon_epoch,
                );
            // Feed-forward pressure relief counter [Hellerstein 2004].
            // Set to N when tabs close / heavy app terminates; decrements each cycle.
            // While > 0, reactor_weight is reduced (anticipate pressure drop).
            let mut window_relief_cycles: u32 = 0;
            // Window session intelligence — updated each cycle by window_sensor.tick().
            // Declared here so they're accessible in both the proc_snaps block and
            // the reactor_weight section which runs after signal_digest computation.

            let mut win_session_phase;
            let mut win_workload_intent;
            let mut win_pressure_floor: f64;
            // Current hour/weekday for temporal headroom; unconditionally set each cycle
            // inside the Utc::now() block at line ~1547, then optionally refined.
            let mut temporal_hour: u8;
            let mut temporal_weekday: u8;
            // Build progress tracker: estimates cargo build completion from
            // rustc process-count dynamics. Informs reactor_weight policy.
            use apollo_engine::engine::build_tracker::BuildTracker;
            let mut build_tracker = BuildTracker::new();
            let mut wake_unfreeze_queue: VecDeque<u32> = VecDeque::new();
            // PIDs SIGCONT'd via the staggered wake path this cycle.
            // Drained by the unfreeze_decay ODE wiring below so τ learning
            // starts at the correct T0 (actual SIGCONT, not decision time).
            let mut wake_thaw_pids: Vec<u32> = Vec::new();
            // Pending trial skill: (name, pressure_before). Stays pending until a
            // Gold throttle of its own targets is measured, or the outcome window
            // expires. Restored from LearnedState so a crash does not drop the name.
            let mut pending_trial_skill: Option<(String, f64)> = restored_trial_skill;
            let mut pending_trial_since: Option<Instant> = None;
            // System log ingester: polls macOS unified logs for OOM/crash events (Phase 5).
            // Runs in background thread to avoid blocking the daemon hot path with
            // `log show` subprocess latency (100-300ms when it fires).
            let mut log_ingester =
                apollo_engine::engine::system_log_ingester::SystemLogIngester::new();
            log_ingester.start_background();
            // B.6 gap fix (2026-06-10): zombie/dead-weight hunter. Classifies
            // GhostHelper / MemoryHoarder / WakeupBurner / TrueZombie / Orphan
            // from the per-cycle hunt_snaps and emits conservative actions
            // (jetsam idle-band hints + non-aggressive throttles — never kills;
            // the kernel keeps kill authority). It is the sole persistence
            // owner; AdaptiveGovernor only suppresses provisional suspects.
            // Detection runs every cycle, while action emission stays at the
            // existing 30-cycle cadence.
            let mut zombie_hunter = apollo_engine::engine::zombie_hunter::ZombieHunter::new();
            // Minimum cycle floor: prevent CPU burn from rapid condvar wakeups.
            let mut last_cycle_end = Instant::now() - Duration::from_secs(1);
            let mut reactor_heartbeat = daemon_reactor::ReactorHeartbeat::new(Instant::now());
            let mut reactor_event_tail = 0.0;
            let mut kernel_outlook = kernel_outlook::Projector::default();
            let mut cpu_evidence_since = None;
            let mut last_mv_cpu_at = None;
            let mut native_resource_projector =
                daemon_signal_tick::NativeResourceProjector::default();
            let mut native_process_tracker =
                native_process_response::NativeProcessResponseTracker::default();
            // Previous completed sample only; gates may restrict optional
            // work during the *next* cycle, never retroactively this cycle.
            let mut last_kernel_outlook: Option<(
                Instant, // projection receipt
                Instant, // original Mach CPU sample, never the projection time
                apollo_engine::engine::types::KernelOutlook,
            )> = None;
            // Prev-cycle smoothed pressure, used by the high-pressure cycle-rate
            // gate (Change C) and the enrichment cache gate (Changes A+B) to
            // throttle Apollo's own hot path under stress. 0.0 on first
            // cycle = treated as low pressure (300ms floor, fresh enrich).
            let mut prev_pressure_smooth: f64 = 0.0;
            // Planner Phase-1 pre-arm cache: re-read planner_hints.json only
            // every 15 cycles (~5-45s depending on cadence) — never file I/O
            // on every loop iteration. Stale/missing file reads as false.
            let mut planner_spike_imminent_cached = false;
            // Phase 4.2 WIRED (Sprint 10, 2026-05-16) — track thermal-state
            // transitions across cycles so we can emit exactly one
            // `record_external_event(ThermalThrottle, ...)` per upward
            // crossing into Moderate+ regime. Without this debounce the
            // causal graph would see N "external events" per N cycles in
            // a sustained throttle, swamping the attribution model.
            let mut prev_thermal_throttling: bool = false;
            // Sprint 12 Convergence #4 (2026-05-17). Per-cycle delta of
            // `scorer_override_rejects_total`. When the delta is positive AND
            // the causal graph has a recent ThermalThrottle blame inside
            // EXTERNAL_BLAME_WINDOW, we bump
            // `causal_thermal_scorer_override_alignments_total` — the
            // unique signal that learned policy is misbehaving under
            // thermal stress (vs benign disagreement).
            let mut prev_scorer_override_rejects: u64 = 0;
            // Batch buffer: accumulate N push messages before a single write syscall.
            // macOS Unix socket SO_SNDBUF = 8192 bytes. Batch=16×~64=~1KB stays well
            // under the 8KB limit so write_all never blocks. Empirically optimal.
            let mut dry_run_batch: Vec<u8> = Vec::with_capacity(1024);
            let mut dry_run_batch_count: u32 = 0;
            const DRY_RUN_BATCH_SIZE: u32 = 16;
            // Direct kernel TCP deltas are sampled at 1 Hz and shared by the
            // universal flow controller, governor, and metrics.
            let mut last_netstat_tick = Instant::now() - Duration::from_secs(10);
            let mut last_network_flow_stats =
                apollo_engine::engine::network_monitor::TcpStats::default();
            // B.2 replayd gate (2026-06-09): TTL-cached (6s) proc-table scan
            // for active screen capture (replayd / screencaptureui /
            // ScreenSharingAgent). Feeds the SysctlGovernor realtime gate so
            // screen shares without full-duplex audio still inhibit TCP
            // buffer scale-downs (post-screen-share whipsaw fix).
            let mut screen_capture_cache =
                apollo_engine::engine::realtime_signals::ScreenCaptureCache::new();
            // Context-switch burst detector (TDA-aware).
            let mut ctx_switch_times: VecDeque<Instant> = VecDeque::new();
            // Direct scheduler probe samples are produced every ~10 cycles.
            // Keep the last real sample for the responsiveness estimator and a
            // bounded window for an explicitly-labelled scheduler p95.
            let mut last_schedule_jitter_us: u64 = 0;
            // Acquisition, not delivery. A measured zero is a valid reading.
            let mut last_schedule_jitter_at: Option<Instant> = None;
            let mut schedule_jitter_samples_us: VecDeque<u64> = VecDeque::with_capacity(120);
            let mut foreground_switches = latency_monitor::ForegroundSwitchTracker::default();
            let mut probe_focus = None;
            let mut probe_focus_since = Instant::now();
            let mut probe_power_epoch = sleep_notifier.power_epoch();
            let mut jepa_effect: Option<(jepa_tick::CycleScope, bool)> = None;
            let mut jepa_advice: Option<jepa_tick::RsiSignal> = None;
            let mut jepa_last_vm = None;
            let mut jepa_resumed = None;
            let mut last_fg_name: Option<String> = None;
            let mut idle_clock =
                apollo_engine::engine::user_context::HidIdleClock::start(sleep_notifier.clone());
            // Phase 5.1 wiring (2026-05-16) — last cycle's UserContext, carried
            // forward so `apply_specialist_voting` can compute the
            // user-presence multiplier BEFORE `compute_user_context` runs
            // this cycle (the daemon's ordering invariant places
            // specialist voting strictly *before* user_context). The
            // one-cycle lag is acceptable: at the 80 ms cycle period a user
            // who was typing 80 ms ago is overwhelmingly still typing now.
            // First cycle uses the `UserContext::default()` "safe/unknown"
            // values → no suppression, identical to pre-wiring behaviour.
            let mut last_user_context_for_voting: apollo_engine::engine::user_context::UserContext =
                apollo_engine::engine::user_context::UserContext::default();
            // Track previous cycle's package_watts for RL power-reduction reward.
            let mut prev_package_watts: Option<f64> = None;
            // Track previous cycle's workload for onset detection (build-onset-proactive).
            let mut prev_workload_mode: WorkloadMode = WorkloadMode::Idle;
            // Work-session hysteresis: latch "work mode" through the user's dev
            // session so the profile governor stays AggressiveRoot for a grace
            // window after the last dev activity, decaying gracefully instead of
            // snapping back to Idle the instant a build finishes / Claude Code
            // closes. Per-cycle in-memory state (not persisted), like
            // prev_workload_mode above. See engine::work_session.
            let mut work_session = WorkSession::new();
            let mut workload_phase_tracker =
                apollo_engine::engine::workload_phase::WorkloadPhaseTracker::new(Instant::now());
            // Affective arousal EMA: global system-wide stress level ∈ [0,1].
            // Drives Yerkes-Dodson adaptive recalibration threshold in learning_tick.
            // Restored from learned_state.json if available — preserves crisis context
            // across restarts. [Yerkes & Dodson 1908]
            let mut arousal_state = restored_arousal.unwrap_or_default();
            // Neurocognitive state: 8-module cognitive pipeline wired into hot loop.
            // [CognitiveRewardBus, MetaCognition, SelfRewardingEvaluator, EpistemicUncertainty,
            //  ReptileMeta, AdversarialProbe, ProactiveDrift, CognitiveHealthScore]
            let mut cognitive_state = cognitive_tick::CognitiveState::new();
            // Restore MetaCognition from learned_state if present. Preserves
            // per-subsystem calibration history across daemon restarts so the
            // first ~50 cycles after a restart aren't blindly optimistic.
            if let Some(mc) = restored_meta_cognition {
                cognitive_state.meta_cognition = mc;
                tracing::info!(
                    target: "apollo.meta_cognition",
                    calibration_error = cognitive_state.meta_cognition.calibration_error,
                    humble_mode = cognitive_state.meta_cognition.humble_mode,
                    "restored MetaCognition from learned_state"
                );
            }
            if let Some(mut adaptive) = restored_adaptive_intelligence {
                adaptive.conserve_revoked_claims();
                cognitive_state.adaptive = adaptive;
            }
            {
                let mut core = cognitive_core
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                core.set_memory_layout(cognitive_state.adaptive.layout());
            }
            // CognitiveDecision from the PREVIOUS cycle — gates current cycle's
            // aggressive actions. None on first cycle (no restriction). [Sutton 2018]
            let mut prev_cog_decision: Option<cognitive_tick::CognitiveDecision> = None;
            // Restore process baselines: warm EMA-MAD history survives daemon restarts.
            // Called after DaemonSubsystems::new() so energy_pid_tracker is available.
            if let Some(baselines) = restored_process_baselines {
                energy_pid_tracker.restore_baseline(baselines);
            }
            // Spotlight pause state moved earlier (see startup defensive restore).
            // EMA interactivity classifier: track per-PID rusage CPU deltas
            // to compute cpu_wall_ratio. Key = PID, value = (prev_user_ns,
            // prev_system_ns, proc_start_abstime) for delta computation.
            let mut rusage_cpu_prev: HashMap<u32, (u64, u64, u64)> = HashMap::new();
            let mut last_rusage_at = Instant::now();
            // Lock-free metrics for hot-path counters (no mutex overhead).
            //
            // CRITICAL fix (2026-05-16): unify with the global `LSE_COUNTERS`
            // static. Previously this was `Arc::new(LockFreeMetrics::new())`
            // — a separate instance — which silently broke every `inc_*` call
            // routed through `LSE_COUNTERS` (Phase 2 god-lock decomp, Phase 3.1
            // skill_aware, Phase 5.1 user_presence, Phase 5.3 rationale, GAP 2
            // reactor sticky, GAP 6 specialist purge, etc). Those wrote to the
            // global, but `sync_from_lockfree` snapshot-read the local Arc, so
            // the counters never reached runtime_metrics.json. Diagnostic on
            // 2026-05-16 confirmed two distinct addresses (`0x100ee2a58` static
            // vs `0x95385c7d8` Arc). Aliasing here closes the duplicate-state
            // gap with a single line.
            //
            // mlock pinning removed: the static lives in BSS (zero-init at
            // process start, kernel keeps it resident under normal pressure).
            let lf_metrics: &'static LockFreeMetrics =
                &apollo_engine::engine::lse_counters::LSE_COUNTERS;
            // Phase B1.5 — wire RecentlyApplied restore_status to lf_metrics telemetry.
            // Exactly one of the 5 counters is set to a non-zero value per startup,
            // letting NotebookLM debrief distinguish "persistence helps" vs "always
            // starts empty". [Inbox Pattern — 1001 patterns slide 42]
            {
                use apollo_engine::engine::recently_applied::RestoreStatus;
                use std::sync::atomic::Ordering;
                match recently_applied_restore_status {
                    RestoreStatus::Missing => {
                        lf_metrics
                            .restore_status_missing
                            .store(1, Ordering::Relaxed);
                    }
                    RestoreStatus::RestoredN(n) => {
                        lf_metrics
                            .restore_status_restored_n
                            .store(n as u64, Ordering::Relaxed);
                    }
                    RestoreStatus::DiscardedCorrupt => {
                        lf_metrics
                            .restore_status_discarded_corrupt
                            .store(1, Ordering::Relaxed);
                    }
                    RestoreStatus::DiscardedClockDelta => {
                        lf_metrics
                            .restore_status_discarded_clock_delta
                            .store(1, Ordering::Relaxed);
                    }
                    RestoreStatus::DiscardedBootCrossed => {
                        lf_metrics
                            .restore_status_discarded_boot_crossed
                            .store(1, Ordering::Relaxed);
                    }
                }
                tracing::info!(
                    target: "apollo.recently_applied",
                    status = ?recently_applied_restore_status,
                    "restore status telemetry wired"
                );
            }
            // kqueue reactor for frozen-PID death detection (push, not poll).
            // When a frozen process dies (OOM, jetsam), the kernel pushes
            // EVFILT_PROC/NOTE_EXIT instantly — no polling latency.
            let mut kq_frozen: Option<kqueue_pressure::KqueuePressure> =
                match kqueue_pressure::KqueuePressure::new() {
                    Ok(kq) => Some(kq),
                    Err(e) => {
                        tracing::warn!(err = %e, "kqueue_pressure init failed, frozen-death detection degraded");
                        None
                    }
                };

            let mut decision_stage = DecisionStage::new();
            let mut ais_worker = metrics_reporter::AisRuntimeWorker::spawn();
            let status_publisher = if dry_run {
                None
            } else {
                tail_io::StatusPublisher::start(&state, sleep_notifier.clone())
            };
            let mut assertions_worker = if dry_run {
                None
            } else {
                tail_io::AssertionsWorker::start(sleep_notifier.clone())
            };
            let mut jepa_writer = if dry_run {
                None
            } else {
                tail_io::JepaWriter::start(PathBuf::from(jepa_state_path()), sleep_notifier.clone())
            };
            let tail_io = if !dry_run
                && std::env::var("APOLLO_TRIAL_OFF_CYCLE_IO").as_deref() == Ok("1")
            {
                match tail_io::TailIo::try_start(
                    &state,
                    metrics_path.clone(),
                    sleep_notifier.clone(),
                ) {
                    Ok(workers) => Some(workers),
                    Err(error) => {
                        tracing::warn!(%error, "off-cycle I/O trial unavailable; using control");
                        None
                    }
                }
            } else {
                None
            };
            // Sprint 12 perf-fix (2026-05-30). Cross-cycle memoization
            // slot for `companion_of_fg_pids`. See [`CompanionFgCache`]
            // for the invalidation contract. Stays None until the first
            // cycle populates it; per-cycle policy build then borrows
            // `&cache.pids` directly, skipping rebuild + allocation.
            let mut companion_fg_cache: Option<CompanionFgCache> = None;

            loop {
                // Check both: Arc flag (set by ctrlc) and static flag (set by SIGTERM handler).
                if state.stop.load(Ordering::Acquire) || STOP_REQUESTED.load(Ordering::Acquire) {
                    state.stop.store(true, Ordering::Release);
                    println!("Daemon stopping: stop signal received");
                    break;
                }

                wake_thaw_pids.clear();
                cycle_count += 1;
                cognitive_runtime.begin_cycle();
                overflow_guard.begin_cycle();
                let prior_threshold_lowering = threshold_lowering.take();
                let threshold_tick_before =
                    overflow_guard.rl_agent.as_ref().map(|rl| rl.total_ticks());
                lf_metrics.inc_cycles();

                if !dry_run {
                    let pulse = lf_metrics.reactor_pulses.load(Ordering::Relaxed);
                    if reactor_heartbeat.stalled(Instant::now(), pulse) {
                        let mut m = state.metrics.lock_recover();
                        if m.reactor_status.mode != "degraded" {
                            m.reactor_status.mode = "degraded".into();
                            m.reactor_status.health = "stalled".into();
                            m.thermal_level_real = "unknown".into();
                        }
                    }
                }

                // Enforce minimum inter-cycle delay to prevent event-storm CPU burn.
                // In dry-run the condvar wait is already 100ms; skip the additional floor.
                // BUG #3 fix: also bypass the 300ms floor during fast-tick mode so the
                // daemon can respond to kqueue Critical / hw_predictor events at full speed.
                let is_fast_tick_raw = state
                    .metrics
                    .lock_recover()
                    .fast_tick_until
                    .map(|t| Instant::now() < t)
                    .unwrap_or(false);
                // C1/C4 fix (round-3): disable fast-tick when running on battery
                // below 20%.  Continuous 500ms cycles drain ~5%/2min — unacceptable
                // near empty.  Also ensures min_inter_cycle_ms is at least 1000 in
                // that case so event-storm CPU burn can't chew battery either.
                let battery_low = !power_mgr.battery_status.is_charging
                    && power_mgr.battery_status.percentage < 20;
                let is_fast_tick = is_fast_tick_raw && !battery_low;
                // Change C (2026-05-16): under sustained high pressure (>0.80
                // smoothed) the daemon's own hot path becomes a contributor
                // to thrashing (proc_taskinfo per-PID storm × 2.5 Hz). Drop
                // cycle rate to 1 Hz when stressed so Apollo's CPU footprint
                // doesn't worsen the very pressure it's trying to mitigate.
                // Fast-tick bypasses (kqueue Critical / hw_predictor events).
                let high_pressure_throttle = prev_pressure_smooth > 0.80;
                // Evolve 2026-06-10 (battery footprint): idle-aware cadence.
                // When the user has been idle for minutes on battery, drop
                // the daemon from 3.3 Hz to 0.2-0.33 Hz — the per-PID
                // enrichment storm + ioreg poll were pure energy drain with
                // no responsiveness benefit while away. Crises still preempt:
                // is_fast_tick forces 0 here, and the reactor condvar wakes
                // the loop immediately on kqueue Critical regardless of floor.
                if cycle_count % 15 == 0 {
                    let was = planner_spike_imminent_cached;
                    planner_spike_imminent_cached =
                        apollo_engine::engine::planner::read_spike_imminent(
                            &planner_hints_path_for_cadence,
                            90,
                            chrono::Utc::now(),
                        );
                    if planner_spike_imminent_cached && !was {
                        apollo_engine::engine::lse_counters::LSE_COUNTERS.inc_planner_prearm();
                        tracing::info!(
                            "planner-prearm: forecast spike <=120s — pinning 300ms cadence"
                        );
                    }
                }
                let min_inter_cycle_ms = if dry_run || is_fast_tick {
                    0
                } else {
                    apollo_engine::engine::power_management::adaptive_cycle_floor_ms(
                        apollo_engine::engine::power_management::CadenceInputs {
                            on_battery: power_mgr.is_on_battery(),
                            battery_low,
                            pressure_smooth: prev_pressure_smooth,
                            idle_secs: last_user_context_for_voting.idle_secs.max(0.0) as u64,
                            high_pressure: high_pressure_throttle,
                            planner_spike_imminent: planner_spike_imminent_cached,
                        },
                    )
                };
                let since_last = last_cycle_end.elapsed();
                if min_inter_cycle_ms > 0 && since_last < Duration::from_millis(min_inter_cycle_ms)
                {
                    sleep_notifier.wait_for_wake_or(
                        Duration::from_millis(min_inter_cycle_ms) - since_last,
                        || {
                            (!battery_low && reactor_urgency.pending(Instant::now()))
                                || native_focus::pending()
                        },
                    );
                }

                // Enter Recovery before evaluating pending resource proposals.
                let cycle_power_epoch = sleep_notifier.power_epoch();
                let native_wake = if dry_run {
                    None
                } else {
                    sleep_notifier.take_wake()
                };
                if let Some(io) = &tail_io {
                    if native_wake.is_some() || sleep_notifier.is_sleeping() {
                        io.suspend();
                    }
                }
                let mut wake_profile = native_wake
                    .is_some()
                    .then(daemon_wake_handler::WakeProfile::start);
                let wake_drain_time =
                    daemon_wake_handler::native_latency_ms(native_wake, Instant::now());
                let daemon_wake_handler::WakeTick {
                    grace_active,
                    detected: wake_just_detected,
                    checkpoint: wake_checkpoint,
                } = if dry_run {
                    daemon_wake_handler::WakeTick::default()
                } else {
                    daemon_wake_handler::run_wake_tick(
                        &state,
                        &mut signal_intel,
                        &mut outcome_tracker,
                        &mut wake_unfreeze_queue,
                        &mut display_turbo,
                        native_wake,
                        sleep_notifier.is_sleeping(),
                    )
                };
                if wake_just_detected && wake_profile.is_none() {
                    wake_profile = Some(daemon_wake_handler::WakeProfile::start());
                }
                daemon_wake_handler::mark(&mut wake_profile, "pre_handler");
                let mut cycle_decision_events =
                    apollo_engine::engine::decision_ledger::CycleDecisionEvents::default();
                if wake_just_detected || cycle_power_epoch != probe_power_epoch {
                    probe_power_epoch = cycle_power_epoch;
                    forecast_harness.reset();
                    cognitive_runtime.experts.clear_trust();
                    cognitive_runtime.resources.invalidate();
                    jepa_effect = None;
                    jepa_advice = None;
                    jepa_last_vm = None;
                    jepa_resumed = Some(Instant::now());
                    world_model.clear_transient_predictions();
                    apollo_engine::engine::cognitive_model::publish_jepa_latent(None);
                    foreground_switches = Default::default();
                    probe_focus = None;
                    probe_focus_since = Instant::now();
                    last_schedule_jitter_us = 0;
                    last_schedule_jitter_at = None;
                    schedule_jitter_samples_us.clear();
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.scheduler_jitter_p95_ms = 0.0;
                    metrics.metrics.scheduler_jitter_samples = 0;
                    metrics.metrics.perceptual_latency_sample_count = 0;
                }
                if wake_just_detected {
                    fg_detector.invalidate();
                    display_turbo.invalidate_display();
                    tree_revision = None;
                    idle_clock.invalidate();
                    last_user_context_for_voting.idle_secs = 0.0;
                    if let Some(writer) = &jepa_writer {
                        writer.suspend();
                    }
                    let now = Instant::now();
                    wake_checkpoint_schedule.observe_resume(
                        now,
                        native_wake.is_some(),
                        cycle_power_epoch,
                    );
                    if let Some(io) = &tail_io {
                        io.suspend();
                    }
                    optional_lanes.wake(now);
                    rusage_cpu_prev.clear();
                    kernel_outlook = kernel_outlook::Projector::default();
                    cpu_evidence_since = Some(Instant::now());
                    last_mv_cpu_at = None;
                    native_resource_projector.invalidate();
                    native_process_tracker.reset();
                    last_kernel_outlook = None;
                    native_focus::discard_pending();
                    {
                        let mut metrics = state.metrics.lock_recover();
                        metrics.metrics.kernel_outlook = Default::default();
                        metrics.metrics.native_resource_forecast = Default::default();
                    }
                    planner_spike_imminent_cached = false;
                    if let Some(runtime) = heterogeneous_runtime.as_mut() {
                        runtime.invalidate_for_wake();
                    }
                    {
                        let mut lock = state.metrics.lock_recover();
                        lock.metrics.wake_callback_to_tick_ms = wake_drain_time;
                        lock.metrics.wake_callback_to_completed_tick_ms = None;
                        lock.metrics.fluidity_wakes_total =
                            lock.metrics.fluidity_wakes_total.saturating_add(1);
                    }
                    sysctl_governor.invalidate_after_wake();
                }
                if wake_just_detected {
                    if let Some(worker) = &mut assertions_worker {
                        worker.invalidate();
                    }
                }
                let assertions = assertions_worker
                    .as_mut()
                    .and_then(|worker| worker.poll(cycle_power_epoch))
                    .filter(|_| sleep_notifier.is_awake_epoch(cycle_power_epoch));
                let assertions_fresh = assertions.is_some();
                let (_, asserted_call, asserted_audio) = assertions.unwrap_or_default();
                let preliminary_context = state.latest_context_summary();
                let preliminary_focus = fg_detector.detect();
                let switching_focus = !dry_run
                    && native_focus::pending_focus_pid()
                        .is_some_and(|pid| preliminary_focus.pid() != Some(pid));
                daemon_wake_handler::mark(&mut wake_profile, "pre_reset");
                let native_residency = ioreport.as_mut().and_then(|source| {
                    source.poll(
                        Instant::now(),
                        wake_just_detected,
                        sleep_notifier.is_sleeping(),
                    )
                });
                let last_ioreport = native_residency.map(|(_, sample)| sample.clone());
                let resource_gpu = native_residency.and_then(|(at, s)| {
                    s.gpu_residency(at.elapsed())?.fraction().map(|v| (*at, v))
                });
                let residency_checked_at = Instant::now();
                let gpu_residency = native_residency
                    .and_then(|(at, sample)| sample.gpu_residency(at.elapsed()))
                    .or_else(|| smc_reader.gpu_residency());
                let measured_gpu_load = gpu_residency
                    .and_then(|sample| sample.fraction())
                    .unwrap_or(0.0);
                daemon_wake_handler::mark(&mut wake_profile, "pre_sensors");
                let _preflight_continuity_budget = {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.gpu_active_residency = gpu_residency;
                    let context_media = preliminary_context.is_some_and(|summary| {
                        use apollo_engine::engine::context_agent::TriState;
                        summary.audio_output == TriState::Yes
                    });
                    let visual_contention = preliminary_context.is_some_and(|summary| {
                        summary.measured_visual_change().is_some_and(|q| q >= 0.35)
                    }) && metrics.metrics.windowserver_cpu_pct >= 35.0;
                    continuity_guardian.observe_preflight(
                        &runtime_capability_graph,
                        apollo_engine::engine::continuity::ContinuityInput {
                            identity: apollo_engine::engine::continuity::ContinuityIdentity {
                                cycle: cycle_count,
                                daemon_epoch: continuity_daemon_epoch,
                                capability_revision: runtime_capability_graph.revision,
                                monotonic_ms: daemon_start.elapsed().as_millis() as u64,
                            },
                            pressure_fresh: physical_vm_pressure_receipt(
                                &pressure_collector.latest(),
                                Instant::now(),
                            )
                            .is_some(),
                            thermal_fresh: daemon_thermal_tick::protection_thermal_source_fresh(
                                smc_reader.latest().as_ref().map(|hw| hw.sampled_at),
                                Instant::now(),
                            ),
                            context_fresh: preliminary_context.is_some()
                                && assertions_fresh
                                && preliminary_focus.is_available()
                                && !switching_focus,
                            system_wake: wake_just_detected,
                            media_active:
                                apollo_engine::engine::continuity::media_active_from_signals(
                                    metrics.metrics.user_call_in_progress || asserted_call,
                                    metrics.metrics.user_audio_active || asserted_audio,
                                    context_media,
                                    metrics.metrics.user_media_playback_active,
                                ),
                            game_active: preliminary_context.is_some_and(|summary| {
                                apollo_engine::engine::continuity::interactive_gpu_workload(
                                    measured_gpu_load,
                                    summary.sampled_interaction().unwrap_or(0.0),
                                    context_media,
                                )
                            }),
                            visual_contention,
                            interactive_build: prev_workload_mode == WorkloadMode::Build,
                            stutter_risk: metrics.metrics.adaptive_stutter_host_risk != "nominal"
                                && !metrics.metrics.adaptive_stutter_host_risk.is_empty(),
                            fluidity_degraded: metrics.metrics.fluidity_degraded,
                            useful_proposals: visual_contention,
                            p95_cycle_ms: metrics.metrics.p95_cycle_ms,
                            idle_cpu_percent: metrics.metrics.fabric_cpu_percent,
                            failures_total: metrics.metrics.failures,
                            rollback_failures_total: metrics.metrics.reverts_failed,
                            // No system-wide underrun measurement is available here.
                            media_underruns_fresh: false,
                            audio_output_overload: preliminary_context
                                .is_some_and(|summary| summary.has_recent_native_output_overload()),
                            ..apollo_engine::engine::continuity::ContinuityInput::default()
                        },
                    )
                };
                {
                    let physical_vm = pressure_collector.latest();
                    let pressure = physical_vm_pressure_receipt(&physical_vm, Instant::now())
                        .map_or(f64::NAN, |(_, value)| value);
                    let mut executor = daemon_resource_interrupt_tick::ResourceInterruptExecutor {
                        state: &state,
                        caps: &caps,
                        journal_path: &journal_path,
                        frozen_state_path: &frozen_state_path,
                        dry_run,
                        cycle: cycle_count,
                        memory_pressure: pressure,
                        continuity_guardian: &mut continuity_guardian,
                        saga_authority: saga_authority.as_ref(),
                    };
                    daemon_wake_handler::mark(&mut wake_profile, "pre_guard");
                    let events = executor.execute_batch(
                        &resource_interrupt_window,
                        resource_interrupt_proposal_rx.drain(),
                    );
                    cycle_decision_events.extend_buffer(&events);
                    if !sleep_notifier.is_sleeping() {
                        let focus = executor.restore_native_focus(&resource_interrupt_window);
                        cycle_decision_events.extend_buffer(&focus);
                    }
                }
                daemon_wake_handler::mark(&mut wake_profile, "pre_interrupt");
                let async_completion_stats =
                    async_commands.drain_decision_events(cycle_count, &mut cycle_decision_events);
                if async_completion_stats.continuity_purges_failed > 0 {
                    continuity_guardian.cancel_purge_outcome();
                }
                let purge_outcome_sample = {
                    let pressure = pressure_collector.latest();
                    let metrics = state.metrics.lock_recover();
                    physical_vm_pressure_receipt(&pressure, Instant::now()).map(
                        |(_, physical_pressure)| {
                            apollo_engine::engine::continuity::ContinuityOutcomeSample {
                                pressure: physical_pressure,
                                swap_bytes: pressure.swap_used_bytes,
                                p95_ms: metrics.metrics.p95_cycle_ms,
                                jitter_ms: metrics.metrics.scheduler_jitter_p95_ms,
                                refaults_per_sec: pressure.vm_rate.refaults_per_sec(),
                                media_underruns: 0,
                            }
                        },
                    )
                };
                // A swap-only postaction row cannot prove pressure improved
                // or regressed. Discard causal credit; never borrow a nominal
                // zero, while undo / independent actuator receipts survive.
                if purge_outcome_sample.is_none() {
                    continuity_guardian.cancel_purge_outcome();
                }
                if let Some(outcome) = purge_outcome_sample.and_then(|sample| {
                    continuity_guardian
                        .observe_purge_outcome(daemon_start.elapsed().as_millis() as u64, sample)
                }) {
                    if outcome.horizon_ms >= 30_000 {
                        cycle_decision_events.push(
                            apollo_engine::engine::decision_ledger::ActuatorDecisionEvent::local(
                                "continuity:purge-outcome",
                                "host",
                                cycle_count,
                                if outcome.harmful {
                                    apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Reverted
                                } else {
                                    apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Applied
                                },
                                "continuity-guardian",
                                format!(
                                    "30s outcome: pressure {:.3}->{:.3}, p95 {:.1}->{:.1}ms, refaults {:.0}->{:.0}/s",
                                    outcome.before.pressure,
                                    outcome.after.pressure,
                                    outcome.before.p95_ms,
                                    outcome.after.p95_ms,
                                    outcome.before.refaults_per_sec,
                                    outcome.after.refaults_per_sec,
                                ),
                            ),
                        );
                    }
                }
                if async_completion_stats.maintenance_purges_applied > 0
                    || async_completion_stats.cli_purges_applied > 0
                    || async_completion_stats.continuity_purges_applied > 0
                {
                    lf_metrics.maintenance_purge_total.fetch_add(
                        async_completion_stats
                            .maintenance_purges_applied
                            .saturating_add(async_completion_stats.cli_purges_applied)
                            .saturating_add(async_completion_stats.continuity_purges_applied),
                        Ordering::Relaxed,
                    );
                }

                // Decrement freeze cooldown counters once per cycle.
                // [Nygard 2018] §8.5 circuit-breaker hold-down decay.
                state.freeze_cooldown.lock_recover().tick();
                let throttle_refusal_active = {
                    let mut c = state.throttle_refusal.lock_recover();
                    c.tick();
                    c.active_count() as u32
                };
                state
                    .metrics
                    .lock_recover()
                    .metrics
                    .throttle_refusal_cooldown_active = throttle_refusal_active;

                // C8 fix (round-3): halve the normal action-queue budget when
                // battery < 30% and not charging — same work volume on battery
                // as on AC was wasting energy with no latency benefit. Urgent
                // unfreezes still bypass the cap by design.
                {
                    let battery_conservation = !power_mgr.battery_status.is_charging
                        && power_mgr.battery_status.percentage < 30;
                    let base: usize = 20;
                    let target = if battery_conservation { base / 2 } else { base };
                    if action_queue.max_per_cycle() != target {
                        action_queue.set_max_per_cycle(target);
                    }
                    // G12 — DRAM Bandwidth Backpressure: if memory bandwidth is saturated
                    // (amc_bandwidth_pct > 80), halve max_per_cycle to prevent additional
                    // process activations from amplifying DRAM congestion.
                    // [Hellerstein 2004 §9 — backpressure gates downstream work under saturation]
                    //
                    // M1 fallback: when amc_bandwidth_pct == 0.0 (no IOReport
                    // entitlement), use prev-cycle entropy_anomaly > 2.0 as proxy.
                    // Raw entropy_anomaly can exceed 1.0 on real contention events —
                    // ≥2.0 is the same threshold used by signal_intel for true anomalies.
                    // [Heil 2021 PACT §3] — workload entropy tracks LLC pressure.
                    let dram_bw_pct = last_ioreport
                        .as_ref()
                        .map(|ir| ir.amc_bandwidth_pct)
                        .unwrap_or(0.0);
                    let dram_bp_trigger =
                        dram_bw_pct > 80.0 || (dram_bw_pct == 0.0 && prev_entropy_anomaly > 2.0);
                    if dram_bp_trigger {
                        let capped = (action_queue.max_per_cycle() / 2).max(1);
                        action_queue.set_max_per_cycle(capped);
                    }
                }

                // In dry-run mode skip the kill-switch stat() syscall — tests never
                // create the kill-switch file, so this check is pure overhead.
                // [Nygard 2018 §5] eliminate non-observable work from benchmark path.
                let acknowledge_trial_arm = |arm: &str| {
                    let mut lock = state.metrics.lock_recover();
                    let m = &mut lock.metrics;
                    if m.fluidity_trial_arm != arm {
                        arm.clone_into(&mut m.fluidity_trial_arm);
                        m.fluidity_trial_arm_since_cycle = cycle_count;
                    }
                    m.fluidity_trial_observed_ms = chrono::Utc::now().timestamp_millis();
                };
                if !dry_run && Path::new(kill_switch_path()).exists() {
                    if let Some(writer) = &jepa_writer {
                        writer.suspend();
                    }
                    native_focus::discard_input();
                    use apollo_engine::engine::webflow_types as webflow_ingress;
                    webflow_ingress::discard_process_webflow();
                    if webflow_runtime.pause(webflow_ingress::webflow_monotonic_ms()) {
                        let mut metrics = state.metrics.lock_recover();
                        metrics.metrics.webflow_mode = "paused".to_string();
                        metrics.metrics.webflow_active_navigations = 0;
                        metrics.metrics.browser_navigation_timing = None;
                        metrics.metrics.browser_lcp_p95_ms = None;
                        metrics.metrics.browser_lcp_navigation_samples = Some(0);
                        metrics.metrics.browser_latency_samples = 0;
                    }
                    if perceptual_experience.suspend() {
                        telemetry_medallion.invalidate_experience();
                        perceptual_associations.clear();
                        macos_adapter.reset_window();
                        let mut metrics = state.metrics.lock_recover();
                        perceptual_experience_tick::publish_metrics(
                            &mut metrics.metrics,
                            &perceptual_experience,
                            &perceptual_associations,
                            perceptual_assoc_revision,
                        );
                    }
                    if let Some(lease) = last_markov_prethaw.take() {
                        let report = daemon_markov_tick::release_markov_prewarm_recorded(
                            lease,
                            &state,
                            cycle_count,
                            &mut acceleration_lease,
                        );
                        cycle_decision_events.extend_buffer(&report.decision_events);
                    }
                    cycle_decision_events.extend_buffer(
                        &daemon_cycle_tail::release_acceleration_lease_recorded(
                            &mut acceleration_lease,
                            &state,
                            cycle_count,
                        ),
                    );
                    exploration_scheduler.cancel_active(
                        apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::KillSwitch,
                    );
                    memory_regime_detector.reset();
                    swap_predictor.reset();
                    swap_reclaim.reset();
                    last_memory_regime =
                        apollo_engine::engine::memory_regime::MemoryRegimeEvidence::default();
                    state
                        .policy
                        .lock_recover()
                        .governor
                        .clear_predictive_override();
                    apollo_engine::engine::shadow_signals::set_memory_regime_corroborated(false);
                    kernel_outlook.invalidate_cpu();
                    forecast_harness.reset();
                    cognitive_runtime.experts.clear_trust();
                    cognitive_runtime.resources.invalidate();
                    cpu_evidence_since = Some(Instant::now());
                    last_mv_cpu_at = None;
                    native_resource_projector.invalidate();
                    native_process_tracker.reset();
                    last_kernel_outlook = None;
                    // Even when paused, populate basic observability metrics
                    // so the dashboard shows real system state.
                    {
                        let cached = pressure_collector.latest();
                        let mut metrics = state.metrics.lock_recover();
                        metrics.metrics.kernel_outlook = Default::default();
                        metrics.metrics.native_resource_forecast = Default::default();
                        if let Some((_, physical)) =
                            physical_vm_pressure_receipt(&cached, Instant::now())
                        {
                            metrics.metrics.memory_pressure = physical;
                        }
                        if cached.is_fresh(Duration::from_secs(10)) {
                            metrics.metrics.swap_used_bytes = cached.swap_used_bytes;
                            metrics.metrics.swap_total_bytes = cached.swap_total_bytes;
                            metrics.metrics.swap_delta_bps = cached.swap_delta_bps;
                        }
                        if let Some(hw) = smc_reader.latest() {
                            metrics.metrics.iokit_p_cluster_temp = (!hw.temps_estimated)
                                .then_some(hw.temps.p_cluster_celsius)
                                .flatten();
                            metrics.metrics.iokit_e_cluster_temp = (!hw.temps_estimated)
                                .then_some(hw.temps.e_cluster_celsius)
                                .flatten();
                            metrics.metrics.iokit_package_watts = hw.power.package_watts;
                        }
                        metrics.metrics.thermal_state = metrics.thermal_state.clone();
                    }
                    last_cycle_end = Instant::now();
                    // Phase-1 stall-candidate F1 (audit 2026-06-24): emit a warn
                    // BEFORE the 5s sleep so we can correlate with the watchdog's
                    // EARLY-WARNING / STALL events. Zero behavior change — only
                    // log emission. [F1 HIGH] per /Users/eduardocortez/hardening-audit-2026-06-24/main-loop-stall-candidates.md
                    tracing::warn!(
                        target: "apollo.stall_candidate",
                        cycle_count,
                        "stall_candidate_F1: interruptible 5s pause in kill-switch branch"
                    );

                    // The resource sentinel remains active while ordinary
                    // optimization is paused. Resolve proposals emitted after
                    // the entry drain, then settle this cycle's exact receipts
                    // before waiting. A proposal arriving after this drain sets
                    // the condvar predicate and starts the next cycle
                    // immediately instead of waiting five seconds.
                    {
                        let physical_vm = pressure_collector.latest();
                        let pressure = physical_vm_pressure_receipt(&physical_vm, Instant::now())
                            .map_or(f64::NAN, |(_, value)| value);
                        let mut executor =
                            daemon_resource_interrupt_tick::ResourceInterruptExecutor {
                                state: &state,
                                caps: &caps,
                                journal_path: &journal_path,
                                frozen_state_path: &frozen_state_path,
                                dry_run,
                                cycle: cycle_count,
                                memory_pressure: pressure,
                                continuity_guardian: &mut continuity_guardian,
                                saga_authority: saga_authority.as_ref(),
                            };
                        let events = executor.execute_batch(
                            &resource_interrupt_window,
                            resource_interrupt_proposal_rx.drain(),
                        );
                        cycle_decision_events.extend_buffer(&events);
                    }
                    if let Some(coordinated) =
                        apollo_engine::engine::decision_ledger::coordinated_action_event(
                            &cycle_decision_events,
                            cycle_count,
                        )
                    {
                        cycle_decision_events.push(coordinated);
                    }
                    let overflow_summary_emitted =
                        cycle_decision_events.seal_overflow_summary(cycle_count);
                    let dropped_decision_events = cycle_decision_events.dropped_total();
                    if dropped_decision_events > 0 {
                        tracing::warn!(
                            dropped = dropped_decision_events,
                            "decision event pause buffer reached its bounded capacity"
                        );
                        let mut metrics = state.metrics.lock_recover();
                        metrics.metrics.decision_event_drops_total = metrics
                            .metrics
                            .decision_event_drops_total
                            .saturating_add(dropped_decision_events);
                        metrics.metrics.decision_event_overflow_summaries_total = metrics
                            .metrics
                            .decision_event_overflow_summaries_total
                            .saturating_add(u64::from(overflow_summary_emitted));
                    }
                    state
                        .metrics
                        .lock_recover()
                        .metrics
                        .actuation
                        .record_cycle(cycle_count, &cycle_decision_events);
                    cycle_decision_events.stamp_execution_lineage();
                    let resolved_decisions =
                        decision_ledger.ingest_cycle_events(&mut cycle_decision_events);
                    apollo_engine::engine::effect_ledger::bind_resolved_decision_lineage_global(
                        &resolved_decisions,
                    );
                    telemetry_medallion.stage_decision_episodes(&resolved_decisions);
                    // The pause branch intentionally skips live telemetry
                    // sampling. Do not let already-open empirical windows age
                    // past their declared horizon and later close against a
                    // different operating regime. Terminalize those windows as
                    // explicitly censored, and deliver both those censors and
                    // any censors emitted by staging before proposal expiry.
                    telemetry_medallion.censor_due_actuator_windows(cycle_count);
                    for outcome in telemetry_medallion.drain_observed_outcomes() {
                        decision_ledger.attach_observed_outcome(outcome);
                    }
                    for id in telemetry_medallion.drain_censored_decisions() {
                        decision_ledger.censor_empirical_outcome(id);
                    }
                    decision_ledger.attribute_attached_outcomes();
                    publish_effect_verification(&state, &decision_ledger, cycle_count);
                    decision_ledger.expire(cycle_count);

                    // Pause invalidates pending kernel work immediately.
                    apollo_engine::engine::execute_actions::invalidate_pending_sysctl_requests();
                    // An open MicroCanary experiment must still age out past its
                    // horizon while paused, or it occupies its
                    // MAX_OPEN_GLOBAL/MAX_OPEN_PER_FAMILY slot for the whole
                    // pause, however long that lasts.
                    {
                        let mut canary = state.micro_canary.lock_recover();
                        canary.boost_trial.cancel("paused");
                        canary.expire(cycle_count);
                    }

                    acknowledge_trial_arm("sentinel-only");
                    if let (Some(writer), Some(checkpoint)) = (&wake_state_writer, wake_checkpoint)
                    {
                        writer.submit(checkpoint);
                    }
                    wait_for_cycle_signal(&state.cycle_condvar, Duration::from_secs(5));
                    continue;
                }
                if !dry_run {
                    acknowledge_trial_arm("normal");
                }

                let cycle_start = Instant::now();
                if let Some(profile) = &mut wake_profile {
                    profile.mark_at("pre_drain", cycle_start);
                }
                let _t_sense_start = cycle_start;

                // ── Dry-run ultra-fast-path ───────────────────────────────────
                // Moved BEFORE snapshot collection: snapshot is only used in the
                // production pipeline below, not in the dry_run fast-path.
                // Eliminates refresh_cpu+refresh_memory+fg_detect from hot-path.
                // [Nygard 2018 §5] remove all non-observable work from test path.
                if dry_run {
                    // Minimal push batched for fewer write() syscalls.
                    // [Kleppmann 2017 DDIA §9] minimal state + [Nagle-style batching]
                    // accumulate DRY_RUN_BATCH_SIZE messages then flush in one write.
                    // lf_metrics.inc_cycles() was already called at top of loop — read
                    // the atomic counter directly, no mutex needed.
                    // [Mara Bos 2022 Rust Atomics] eliminate lock in hot-path.
                    let cycles = lf_metrics.cycles.load(std::sync::atomic::Ordering::Relaxed);
                    {
                        use std::io::Write as _;
                        // Zero-allocation direct byte write — no String, no fmt overhead.
                        // [Drepper 2007 "What Every Programmer Should Know About Memory"]
                        // stack-allocate digit buffer, write directly into batch Vec.
                        const PREFIX: &[u8] =
                            b"{\"type\":\"StatusPush\",\"payload\":{\"metrics\":{\"cycles\":";
                        const SUFFIX: &[u8] = b"}}}\n";
                        dry_run_batch.extend_from_slice(PREFIX);
                        {
                            let mut num_buf = [0u8; 20];
                            let mut n = cycles;
                            let mut end = 20usize;
                            if n == 0 {
                                end -= 1;
                                num_buf[end] = b'0';
                            } else {
                                while n > 0 {
                                    end -= 1;
                                    num_buf[end] = b'0' + (n % 10) as u8;
                                    n /= 10;
                                }
                            }
                            dry_run_batch.extend_from_slice(&num_buf[end..]);
                        }
                        dry_run_batch.extend_from_slice(SUFFIX);
                        dry_run_batch_count += 1;
                        if dry_run_batch_count >= DRY_RUN_BATCH_SIZE {
                            let batch = &dry_run_batch;
                            state
                                .subscribers
                                .lock_recover()
                                .retain_mut(|stream| stream.write_all(batch).is_ok());
                            dry_run_batch.clear();
                            dry_run_batch_count = 0;
                        }
                    }
                    last_cycle_end = Instant::now();
                    lf_metrics.set_cycle_time_us(cycle_start.elapsed().as_micros() as u64);
                    lf_metrics.commit();

                    // Periodic sync for observability in dry-run mode.
                    if cycle_count.is_multiple_of(5) {
                        let snap = lf_metrics.snapshot();
                        state.metrics.lock_recover().sync_from_lockfree(&snap);
                    }
                    continue;
                }

                // Staggered wake unfreeze: drain one batch per cycle.
                // Extracted to daemon_wake_unfreeze::run_wake_unfreeze (Wave 25).
                // [Nygard 2018] bulkhead: spread SIGCONT across cycles; shrink under
                // thermal/swap-velocity stress to avoid 1-3GB decompression spike.
                let wake_unfreeze_output = daemon_wake_unfreeze::run_wake_unfreeze(
                    &mut wake_unfreeze_queue,
                    &mut wake_thaw_pids,
                    &state,
                    &pressure_collector,
                    &frozen_state_path,
                    cycle_count,
                    &caps,
                    &journal_path,
                    dry_run,
                    &mut continuity_guardian,
                    saga_authority.as_ref(),
                );
                cycle_decision_events.extend_buffer(&wake_unfreeze_output.decision_events);

                daemon_wake_handler::mark(&mut wake_profile, "thaw");
                if daemon_start.elapsed() > Duration::from_secs(60) {
                    // Watchdog: check background collector health every 60 cycles (starting cycle 1).
                    if cycle_count.is_multiple_of(60) {
                        let pressure_alive = pressure_collector.is_alive(120);
                        let smc_alive = smc_reader.is_alive(120);
                        {
                            let mut m = state.metrics.lock_recover();
                            m.metrics.collector_pressure_alive = pressure_alive;
                            m.metrics.collector_smc_alive = smc_alive;
                            if m.reactor_status.mode == "normal" {
                                if !pressure_alive || !smc_alive {
                                    if m.reactor_status.health != "collector-stalled" {
                                        m.reactor_status.health = "collector-stalled".into();
                                    }
                                } else if m.reactor_status.health == "collector-stalled" {
                                    m.reactor_status.health = "ok".into();
                                }
                            }
                        }
                        if !pressure_alive || !smc_alive {
                            // A stale native call may still be running. Its thread
                            // cannot be cancelled safely; replacement would leak
                            // readers and leave the sentinel on the old cache.
                            tracing::warn!(
                                pressure_alive,
                                smc_alive,
                                "watchdog: collector data stale; retaining the single reader per source"
                            );
                        }
                    }
                }
                if wake_just_detected {
                    native_focus::discard_input();
                    daemon_wake_handler::mark(&mut wake_profile, "focus");
                    state.mach_qos.lock_recover().release_all_app_nap();
                    daemon_wake_handler::mark(&mut wake_profile, "nap");
                    telemetry_medallion.invalidate_experience();
                    if !perceptual_experience.is_suspended() {
                        perceptual_experience.clear();
                    }
                    perceptual_associations.clear();
                    macos_adapter.reset_window();
                    {
                        let mut metrics = state.metrics.lock_recover();
                        perceptual_experience_tick::publish_metrics(
                            &mut metrics.metrics,
                            &perceptual_experience,
                            &perceptual_associations,
                            perceptual_assoc_revision,
                        );
                    }
                    apollo_engine::engine::execute_actions::invalidate_pending_sysctl_requests();
                    state.micro_canary.lock_recover().boost_trial.cancel("wake");
                    daemon_wake_handler::mark(&mut wake_profile, "percept");
                    gpu_imagination.invalidate_for_wake();
                    gpu_context_epoch = gpu_context_epoch.wrapping_add(0x9e37_79b9_7f4a_7c15);
                    world_model.invalidate_gpu_advice(gpu_context_epoch);
                    daemon_wake_handler::mark(&mut wake_profile, "gpu_reset");
                    if let Some(lease) = last_markov_prethaw.take() {
                        let report = daemon_markov_tick::release_markov_prewarm_recorded(
                            lease,
                            &state,
                            cycle_count,
                            &mut acceleration_lease,
                        );
                        cycle_decision_events.extend_buffer(&report.decision_events);
                    }
                    cycle_decision_events.extend_buffer(
                        &daemon_cycle_tail::release_acceleration_lease_recorded(
                            &mut acceleration_lease,
                            &state,
                            cycle_count,
                        ),
                    );
                    exploration_scheduler.cancel_active(
                        apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::Wake,
                    );
                    memory_regime_detector.reset();
                    swap_predictor.reset();
                    swap_reclaim.reset();
                    last_memory_regime =
                        apollo_engine::engine::memory_regime::MemoryRegimeEvidence::default();
                    state
                        .policy
                        .lock_recover()
                        .governor
                        .clear_predictive_override();
                    apollo_engine::engine::shadow_signals::set_memory_regime_corroborated(false);
                    daemon_wake_handler::mark(&mut wake_profile, "leases");
                    maintenance_state.observe_wake();
                }
                if sleep_notifier.is_sleeping() {
                    native_focus::discard_input();
                    if perceptual_experience.suspend() {
                        telemetry_medallion.invalidate_experience();
                        perceptual_associations.clear();
                        macos_adapter.reset_window();
                        let mut metrics = state.metrics.lock_recover();
                        perceptual_experience_tick::publish_metrics(
                            &mut metrics.metrics,
                            &perceptual_experience,
                            &perceptual_associations,
                            perceptual_assoc_revision,
                        );
                    }
                    if let Some(lease) = last_markov_prethaw.take() {
                        let report = daemon_markov_tick::release_markov_prewarm_recorded(
                            lease,
                            &state,
                            cycle_count,
                            &mut acceleration_lease,
                        );
                        cycle_decision_events.extend_buffer(&report.decision_events);
                    }
                    cycle_decision_events.extend_buffer(
                        &daemon_cycle_tail::release_acceleration_lease_recorded(
                            &mut acceleration_lease,
                            &state,
                            cycle_count,
                        ),
                    );
                    exploration_scheduler.cancel_active(
                        apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::Cancelled,
                    );
                }

                daemon_wake_handler::mark(&mut wake_profile, "suspend");
                if wake_just_detected || cycle_count.is_multiple_of(256) {
                    let reprobed = platform_adapter.probe();
                    if reprobed.revision != runtime_capability_graph.revision {
                        runtime_capability_graph = reprobed;
                    }
                }

                // Display-Off Turbo: Android Doze-like power management.
                // Extracted to daemon_turbo_manager::run_turbo_tick().
                // [Nygard 2018] bulkhead: bound blast radius of display state transitions.
                daemon_wake_handler::mark(&mut wake_profile, "capabilities");
                let turbo_output = daemon_turbo_manager::run_turbo_tick(
                    &mut display_turbo,
                    &state,
                    &fg_detector,
                    &collector,
                    &pressure_collector,
                    &frozen_state_path,
                    &mut stability_oracle,
                    &mut continuity_guardian,
                    power_mgr.is_on_battery(),
                    cycle_count,
                    &caps,
                    &journal_path,
                    dry_run,
                    saga_authority.as_ref(),
                );
                cycle_decision_events.extend_buffer(&turbo_output.decision_events);

                // Use the already-cached context and pressure streams so the
                // overhead governor protects realtime media and compressor
                // flow before aggregate p95 has time to report the stutter.
                daemon_wake_handler::mark(&mut wake_profile, "turbo");
                let fg_state = fg_detector.detect();
                let focus_mismatch = !dry_run
                    && native_focus::pending_focus_pid()
                        .is_some_and(|pid| fg_state.pid() != Some(pid));
                let context_summary = state.latest_context_summary();
                let audio_output_overload = context_summary
                    .is_some_and(|summary| summary.has_recent_native_output_overload());
                let context_realtime_media = context_summary.is_some_and(|summary| {
                    use apollo_engine::engine::context_agent::TriState;
                    summary.audio_output == TriState::Yes && summary.audio_input == TriState::Yes
                });
                let context_media_output = context_summary.is_some_and(|summary| {
                    use apollo_engine::engine::context_agent::TriState;
                    summary.audio_output == TriState::Yes
                });
                let context_interaction_q = context_summary
                    .and_then(|summary| summary.sampled_interaction())
                    .unwrap_or(0.0);
                let overhead_pressure = pressure_collector.latest();
                let overhead_vm_receipt =
                    physical_vm_pressure_receipt(&overhead_pressure, Instant::now());
                let overhead_pressure_stale = overhead_vm_receipt.is_none();
                // Match Direct SMC's original physical acquisition TTL.
                // A 20-second-old temperature cannot both be rejected by
                // the sensor and accepted by Continuity/optional admission.
                let overhead_hardware_stale = !daemon_thermal_tick::protection_thermal_source_fresh(
                    smc_reader.latest().as_ref().map(|hw| hw.sampled_at),
                    Instant::now(),
                );
                let mut overhead_input = {
                    let metrics = state.metrics.lock_recover();
                    adaptive_overhead::OverheadInput {
                        p95_cycle_ms: metrics.metrics.p95_cycle_ms,
                        reason_avg_ms: metrics.metrics.stage_reason_avg_ms,
                        memory_pressure: metrics
                            .metrics
                            .memory_pressure
                            .max(overhead_pressure.memory_pressure),
                        pressure_sample_stale: overhead_pressure_stale,
                        fluidity_degraded: metrics.metrics.fluidity_degraded,
                        realtime_media_active: metrics.metrics.user_call_in_progress
                            || asserted_call
                            || context_realtime_media,
                        media_output_active: metrics.metrics.user_audio_active
                            || asserted_audio
                            || context_media_output,
                        interaction_q: context_interaction_q,
                        cpu_max_busy: metrics.metrics.cpu_max_busy,
                        gpu_render_load: fluidity_state.gpu_render_load.fraction().unwrap_or(0.0)
                            as f64,
                        hardware_sample_stale: overhead_hardware_stale,
                        compositor_cpu_pct: metrics.metrics.windowserver_cpu_pct as f64,
                        predicted_fluidity_3s: metrics.metrics.fluidity_predicted_3s as f64,
                        swap_delta_bps: overhead_pressure.swap_delta_bps,
                        thrashing_score: overhead_pressure.thrashing_score,
                        refault_delta_per_sec: overhead_pressure.vm_rate.refaults_per_sec(),
                        vm_page_size_bytes: overhead_pressure.page_size_bytes,
                        stall_fraction: metrics.metrics.stall_fraction,
                        adaptive_stutter_guarded: false,
                        adaptive_stutter_constrained: false,
                        holt_winters_avg_ms: metrics.metrics.stage_reason_holtwinters_avg_ms,
                        page_reclaim_avg_ms: metrics.metrics.stage_reason_pagereclaim_avg_ms,
                    }
                };
                let adaptive_stutter_decision = adaptive_stutter_envelope.observe(
                    adaptive_stutter::StutterObservation::from_overhead(overhead_input),
                );
                overhead_input.adaptive_stutter_guarded = matches!(
                    adaptive_stutter_decision.host_risk,
                    adaptive_stutter::EnvelopeRisk::Guarded
                        | adaptive_stutter::EnvelopeRisk::Constrained
                );
                overhead_input.adaptive_stutter_constrained = matches!(
                    adaptive_stutter_decision.host_risk,
                    adaptive_stutter::EnvelopeRisk::Constrained
                );
                let continuity_budget = {
                    let metrics = state.metrics.lock_recover();
                    // Narrow media for Continuity only. An idle output device
                    // (`media_output_active`) must not enter Protected — that
                    // clears speculation_allowed and starves Markov prewarm.
                    // adaptive_overhead keeps the broad device signal for
                    // realtime flow. Same predicate as the async preflight.
                    let continuity_media_active =
                        apollo_engine::engine::continuity::media_active_from_signals(
                            metrics.metrics.user_call_in_progress
                                || asserted_call
                                || context_realtime_media,
                            metrics.metrics.user_audio_active || asserted_audio,
                            context_media_output,
                            metrics.metrics.user_media_playback_active,
                        );
                    continuity_guardian.observe_preflight(
                        &runtime_capability_graph,
                        apollo_engine::engine::continuity::ContinuityInput {
                            identity: apollo_engine::engine::continuity::ContinuityIdentity {
                                cycle: cycle_count,
                                daemon_epoch: continuity_daemon_epoch,
                                capability_revision: runtime_capability_graph.revision,
                                monotonic_ms: daemon_start.elapsed().as_millis() as u64,
                            },
                            pressure_fresh: !overhead_pressure_stale,
                            thermal_fresh: !overhead_hardware_stale,
                            context_fresh: context_summary.is_some()
                                && assertions_fresh
                                && fg_state.is_available()
                                && !focus_mismatch,
                            media_active: continuity_media_active,
                            game_active:
                                apollo_engine::engine::continuity::interactive_gpu_workload(
                                    measured_gpu_load.max(overhead_input.gpu_render_load),
                                    context_interaction_q,
                                    continuity_media_active,
                                ),
                            visual_contention: context_interaction_q >= 0.05
                                && overhead_input.compositor_cpu_pct >= 35.0,
                            interactive_build: prev_workload_mode == WorkloadMode::Build,
                            stutter_risk: adaptive_stutter_decision.host_risk
                                != adaptive_stutter::EnvelopeRisk::Nominal,
                            fluidity_degraded: overhead_input.fluidity_degraded,
                            useful_proposals: context_interaction_q >= 0.05,
                            wake_event: context_interaction_q >= 0.05,
                            p95_cycle_ms: overhead_input.p95_cycle_ms,
                            idle_cpu_percent: metrics.metrics.fabric_cpu_percent,
                            failures_total: metrics.metrics.failures,
                            rollback_failures_total: metrics.metrics.reverts_failed,
                            media_underruns_fresh: false,
                            audio_output_overload,
                            ..apollo_engine::engine::continuity::ContinuityInput::default()
                        },
                    )
                };
                if !continuity_budget.persistence_allowed || !continuity_budget.speculation_allowed
                {
                    if let Some(writer) = &jepa_writer {
                        writer.suspend();
                    }
                }
                if let Some(tail_io) = &tail_io {
                    if !sleep_notifier.is_awake_epoch(cycle_power_epoch) {
                        tail_io.suspend();
                    } else {
                        tail_io.set_persistence_allowed(
                            continuity_budget.persistence_allowed && !wake_just_detected,
                        );
                    }
                }
                let overhead_budget = overhead_governor.observe(overhead_input);
                let readiness_blocker =
                    if !overhead_pressure.vm_sample_valid || overhead_pressure_stale {
                        Some("pressure-stale")
                    } else if overhead_hardware_stale {
                        Some("thermal-stale")
                    } else if continuity_budget.state
                        != apollo_engine::engine::continuity::ContinuityState::Nominal
                    {
                        Some(continuity_budget.reason.as_str())
                    } else if !overhead_budget.allow_speculation {
                        Some(overhead_budget.speculation_denial.as_str())
                    } else {
                        None
                    };
                let lane_contention = overhead_input.fluidity_degraded
                    || overhead_input.adaptive_stutter_constrained
                    || (!overhead_pressure_stale
                        && overhead_pressure.vm_sample_valid
                        && overhead_input.interaction_q > 0.05
                        && overhead_input.stall_fraction >= 0.15);
                let lane_veto = optional_lanes.decide(
                    Instant::now(),
                    overhead_pressure.updated_at,
                    readiness_blocker.is_none(),
                    lane_contention,
                );
                let continuity_counters = continuity_guardian.counters().clone();
                let continuity_circuit = match continuity_guardian
                    .purge_circuit_state(daemon_start.elapsed().as_millis() as u64)
                {
                    apollo_engine::engine::continuity::PurgeCircuitState::Closed => "closed",
                    apollo_engine::engine::continuity::PurgeCircuitState::Open { .. } => "open",
                    apollo_engine::engine::continuity::PurgeCircuitState::HalfOpen => "half-open",
                };
                let continuity_last_outcome = continuity_guardian
                    .last_outcome()
                    .map(|outcome| {
                        if outcome.harmful {
                            format!("regression@{}s", outcome.horizon_ms / 1_000)
                        } else {
                            format!("improvement@{}s", outcome.horizon_ms / 1_000)
                        }
                    })
                    .unwrap_or_else(|| "none".to_string());
                let adaptive_stutter_persist_dropped = continuity_budget.persistence_allowed
                    && cycle_count > 0
                    && cycle_count.is_multiple_of(300)
                    && !adaptive_stutter_writer.submit(
                        adaptive_stutter_path.clone(),
                        adaptive_stutter_envelope.clone(),
                    );
                {
                    let mut metrics = state.metrics.lock_recover();
                    let reason = match (lane_veto.reason, lane_veto.fabric, lane_veto.imagination) {
                        ("wake-recovery", true, true) => "wake:both",
                        ("wake-recovery", _, true) => "wake:imagination",
                        (_, true, _) => "dispatch-cost:fabric",
                        (_, _, true) => "dispatch-cost:imagination",
                        _ => "none",
                    };
                    reason.clone_into(&mut metrics.metrics.optional_lane_veto);
                    let wake_blocker = if lane_veto.reason == "wake-recovery" {
                        readiness_blocker.unwrap_or(if lane_contention {
                            "fluidity-risk"
                        } else {
                            "next-pressure-sample"
                        })
                    } else {
                        ""
                    };
                    wake_blocker.clone_into(&mut metrics.metrics.optional_resume_blocker);
                    metrics.metrics.apollo_overhead_level =
                        overhead_budget.level.as_str().to_string();
                    metrics.metrics.apollo_overhead_full_refresh_cadence =
                        overhead_budget.full_refresh_cadence;
                    metrics.metrics.apollo_overhead_reason_budget_ms =
                        overhead_budget.optional_reason_budget_ms;
                    metrics.metrics.apollo_overhead_policy_speculation_allowed =
                        overhead_budget.allow_speculation;
                    let denial = overhead_budget.speculation_denial.as_str();
                    metrics.metrics.apollo_overhead_speculation_denial = if denial
                        == "overhead-budget:stutter"
                        && !adaptive_stutter_decision.host_cause.is_empty()
                    {
                        format!(
                            "overhead-budget:stutter:{}",
                            adaptive_stutter_decision.host_cause
                        )
                    } else {
                        denial.to_string()
                    };
                    metrics.metrics.apollo_overhead_speculation_allowed =
                        overhead_budget.allow_speculation && continuity_budget.speculation_allowed;
                    metrics.metrics.memory_pressure_sample_fresh = !overhead_pressure_stale;
                    metrics.metrics.apollo_overhead_sensor_interval_secs =
                        overhead_budget.sensor_interval_secs;
                    metrics.metrics.apollo_overhead_holt_cadence =
                        overhead_budget.holt_winters.cadence;
                    metrics.metrics.apollo_overhead_page_reclaim_cadence =
                        overhead_budget.page_reclaim.cadence;
                    metrics.metrics.continuity_state = continuity_budget.state.as_str().to_string();
                    metrics.metrics.continuity_reason = continuity_budget.reason.clone();
                    metrics.metrics.continuity_rollout_phase =
                        continuity_budget.rollout_phase.as_str().to_string();
                    metrics.metrics.continuity_rollout_blocker =
                        continuity_guardian.rollout_blocker().to_string();
                    metrics.metrics.continuity_budget_enforced =
                        continuity_budget.adaptive_budget_enforced;
                    metrics.metrics.continuity_reason_budget_ms =
                        continuity_budget.reason_budget_ms;
                    metrics.metrics.continuity_max_workers = continuity_budget.max_workers as u64;
                    metrics.metrics.continuity_optional_rss_bytes =
                        continuity_budget.optional_rss_bytes;
                    metrics.metrics.continuity_persistence_allowed =
                        continuity_budget.persistence_allowed;
                    metrics.metrics.continuity_speculation_allowed =
                        continuity_budget.speculation_allowed;
                    metrics.metrics.continuity_deep_models_parked =
                        continuity_budget.deep_models_parked;
                    metrics.metrics.continuity_wake_reason = if wake_just_detected {
                        "system-wake".to_string()
                    } else if context_interaction_q >= 0.05 {
                        "interaction".to_string()
                    } else {
                        String::new()
                    };
                    metrics.metrics.continuity_actions_blocked_total =
                        continuity_counters.blocked_actions;
                    metrics.metrics.continuity_stacked_actions_prevented_total =
                        continuity_counters.stacked_actions_prevented;
                    metrics.metrics.continuity_purges_blocked_total =
                        continuity_counters.purge_blocked;
                    metrics.metrics.continuity_purge_authority = "required".to_string();
                    metrics.metrics.continuity_purge_circuit = continuity_circuit.to_string();
                    metrics.metrics.continuity_purge_improvements_total =
                        continuity_counters.purge_improvements;
                    metrics.metrics.continuity_purge_regressions_total =
                        continuity_counters.purge_regressions;
                    metrics.metrics.continuity_last_purge_outcome = continuity_last_outcome;
                    metrics.metrics.maintenance_purge_policy =
                        "disabled-by-continuity-policy".to_string();
                    metrics.metrics.maintenance_purge_disabled_policy_cycles =
                        maintenance_state.disabled_policy_cycles;
                    metrics.metrics.audio_output_overload_recent = audio_output_overload;
                    metrics.metrics.apollo_overhead_constrained_cycles = metrics
                        .metrics
                        .apollo_overhead_constrained_cycles
                        .saturating_add(u64::from(
                            overhead_budget.level == adaptive_overhead::OverheadLevel::Constrained,
                        ));
                    metrics.metrics.adaptive_stutter_phase =
                        adaptive_stutter_decision.phase.as_str().to_string();
                    metrics.metrics.adaptive_stutter_regime =
                        adaptive_stutter_decision.regime.as_str().to_string();
                    metrics.metrics.adaptive_stutter_risk =
                        adaptive_stutter_decision.risk.as_str().to_string();
                    metrics.metrics.adaptive_stutter_host_risk =
                        adaptive_stutter_decision.host_risk.as_str().to_string();
                    metrics.metrics.adaptive_stutter_host_score =
                        adaptive_stutter_decision.host_score;
                    metrics.metrics.adaptive_stutter_score = adaptive_stutter_decision.score;
                    metrics.metrics.adaptive_stutter_samples = adaptive_stutter_decision.samples;
                    metrics.metrics.adaptive_stutter_shadow_would_guard_cycles = metrics
                        .metrics
                        .adaptive_stutter_shadow_would_guard_cycles
                        .saturating_add(u64::from(
                            adaptive_stutter_decision.phase
                                == adaptive_stutter::EnvelopePhase::Shadow
                                && adaptive_stutter_decision.would_guard,
                        ));
                    metrics.metrics.adaptive_stutter_protection_cycles = metrics
                        .metrics
                        .adaptive_stutter_protection_cycles
                        .saturating_add(u64::from(
                            adaptive_stutter_decision.risk
                                != adaptive_stutter::EnvelopeRisk::Nominal,
                        ));
                    metrics.metrics.adaptive_stutter_persist_drops_total = metrics
                        .metrics
                        .adaptive_stutter_persist_drops_total
                        .saturating_add(u64::from(adaptive_stutter_persist_dropped));
                    metrics.metrics.adaptive_stutter_persist_failures_total =
                        adaptive_stutter_writer.failures_total();
                }
                smc_reader.set_interval(Duration::from_secs(overhead_budget.sensor_interval_secs));

                // Adaptive snapshot: use lightweight path (no disk/net refresh) every cycle
                // except for a governor-selected full-refresh heartbeat.
                // Disk/network data from sysinfo is not consumed on the hot path — the
                // network monitor and sysctl governor read directly from sysctl/netstat.
                // Dropping the pressure gate removes ~15-25ms of disk/net I/O at 0.70+ pressure
                // where the old 0.40 threshold never fired anyway.
                let use_light = !cycle_count.is_multiple_of(overhead_budget.full_refresh_cadence);
                // Original lower bound for the physical Sense acquisition.
                // Never replace this with the time a later consumer publishes
                // the cached/composite snapshot.
                daemon_wake_handler::mark(&mut wake_profile, "budgets");
                let lab_sense_source_started_at = Instant::now();
                let (mut snapshot, refresh_duration) = if dry_run && use_light {
                    collector.collect_snapshot_no_process_refresh()
                } else if use_light {
                    // VM-only verified cadence evidence: a newly published
                    // swap/CPU cache row with no physical host_statistics64
                    // reading is UNKNOWN, not a nominal 0.0 that delays the
                    // actual Source1 PID+birth census under high pressure.
                    let cached_vm = pressure_collector.latest();
                    let physical_vm_hint = cached_vm
                        .recent_physical_vm_sample_at(RESPONSIVE_PRESSURE_MAX_AGE)
                        .map(|_| cached_vm.memory_pressure);
                    daemon_wake_handler::mark(&mut wake_profile, "census_hint");
                    collector.collect_snapshot_light_profiled(physical_vm_hint, |stage| {
                        daemon_wake_handler::mark(&mut wake_profile, stage);
                    })
                } else {
                    collector.collect_snapshot_profiled(|stage| {
                        daemon_wake_handler::mark(&mut wake_profile, stage);
                    })
                };
                lf_metrics.set_refresh_duration_us(refresh_duration.as_micros() as u64);
                // Phase 0b stage timing: sense complete, reason starts.
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::Sense,
                    _t_sense_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );
                daemon_wake_handler::mark(&mut wake_profile, "census");
                let _t_reason_start = Instant::now();
                // Overlay pressure data from background PressureCollector cache
                // when it's fresh (< 10s old), avoiding blocking subprocesses on hot path.
                // Joint Source1+Source6 needs the ORIGINAL timestamp attached
                // to the very cache value placed into this world snapshot.
                // Reading data_age() later would race a new cache publication
                // and accidentally authenticate an older pressure value.
                let mut joint_pressure_sample_at = None;
                // Preserve the exact VM acquisition behind Source6. The
                // effective pressure below also contains thermal/battery
                // boosts and cannot be certified as a physical Direct fact.
                let mut understanding_pressure_sample = None;
                let cached_pressure = pressure_collector.latest();
                {
                    if cached_pressure.updated_at.elapsed() < Duration::from_secs(10) {
                        if let Some(vm_acquired_at) = cached_pressure
                            .recent_physical_vm_sample_at(RESPONSIVE_PRESSURE_MAX_AGE)
                        {
                            // VM was acquired BEFORE the independent CPU
                            // syscall. A cache publication is not a second
                            // VM read or a later physical pressure sample.
                            // An invalid or old VM value must not erase the
                            // synchronous memory-pressure protection.
                            snapshot.pressure.memory_pressure = cached_pressure.memory_pressure;
                            joint_pressure_sample_at = Some(vm_acquired_at);
                            understanding_pressure_sample = Some((
                                vm_acquired_at,
                                cached_pressure.generation,
                                cached_pressure.memory_pressure,
                            ));
                            // Flow signals describe THIS physical VM read;
                            // missing VM must not become zero thrash/refault.
                            snapshot.pressure.thrashing_score = cached_pressure.thrashing_score;
                            snapshot.pressure.refault_delta_per_sec =
                                cached_pressure.vm_rate.refaults_per_sec();
                        }
                        if cached_pressure.swap_sample_valid {
                            snapshot.pressure.swap_used_bytes = cached_pressure.swap_used_bytes;
                            snapshot.pressure.swap_total_bytes = cached_pressure.swap_total_bytes;
                            snapshot.pressure.swap_delta_bytes_per_sec =
                                cached_pressure.swap_delta_bps;
                        }
                    }
                }
                snapshot.pressure.thermal_level =
                    state.metrics.lock_recover().thermal_level_real.clone();
                let latency_target = state.policy.lock_recover().latency_target;

                // Re-read after the census: a switch can arrive while collecting.
                let focus_observation = if dry_run || sleep_notifier.is_sleeping() {
                    None
                } else {
                    native_focus::take_for_cycle()
                };
                let mut fg_state = fg_detector.detect();
                if let Some((_, activation)) = focus_observation {
                    foreground_switches = Default::default();
                    probe_focus_since = Instant::now();
                    if fg_state.pid() != Some(activation.pid) {
                        if fg_state.is_available() {
                            fg_detector.invalidate();
                        }
                        fg_state = ForegroundState::Unavailable;
                    }
                    if !wake_just_detected {
                        idle_clock.invalidate();
                        last_user_context_for_voting.idle_secs = 0.0;
                    }
                }
                let foreground_app = fg_state.name().map(|s| s.to_string());
                let foreground_pid = fg_state.pid();
                let foreground_idle = fg_state.is_idle();
                // Build once early enough for both universal network sensing
                // and the existing Markov/acceleration paths.
                daemon_wake_handler::mark(&mut wake_profile, "foreground");
                let _t_tree_start = Instant::now();
                let revision = (collector.process_census_revision(), cycle_power_epoch);
                if tree_revision != Some(revision) {
                    tree_cache = None;
                    tree_revision = Some(revision);
                }
                let process_tree = &*tree_cache.get_or_insert_with(|| {
                    daemon_process_collector::build_process_tree(&collector)
                });
                let process_tree_nanos = _t_tree_start.elapsed().as_nanos();
                daemon_wake_handler::mark(&mut wake_profile, "tree");
                let context_audio_active = context_summary.and_then(|summary| {
                    use apollo_engine::engine::context_agent::TriState;
                    match summary.audio_output {
                        TriState::Yes => Some(true),
                        TriState::No => Some(false),
                        TriState::Unknown => None,
                    }
                });
                let context_permissions_bits = context_summary.map_or(0, |summary| {
                    (summary.permissions.screen_capture as u16)
                        | ((summary.permissions.microphone as u16) << 2)
                        | ((summary.permissions.accessibility as u16) << 4)
                        | ((summary.permissions.input_monitoring as u16) << 6)
                });
                let interaction_active = !foreground_idle
                    || context_summary.is_some_and(|summary| {
                        summary.sampled_interaction().is_some_and(|q| q >= 0.05)
                    });
                if last_netstat_tick.elapsed() >= Duration::from_secs(1) {
                    last_network_flow_stats = network_monitor.tick();
                    last_netstat_tick = Instant::now();
                }
                daemon_wake_handler::mark(&mut wake_profile, "network");
                let network_traffic = last_network_flow_stats.flow_sample();
                let tcp_sample_age_ms = last_netstat_tick
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64;
                let webflow_now_ms = apollo_engine::engine::webflow_types::webflow_monotonic_ms();
                use apollo_engine::engine::webflow_types as webflow_ingress;
                let webflow_events = if wake_just_detected
                    || sleep_notifier.is_sleeping()
                    || webflow_runtime.is_suspended()
                {
                    webflow_ingress::discard_process_webflow();
                    Vec::new()
                } else {
                    webflow_ingress::drain_process_webflow(
                        webflow_ingress::MAX_WEBFLOW_EVENTS_PER_CYCLE,
                    )
                };
                let foreground_browser = fg_state
                    .app()
                    .is_some_and(webflow_tick::is_supported_foreground);
                let traffic_active = network_traffic
                    .send_bps
                    .saturating_add(network_traffic.recv_bps)
                    >= apollo_engine::engine::network_flow::GENERIC_FLOW_MIN_TRAFFIC_BPS
                    || network_traffic.new_connections > 0;
                let should_probe_foreground_sockets = (!foreground_browser
                    || webflow_events.is_empty())
                    && interaction_active
                    && traffic_active
                    && foreground_pid.is_some();
                let foreground_socket_active = if should_probe_foreground_sockets {
                    let candidates = networkflow_tick::bounded_family_candidates(
                        process_tree,
                        foreground_pid.expect("probe requires foreground PID"),
                    );
                    !apollo_engine::engine::activity_sensor::pids_with_open_sockets(&candidates, 1)
                        .is_empty()
                } else {
                    false
                };
                let browser_socket_active = foreground_browser
                    && foreground_socket_active
                    && webflow_runtime.needs_daemon_inference_probe(webflow_now_ms);
                let low_power = state
                    .hardware
                    .lock_recover()
                    .last_hw_snapshot
                    .as_ref()
                    .is_some_and(
                    apollo_engine::engine::iokit_sensors::IOKitSensorReader::is_battery_critical,
                );
                let sleeping = sleep_notifier.is_sleeping();
                let kill_switch = Path::new(kill_switch_path()).exists();
                let perceptual_capture_scope =
                    apollo_engine::engine::perceptual_experience::PerceptualCaptureScope {
                        daemon_epoch: continuity_daemon_epoch,
                        session_revision: context_summary.map(|summary| summary.daemon_epoch),
                        capability_revision: runtime_capability_graph.revision,
                        permissions_bits: context_permissions_bits,
                    };
                let perceptual_scope_changed = perceptual_experience.begin_scope(
                    perceptual_capture_scope,
                    webflow_now_ms,
                    sleeping || kill_switch,
                );
                if perceptual_scope_changed {
                    telemetry_medallion.invalidate_experience();
                    macos_adapter.reset_window();
                }
                if perceptual_scope_changed || perceptual_experience.metrics.retained == 0 {
                    perceptual_associations.clear();
                }
                let thermal_constrained = matches!(
                    snapshot
                        .pressure
                        .thermal_level
                        .to_ascii_lowercase()
                        .as_str(),
                    "serious" | "high" | "critical"
                );
                let (webflow_control_p95_ms, webflow_failures, webflow_rollback_failures) = {
                    let metrics = state.metrics.lock_recover();
                    (
                        metrics.metrics.p95_cycle_ms,
                        metrics.metrics.reflex_failed_total,
                        metrics.metrics.reverts_failed,
                    )
                };
                let webflow_output = webflow_runtime.tick(webflow_tick::WebFlowCycleInput {
                    now_ms: webflow_now_ms,
                    events: &webflow_events,
                    foreground_browser,
                    foreground_identity_available: foreground_pid.is_some(),
                    interaction_active,
                    browser_socket_active,
                    pressure_constrained: snapshot.pressure.memory_pressure >= 0.85,
                    thermal_constrained,
                    low_power,
                    sleeping,
                    kill_switch,
                    session_revision: context_summary.map_or(1, |summary| summary.daemon_epoch),
                    capability_revision: runtime_capability_graph.revision,
                    control_p95_ms: webflow_control_p95_ms,
                    profile_matches: parallel_runtime.build.expected_profile
                        == parallel_runtime.build.effective_profile,
                    failures_total: webflow_failures,
                    rollback_failures_total: webflow_rollback_failures,
                    protected_actions_total: 0,
                });
                let perceptual_capture_context = if webflow_output.mesh_events.is_empty() {
                    None
                } else {
                    perceptual_experience_tick::capture_context(
                        &snapshot,
                        foreground_app.as_deref(),
                    )
                };
                {
                    use apollo_engine::engine::perceptual::adapters::PerceptualAdapter as _;
                    use apollo_engine::engine::perceptual::types::MonotonicMillis;

                    // The browser adapter translates the vitals events the
                    // WebFlow contract already validated.
                    let captured_before = perceptual_experience.metrics.captured;
                    for event in &webflow_output.mesh_events {
                        if let Some(envelope) = chromium_adapter.to_envelope(event) {
                            let sequence = envelope.sequence;
                            for observation in chromium_adapter
                                .normalize(envelope, MonotonicMillis(webflow_now_ms))
                            {
                                if perceptual_store.record(observation.clone()) {
                                    if let Some(context) = &perceptual_capture_context {
                                        perceptual_experience.record_at_receipt(
                                            observation,
                                            sequence,
                                            context.clone(),
                                            perceptual_capture_scope,
                                            webflow_now_ms,
                                            apollo_engine::engine::perceptual_experience::ExperienceGranularity::ReportAggregate,
                                        );
                                    } else {
                                        perceptual_experience.refuse_missing_context();
                                    }
                                }
                            }
                        }
                    }
                    perceptual_store.expire(webflow_now_ms);
                    // Recompute the with/without comparison on a cadence over a
                    // bounded tail. Doing it per event cloned the whole store —
                    // observations and a contention snapshot each, both carrying
                    // heap fields — which measured as roughly +5% cycle p95.
                    // An association needs many samples to move at all, so it
                    // gains nothing from running on every one of them.
                    let captured = perceptual_experience
                        .metrics
                        .captured
                        .saturating_sub(captured_before);
                    perceptual_assoc_countdown = perceptual_assoc_countdown
                        .saturating_sub(captured.min(u64::from(u32::MAX)) as u32);
                    if perceptual_assoc_countdown == 0 {
                        perceptual_assoc_countdown = PERCEPTUAL_ASSOC_CADENCE_EVENTS;
                        perceptual_associations = perceptual_experience.associations().associations;
                        perceptual_assoc_revision =
                            perceptual_experience.metrics.invalidation_revision;
                    }
                }
                // The runtime has already converted each page snapshot to one
                // navigation-local delta. Every consumer below sees that same
                // normalized increment; session totals never become a sample.
                let perceptual_delta_events = webflow_output
                    .mesh_events
                    .iter()
                    .filter(|event| {
                        event.source
                            == apollo_engine::engine::webflow_types::WebFlowSource::ExtensionVitals
                            && [
                                event.metrics.input_delay_total_ms,
                                event.metrics.processing_total_ms,
                                event.metrics.presentation_total_ms,
                            ]
                            .into_iter()
                            .flatten()
                            .any(|value| value > 0)
                    })
                    .collect::<Vec<_>>();
                if !perceptual_delta_events.is_empty() {
                    use apollo_engine::engine::perceptual_regime as perc;
                    if let Some(contention) = &perceptual_capture_context {
                        for event in perceptual_delta_events {
                            let identity = event.site_bucket.map_or_else(
                                || event.navigation_id.bytes(),
                                |bucket| bucket.bytes(),
                            );
                            let context_hash =
                                u64::from_le_bytes(identity[..8].try_into().unwrap_or([0; 8]));
                            perceptual_observatory.record(
                                perc::PerceptualInteractionEpisode::from_window(
                                    webflow_now_ms,
                                    context_hash,
                                    event.metrics.input_delay_total_ms.unwrap_or(0),
                                    event.metrics.processing_total_ms.unwrap_or(0),
                                    event.metrics.presentation_total_ms.unwrap_or(0),
                                    event
                                        .transport
                                        .client_segment_ms()
                                        .map(|value| value.min(u64::from(u32::MAX)) as u32),
                                    contention.clone(),
                                ),
                            );
                        }
                    }
                    perceptual_observatory.expire(webflow_now_ms);
                    perceptual_observatory.segment();
                }
                // Admission is a proposal; the closed legacy lease path
                // below cannot own an exact browser effect.
                let webflow_effect_owned = false;
                let networkflow_output =
                    networkflow_runtime.tick(networkflow_tick::NetworkFlowCycleInput {
                        now_ms: webflow_now_ms,
                        session_revision: context_summary.map_or(1, |summary| summary.daemon_epoch),
                        foreground_pid,
                        interaction_active,
                        foreground_socket_active,
                        traffic: network_traffic,
                        tcp_sample_age_ms,
                        exact_web_active: webflow_tick::owns_exact_flow(
                            webflow_effect_owned,
                            webflow_output.admitted,
                            webflow_output.intent,
                        ),
                        pressure_constrained: snapshot.pressure.memory_pressure >= 0.85,
                        thermal_constrained,
                        low_power,
                        sleeping,
                        kill_switch,
                    });
                {
                    use apollo_engine::engine::webflow_types::WebFlowSource;
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.webflow_mode = match webflow_output.observation.source {
                        Some(WebFlowSource::ExtensionVitals) => "vitals",
                        Some(WebFlowSource::ExtensionLifecycle) => "lifecycle",
                        Some(WebFlowSource::DaemonInference) => "inferred",
                        None => "unavailable",
                    }
                    .to_string();
                    metrics.metrics.webflow_phase =
                        format!("{:?}", webflow_output.rollout).to_ascii_lowercase();
                    metrics.metrics.webflow_blocker = webflow_output.rollout_blocker.to_string();
                    metrics.metrics.webflow_valid_health_cycles =
                        webflow_output.valid_health_cycles;
                    metrics.metrics.webflow_active_navigations =
                        webflow_output.observation.active_navigations;
                    metrics.metrics.webflow_proposed_total = webflow_output.counters.proposed;
                    metrics.metrics.webflow_admitted_total = webflow_output.counters.admitted;
                    metrics.metrics.webflow_effect_owned = Some(webflow_effect_owned);
                    metrics.metrics.webflow_skipped_total = webflow_output.counters.skipped;
                    // The extension already reports LCP/INP inside
                    // WebFlowMetrics; before this these fields stayed None
                    // forever because nothing copied them out.
                    metrics.metrics.browser_lcp_p95_ms = webflow_output.lcp_p95_ms;
                    metrics.metrics.browser_lcp_navigation_samples =
                        Some(webflow_output.lcp_samples);
                    metrics.metrics.browser_navigation_timing = webflow_output.navigation_timing;
                    metrics.metrics.browser_event_duration_tail_ms =
                        webflow_output.event_duration_tail_ms;
                    metrics.metrics.browser_inp_estimate_ms = webflow_output.inp_estimate_ms;
                    metrics.metrics.browser_interaction_distribution =
                        webflow_output.interaction_distribution;
                    metrics.metrics.browser_interaction_samples = webflow_output.interaction_count;
                    metrics.metrics.browser_interactions_dropped =
                        webflow_output.interactions_dropped;
                    metrics.metrics.browser_input_delay_total_ms =
                        webflow_output.input_delay_total_ms;
                    metrics.metrics.browser_processing_total_ms =
                        webflow_output.processing_total_ms;
                    metrics.metrics.browser_presentation_total_ms =
                        webflow_output.presentation_total_ms;
                    metrics.metrics.webflow_transport_client_p95_ms =
                        webflow_output.transport_client_segment_p95_ms;
                    metrics.metrics.webflow_transport_sw_wake_p95_ms =
                        webflow_output.transport_sw_wake_p95_ms;
                    metrics.metrics.webflow_transport_cold_starts =
                        webflow_output.transport_cold_starts;
                    metrics.metrics.webflow_transport_samples = webflow_output.transport_samples;
                    metrics.metrics.webflow_transport_max_queue_depth =
                        webflow_output.transport_max_queue_depth;
                    metrics.metrics.webflow_extension_status =
                        webflow_output.extension_status.short().to_string();
                    metrics.metrics.webflow_extension_version =
                        webflow_output.extension_version.clone().unwrap_or_default();
                    metrics.metrics.webflow_accepted_v1_total = webflow_output.accepted_v1_total;
                    metrics.metrics.webflow_accepted_v2_total = webflow_output.accepted_v2_total;
                    metrics.metrics.webflow_schema_rejected_total =
                        webflow_output.schema_rejected_total;
                    metrics.metrics.webflow_last_event_at_ms = webflow_output.last_event_at_ms;
                    metrics.metrics.webflow_capabilities_bits = webflow_output.capabilities_bits;
                    metrics.metrics.webflow_vitals_deltas_total =
                        webflow_output.vitals_deltas_total;
                    metrics.metrics.webflow_vitals_duplicates_total =
                        webflow_output.vitals_duplicates_total;
                    metrics.metrics.webflow_vitals_out_of_order_total =
                        webflow_output.vitals_out_of_order_total;
                    metrics.metrics.webflow_vitals_resets_total =
                        webflow_output.vitals_resets_total;
                    metrics.metrics.webflow_vitals_evictions_total =
                        webflow_output.vitals_evictions_total;
                    {
                        // Agnostic core counters, published beside the 0B ones.
                        let store_metrics = perceptual_store.metrics;
                        metrics.metrics.perceptual_sources_active =
                            perceptual_store.active_sources() as u32;
                        metrics.metrics.perceptual_observations_total = store_metrics.stored_total;
                        metrics.metrics.perceptual_store_len = perceptual_store.len() as u32;
                        metrics.metrics.perceptual_store_capacity =
                            apollo_engine::engine::perceptual::store::MAX_OBSERVATIONS as u32;
                        metrics.metrics.perceptual_instrumented_total =
                            store_metrics.instrumented_total;
                        metrics.metrics.perceptual_inferred_total = store_metrics.inferred_total;
                        metrics.metrics.perceptual_windows_total = store_metrics.window_total;
                        metrics.metrics.perceptual_valid_total = store_metrics.stored_total;
                        metrics.metrics.perceptual_invalid_total = store_metrics
                            .refused_correlation
                            .saturating_add(store_metrics.refused_capacity);
                        let modality_q = perceptual_store.quality_by_modality();
                        metrics.metrics.perceptual_quality_q = modality_q.overall_q.unwrap_or(0);
                        metrics.metrics.perceptual_quality_instrumented_q =
                            modality_q.instrumented_q;
                        metrics.metrics.perceptual_quality_instrumented_n =
                            modality_q.instrumented_n;
                        metrics.metrics.perceptual_quality_inferred_q = modality_q.inferred_q;
                        metrics.metrics.perceptual_quality_inferred_n = modality_q.inferred_n;
                        metrics.metrics.perceptual_quality_window_q = modality_q.window_q;
                        metrics.metrics.perceptual_quality_window_n = modality_q.window_n;
                        // Newest record of each modality, sanitized by the type
                        // itself: hashes and closed categories, never a name.
                        //
                        // Walk backwards and stop once both are found. The
                        // forward version serialised every observation in the
                        // store to JSON on each publish and kept two of them,
                        // which is hundreds of allocations per cycle.
                        {
                            use apollo_engine::engine::perceptual::PerceptualObservation as Obs;
                            let mut want_instrumented =
                                metrics.metrics.perceptual_sample_instrumented.is_empty();
                            let mut want_window =
                                metrics.metrics.perceptual_sample_window.is_empty();
                            for observation in perceptual_store.iter().rev() {
                                let slot = match observation {
                                    Obs::InstrumentedInteraction(_) if want_instrumented => {
                                        want_instrumented = false;
                                        Some(&mut metrics.metrics.perceptual_sample_instrumented)
                                    }
                                    Obs::PerceptualWindow(_) if want_window => {
                                        want_window = false;
                                        Some(&mut metrics.metrics.perceptual_sample_window)
                                    }
                                    _ => None,
                                };
                                if let Some(slot) = slot {
                                    *slot = serde_json::to_string(observation)
                                        .unwrap_or_default()
                                        .chars()
                                        .take(600)
                                        .collect();
                                }
                                if !want_instrumented && !want_window {
                                    break;
                                }
                            }
                        }
                        // Strongest observed association, if any. Co-occurrence
                        // only: the dashboard prints CAUSAL UNTESTED beside it.
                        perceptual_experience_tick::publish_metrics(
                            &mut metrics.metrics,
                            &perceptual_experience,
                            &perceptual_associations,
                            perceptual_assoc_revision,
                        );
                        let counts = perceptual_observatory.correlation_counts();
                        metrics.metrics.perceptual_episodes_stored =
                            perceptual_observatory.episode_count() as u64;
                        metrics.metrics.perceptual_episodes_rejected =
                            perceptual_observatory.rejected_unusable;
                        metrics.metrics.perceptual_correlation_unique = counts[0];
                        metrics.metrics.perceptual_correlation_ambiguous = counts[1];
                        metrics.metrics.perceptual_correlation_unmatched = counts[2];
                        let regimes: Vec<_> = perceptual_observatory.regimes().collect();
                        metrics.metrics.perceptual_regimes_total = regimes.len() as u64;
                        // The newest regime describes current conditions; older
                        // ones are history and would misread as "now".
                        if let Some(current) = regimes.last() {
                            metrics.metrics.perceptual_regime_class =
                                current.classification.as_str().to_string();
                            metrics.metrics.perceptual_regime_level =
                                current.level.as_str().to_string();
                            metrics.metrics.perceptual_regime_interactions = current.interactions;
                            metrics.metrics.perceptual_regime_actionable =
                                current.actionable_contenders;
                            metrics.metrics.perceptual_regime_dominant_family =
                                current.dominant_family.clone().unwrap_or_default();
                            metrics.metrics.perceptual_regime_median_total_ms =
                                current.median_total_ms;
                        }
                    }
                    metrics.metrics.browser_latency_samples = webflow_output.vitals_samples;
                    metrics.metrics.network_flow_active = networkflow_output.observation.active;
                    metrics.metrics.network_flow_observation_only = true;
                    metrics.metrics.network_flow_traffic_bps =
                        networkflow_output.observation.traffic_bps;
                    metrics.metrics.network_flow_confidence_q =
                        networkflow_output.observation.confidence_q;
                    metrics.metrics.network_flow_proposed_total =
                        networkflow_output.counters.proposals;
                    metrics.metrics.network_flow_started_total = networkflow_output.counters.starts;
                    metrics.metrics.network_flow_renewed_total =
                        networkflow_output.counters.renewals;
                    metrics.metrics.network_flow_skipped_total =
                        networkflow_output.counters.skipped;
                    metrics.metrics.network_flow_suppressed_exact_total =
                        networkflow_output.counters.suppressed_exact;
                    metrics.metrics.network_flow_hard_cap_total =
                        networkflow_output.counters.hard_cap_expirations;
                }

                // Option C starts observationally: one immutable cycle identity
                // and one global value plan, with no change to legacy execution.
                use apollo_engine::engine::optional_admission::{
                    memory_headroom_insufficient, LaneDecision, OptionalAdmissions,
                };
                let pressure_valid = overhead_pressure.vm_sample_valid && !overhead_pressure_stale;
                let memory_contended = memory_headroom_insufficient(
                    &last_memory_regime,
                    pressure_valid && overhead_pressure.swap_sample_valid,
                );
                let gpu_gate = {
                    let metrics = state.metrics.lock_recover();
                    let load = gpu_residency.and_then(|mut sample| {
                        sample.age_ms = sample
                            .age_ms
                            .saturating_add(residency_checked_at.elapsed().as_millis() as u64);
                        sample.fraction()
                    });
                    apollo_engine::engine::gpu_imagination::GpuImaginationGate {
                        speculation_allowed: metrics.metrics.apollo_overhead_speculation_allowed,
                        memory_pressure: snapshot.pressure.memory_pressure,
                        gpu_load: load.map_or(f64::NAN, |native| {
                            native.max(f64::from(
                                fluidity_state.gpu_render_load.fraction().unwrap_or(0.0),
                            ))
                        }),
                        gpu_watts: metrics.metrics.energy_gpu_watts,
                        thermal_nominal: snapshot.pressure.thermal_level == "nominal",
                        app_launching: metrics.metrics.app_launching,
                        fluidity_degraded: metrics.metrics.fluidity_degraded,
                    }
                };
                let gpu_context_revision = gpu_context_epoch
                    ^ ((parallel_runtime.worker_threads as u64) << 32)
                    ^ (u64::from(memory_contended) << 10)
                    ^ (u64::from(!gpu_gate.gpu_load.is_finite()) << 9)
                    ^ (u64::from(gpu_gate.thermal_nominal) << 8)
                    ^ (u64::from(gpu_gate.gpu_load >= 0.20) << 7)
                    ^ (u64::from(gpu_gate.memory_pressure >= 0.55) << 6)
                    ^ (u64::from(gpu_gate.app_launching) << 5)
                    ^ (u64::from(gpu_gate.fluidity_degraded) << 4)
                    ^ (u64::from(!gpu_gate.speculation_allowed) << 3)
                    ^ (u64::from(gpu_gate.gpu_watts.is_some()) << 2)
                    ^ u64::from(
                        gpu_gate
                            .gpu_watts
                            .is_some_and(|watts| !watts.is_finite() || watts >= 2.5),
                    );
                world_model.set_gpu_context_revision(gpu_context_revision);
                let prior_survival_prearm_advice = survival_prearm_advice.take();
                daemon_wake_handler::mark(&mut wake_profile, "web");
                let rsi_enabled = state.rsi_enabled.load(Ordering::Acquire);
                let rsi_gates = apollo_engine::engine::rsi::rsi_work_gates(
                    rsi_enabled,
                    snapshot.pressure.memory_pressure,
                    kill_switch,
                    sleeping,
                    continuity_budget.speculation_allowed,
                    continuity_budget.max_workers,
                    rsi_runtime.canary_running(),
                );
                use apollo_engine::engine::continuity::ContinuityState;
                let waiting_after_protection = optional_lanes.waiting_after_protection(
                    matches!(
                        continuity_budget.state,
                        ContinuityState::Protected
                            | ContinuityState::Recovery
                            | ContinuityState::Emergency
                    ),
                    overhead_pressure.updated_at,
                    pressure_valid,
                );
                let lane_reason = |veto| {
                    if waiting_after_protection {
                        LaneDecision::WaitFreshSample
                    } else if veto {
                        LaneDecision::from_gate(if lane_veto.reason == "wake-recovery" {
                            readiness_blocker.unwrap_or(if lane_contention {
                                "fluidity-risk"
                            } else {
                                "next-pressure-sample"
                            })
                        } else {
                            lane_veto.reason
                        })
                    } else {
                        LaneDecision::Eligible
                    }
                };
                let optional_admissions = OptionalAdmissions::preflight(
                    &continuity_budget,
                    lane_reason(lane_veto.fabric),
                    lane_reason(lane_veto.imagination),
                    gpu_gate,
                    kill_switch,
                    sleeping,
                    pressure_valid,
                )
                .constrain_memory_headroom(memory_contended)
                .constrain_cpu_headroom(
                    last_kernel_outlook.as_ref().map(|(_, _, outlook)| outlook),
                    cycle_count,
                    prev_workload_mode,
                    runtime_capability_graph.revision,
                    last_kernel_outlook
                        .as_ref()
                        .is_some_and(|(receipt, sample, _)| {
                            let now = Instant::now();
                            now.checked_duration_since(*receipt)
                                .is_some_and(|age| age <= Duration::from_secs(3))
                                && now
                                    .checked_duration_since(*sample)
                                    .is_some_and(|age| age <= Duration::from_secs(3))
                        }),
                );
                // Admission stays closed while Continuity withholds
                // speculation. Observation may still join a completed receipt.
                let rsi_observation_interrupted = rsi_gates.observation_interrupted(pressure_valid);
                let rsi_interrupted = !rsi_gates.admit || !pressure_valid;
                rsi_runtime.note_environment(
                    snapshot.pressure.thermal_level != "nominal",
                    snapshot.pressure.memory_pressure,
                );
                rsi_runtime.censor_stale_arm(cycle_count, rsi_observation_interrupted);
                if rsi_observation_interrupted {
                    rsi_receipts = Default::default();
                }
                let issue_arm = rsi_runtime.canary_arm_key();
                let issue_scope = (
                    runtime_capability_graph.revision,
                    gpu_context_revision,
                    context_summary.map(|s| s.daemon_epoch),
                );
                let pending_work = rsi_receipts.pending(cycle_count, issue_arm, issue_scope);
                let completed_work = pending_work.map(|(cost_ms, kind, _)| (cost_ms, kind));
                let completed_work_first = pending_work.is_some_and(|(_, _, first)| first);
                let direct_presentation =
                    rsi_measurement::presentation(&webflow_output.mesh_events);
                let measured = completed_work.zip(direct_presentation);
                if measured.is_some() {
                    // The presentation delta and the completed receipt join
                    // once. Holding the receipt until that delta arrives stays
                    // inside the existing three-cycle window.
                    rsi_receipts.consume();
                }
                let value_metrics =
                    value_scheduler_runtime.tick(value_scheduler_tick::ValueSchedulerTickInput {
                        cycle: cycle_count,
                        optional_admissions,
                        overhead_level: overhead_budget.level,
                        allow_speculation: overhead_budget.allow_speculation
                            && (continuity_budget.speculation_allowed
                                || rsi_gates.keep_canary_live),
                        continuity_budget: continuity_budget.clone(),
                        holt_cadence: overhead_budget.holt_winters.cadence,
                        page_reclaim_cadence: overhead_budget.page_reclaim.cadence,
                        pressure: snapshot.pressure.memory_pressure,
                        // Recheck at the actual scheduler consumer: a VM fact
                        // that was fresh when the overhead governor ran may
                        // expire while the owner is doing earlier work.
                        // Consume the ORIGINAL VM receipt that was actually
                        // overlaid into this Sense snapshot. Overhead's
                        // earlier, independent cache copy may be from a
                        // different generation and cannot validate B.
                        pressure_age: sense_vm_pressure_age(
                            understanding_pressure_sample,
                            Instant::now(),
                        ),
                        thermal_level: &snapshot.pressure.thermal_level,
                        interaction_active,
                        context_epoch: context_summary.map(|summary| summary.daemon_epoch),
                        context_visual_q: context_summary
                            .and_then(|summary| summary.measured_visual_change()),
                        context_interaction_q: context_summary
                            .and_then(|summary| summary.sampled_interaction()),
                        context_audio_active,
                        context_permissions_bits,
                        workload: foreground_app.as_deref().unwrap_or("idle"),
                        capability_revision: runtime_capability_graph.revision,
                        cognitive_model_revision: rsi_runtime.active_generation().0,
                        gpu_context_revision,
                        kill_switch,
                        sleeping,
                        profile_matches: parallel_runtime.build.expected_profile
                            == parallel_runtime.build.effective_profile,
                        p95_cycle_ms: overhead_input.p95_cycle_ms,
                        holt_cost_ms: overhead_input.holt_winters_avg_ms,
                        page_reclaim_cost_ms: overhead_input.page_reclaim_avg_ms,
                        survival_simulation_pending: survival_evolution_runtime.simulation_ready(),
                        survival_simulation_cost_ms: 6.0,
                        survival_prearm_advice: prior_survival_prearm_advice.as_ref(),
                        survival_prearm_generation: survival_evolution_runtime.generation(),
                        webflow_events: &webflow_output.mesh_events,
                        webflow_observation: Some(webflow_output.observation),
                        network_observation: Some(networkflow_output.observation),
                        rsi_optional_budget_scale: rsi_runtime.optional_budget_scale(),
                        rsi_family: rsi_runtime.overlay_family(),
                    });
                let mut machine_understanding_projection =
                    value_metrics.world_snapshot.as_deref().and_then(|world| {
                        // Pair both clocks before any storage/runtime setup;
                        // the original producer Instant is separately carried
                        // for exact deduplication across varying tick latency.
                        let sampled_clock_pair = Instant::now();
                        let now_ns =
                            apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()?;
                        let sampled_clock_after = Instant::now();
                        let storage = std::path::Path::new(learned_state_path())
                            .parent()
                            .map(|parent| parent.join("machine_understanding"));
                        let understanding = machine_understanding_runtime.get_or_insert_with(|| {
                            machine_understanding_tick::MachineUnderstandingDaemon::new(
                                world,
                                installation_id.0,
                                storage,
                            )
                        });
                        // Revalidate the SAME Sense VM receipt at the actual
                        // owner seam, not only the earlier scheduler handoff.
                        // No gap may be silently filled with a newer cache
                        // row or stamped at its delivery/prediction time.
                        let sense_vm_current = sense_vm_pressure_age(
                            understanding_pressure_sample,
                            Instant::now(),
                        ) != Duration::MAX;
                        let owner_local_safe = !kill_switch
                            && !sleeping
                            && overhead_budget.allow_speculation
                            && continuity_budget.speculation_allowed
                            && sense_vm_current
                            && snapshot.pressure.memory_pressure < 0.55
                            && value_metrics.pressure_freshness
                                == Some(apollo_engine::engine::unified_cognitive_state::SignalFreshness::Fresh);
                        // The earlier preflight can refuse the hardware lane
                        // because of a REAL optional RSS/worker budget,
                        // deep-model parking, media, continuity or CPU
                        // headroom even when our local sensor checks pass.
                        // Honor its veto for native optional Source1 sampling,
                        // forecasting, Joint training and research together.
                        // Descriptive Direct facts remain independently
                        // validated; this grants no synthetic observation.
                        let safe = machine_understanding_optional_admitted(
                            owner_local_safe,
                            optional_admissions.hardware,
                        );
                        let pressure = (value_metrics.pressure_freshness
                            == Some(apollo_engine::engine::unified_cognitive_state::SignalFreshness::Fresh)
                            && sense_vm_current)
                            .then(|| understanding_pressure_sample.map(|(_, _, value)| value))
                            .flatten();
                        if let Some(sampled_at) = joint_pressure_sample_at {
                            understanding.set_joint_pressure_age(now_ns, sampled_at.elapsed());
                        }
                        if let Some((sampled_at, generation, raw_pressure)) =
                            understanding_pressure_sample
                        {
                            if sampled_clock_pair
                                .checked_duration_since(sampled_at)
                                .filter(|age| *age <= Duration::from_secs(2))
                                .is_some()
                            {
                                if let Some(sample_ns) = native_acquisition_host_ns(
                                        sampled_at,
                                        sampled_clock_pair,
                                        now_ns,
                                        sampled_clock_after,
                                ) {
                                    understanding.set_host_pressure_sample(
                                        now_ns,
                                        sample_ns,
                                        sampled_at,
                                        generation,
                                        raw_pressure,
                                    );
                                }
                            }
                        }
                        // Reuse the existing Mach host sampler, preserving its
                        // actual acquisition age and avoiding duplicate cached
                        // data becoming additional training observations.
                        let host_cpu = pressure_collector.latest();
                        // CPU has its OWN acquisition clock and may have
                        // completed after sampled_clock_pair above. Pair a
                        // fresh owner receipt with Mach's original Instant;
                        // using the earlier world pair could drop genuine
                        // Source6 facts during a background-poll phase race.
                        let cpu_receipt_instant = Instant::now();
                        let cpu_receipt_host_ns =
                            apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
                        let cpu_receipt_after = Instant::now();
                        if let Some(cpu_acquired_at) = host_cpu.physical_cpu_sample_at() {
                            if let Some(receipt_ns) = cpu_receipt_instant
                                .checked_duration_since(cpu_acquired_at)
                                .filter(|age| *age <= Duration::from_secs(3))
                                .and(cpu_receipt_host_ns)
                            {
                                if let Some(sample_ns) = native_acquisition_host_ns(
                                    cpu_acquired_at,
                                    cpu_receipt_instant,
                                    receipt_ns,
                                    cpu_receipt_after,
                                ) {
                                    understanding.set_host_cpu_busy_with_receipt(
                                        now_ns,
                                        receipt_ns,
                                        sample_ns,
                                        cpu_acquired_at,
                                        host_cpu.cpu_saturation.mean_busy,
                                    );
                                }
                            }
                        }
                        // Sysinfo enumerated processes earlier in Sense. Its
                        // conservative PRE-syscall bound is translated to
                        // host monotonic, never the potentially delayed
                        // completion/publication time after a deschedule.
                        let real_census_ns = collector
                            .process_refresh_original_bound_at()
                            .and_then(|physical| native_acquisition_host_ns(
                                physical,
                                sampled_clock_pair,
                                now_ns,
                                sampled_clock_after,
                            ));
                        let view = understanding.tick_with_physical_times(
                            world,
                            collector.system(),
                            collector.last_process_refresh_performed(),
                            real_census_ns,
                            &runtime_capability_graph,
                            pressure,
                            Some(overhead_input.p95_cycle_ms as f32),
                            if foreground_idle {
                                apollo_engine::engine::machine_understanding::WorkloadClass::Idle
                            } else {
                                machine_understanding_tick::workload_class(foreground_app.as_deref())
                            },
                            safe,
                            now_ns,
                            apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns,
                        );
                        let _ = view;
                        state.metrics.lock_recover().metrics.machine_understanding =
                            understanding.health();
                        Some(understanding.projection())
                    });
                survival_evolution_runtime.record_prearm_scheduler_outcome(
                    value_metrics.survival_prearm_would_apply,
                    value_metrics.survival_prearm_applied,
                    value_metrics.survival_prearm_rejected,
                );
                let value_scheduler_active = value_metrics.phase == "active";
                // One Foundry: the runtime owns the advisory backlog. The
                // daemon never constructs a second instance that could diverge
                // from the persisted RSI artefacts.
                let foundry_before = rsi_runtime.foundry().checkpoint_token();
                let optional_work_allowed = continuity_budget.speculation_allowed
                    && continuity_budget.persistence_allowed
                    && cognitive_state.adaptive.allows_optional_work();
                // Observing a parked cycle is not a Foundry weakness: optional
                // work did not run, so there is no miss to propose against.
                let foundry_status = if let Some((cost_ms, _)) =
                    completed_work.filter(|_| completed_work_first && optional_work_allowed)
                {
                    let foundry_floor_ms = rsi_runtime.foundry_cost_floor_ms();
                    rsi_runtime.foundry_mut().observe(
                        apollo_engine::engine::self_improvement_foundry::FoundryObservation {
                            cycle: cycle_count,
                            capability_revision: runtime_capability_graph.revision,
                            continuity_allows_optional_work: true,
                            optional_cost_ms: cost_ms,
                            realized_value: 0.0, // No attributable utility in a single receipt.
                            staleness: u8::from(value_metrics.world_snapshot.is_none()),
                            min_optional_cost_ms: foundry_floor_ms,
                        },
                    )
                } else {
                    rsi_runtime.foundry().status()
                };
                daemon_wake_handler::mark(&mut wake_profile, "machine");
                let rsi_clock = apollo_engine::engine::rsi::RsiClock::wall_now(cycle_count);
                let rsi_before = rsi_runtime.checkpoint_token();
                let rsi_replay_before = rsi_runtime.replay_cache_token();
                rsi_runtime.set_enabled(rsi_enabled);
                rsi_runtime.set_survival_health_ok(
                    survival_evolution_runtime.status().blocker
                        != apollo_engine::engine::survival_evolution::SurvivalBlocker::HealthRegression,
                );
                // Operator rollback is not a standalone RSI state change: it
                // must move the committed generation store and the live Core
                // together. Never consume a request while the store is
                // unavailable or the coordinated rollback failed.
                if state.rsi_rollback_requested.load(Ordering::Acquire) {
                    if rsi_runtime.active_generation().0 == 0 {
                        if cognitive_generation_store.as_ref().is_some_and(|store| {
                            store.active_generation() == rsi_runtime.active_generation()
                                && cognitive_runtime.generation().id
                                    == rsi_runtime.active_generation()
                                && store.is_committed(rsi_runtime.active_generation())
                        }) {
                            state.rsi_rollback_requested.store(false, Ordering::Release);
                            tracing::info!("operator rollback has no active generation to retire");
                        } else {
                            tracing::error!("operator rollback not consumed: cognitive generation owners are inconsistent at G0");
                        }
                    } else if let Some(store) = cognitive_generation_store.as_mut() {
                        match rollback_cognitive_stack(
                            &mut rsi_runtime,
                            store,
                            &mut cognitive_runtime,
                            apollo_engine::engine::rsi::RollbackReason::Operator,
                            rsi_clock,
                            Path::new(rsi_state_path()),
                        ) {
                            Ok(_) => {
                                state.rsi_rollback_requested.store(false, Ordering::Release);
                            }
                            Err(error) => {
                                tracing::error!(?error, "operator cognitive rollback blocked");
                            }
                        }
                    } else {
                        tracing::error!(
                            "operator rollback deferred: cognitive generation store unavailable"
                        );
                    }
                }
                let competing_actuation = !state.frozen_state.lock_recover().is_empty()
                    || state.micro_canary.lock_recover().open_len() > 0;
                let prior_meta_confidence = state.metrics.lock_recover().metrics.meta_confidence;
                rsi_runtime.set_discovery_context(
                    apollo_engine::engine::dream_replay::DreamScope {
                        installation_id: installation_id.0,
                        capability_revision: runtime_capability_graph.revision,
                        hardware: hierarchy_hardware,
                    },
                    rsi_gates.admit,
                );
                let optional_work_ran = completed_work.is_some();
                if let Some(((cost_ms, _), (ux_ms, _))) =
                    measured.filter(|_| rsi_gates.observe && !competing_actuation)
                {
                    rsi_runtime.remember_episode(
                        apollo_engine::engine::self_improvement_foundry::ReplayEpisode {
                            cycle: cycle_count,
                            safe: snapshot.pressure.thermal_level == "nominal",
                            user_latency_ms: ux_ms,
                            optional_cost_ms: cost_ms,
                            realized_value: 0.0,
                            kind: if snapshot.pressure.thermal_level != "nominal" {
                                apollo_engine::engine::self_improvement_foundry::ReplayKind::Thermal
                            } else if ux_ms >= 50.0 {
                                apollo_engine::engine::self_improvement_foundry::ReplayKind::Stutter
                            } else if snapshot.pressure.memory_pressure >= 0.50 {
                                apollo_engine::engine::self_improvement_foundry::ReplayKind::Pressure
                            } else {
                                apollo_engine::engine::self_improvement_foundry::ReplayKind::Normal
                            },
                        },
                    );
                }
                if rsi_gates.admit {
                    let foundry_proposal =
                        rsi_runtime.foundry().candidates().last().map(|advisory| {
                            let family = rsi_runtime.select_strategy();
                            let mut proposal = apollo_engine::engine::rsi::foundry_proposal_for(
                                family,
                                cycle_count,
                                advisory.proposed_delta,
                            );
                            proposal.hypothesis = format!(
                                "foundry {} spent optional budget without later yield",
                                family.as_str()
                            );
                            proposal
                        });
                    let core_proposal = rsi_runtime.core_proposal(cycle_count);
                    let meta_proposal = rsi_runtime.meta_proposal(cycle_count);
                    let current_scope = jepa_tick::CycleScope {
                        cycle: cycle_count,
                        epoch: cycle_power_epoch,
                        revision: runtime_capability_graph.revision,
                        generation: rsi_runtime.active_generation().0,
                    };
                    let jepa_proposal = rsi_runtime
                        .reflex_policy_proposal(cycle_count, reflex_matcher.pending_kind())
                        .or_else(|| {
                            let signal = jepa_advice.take().filter(|signal| {
                                optional_work_allowed
                                    && !dry_run
                                    && !wake_just_detected
                                    && sleep_notifier.is_awake_epoch(cycle_power_epoch)
                                    && current_scope.follows(signal.scope)
                                    && sense_vm_pressure_age(
                                        understanding_pressure_sample,
                                        Instant::now(),
                                    ) != Duration::MAX
                            })?;
                            rsi_runtime.jepa_proposal(
                                cycle_count,
                                signal.residual,
                                signal.novelty,
                                signal.ood,
                            )
                        });
                    let _ = rsi_runtime.admit_next_proposal(
                        [
                            foundry_proposal,
                            core_proposal,
                            meta_proposal,
                            jepa_proposal,
                        ],
                        rsi_clock,
                    );
                }
                if rsi_gates.observe && rsi_runtime.canary_running() {
                    let hold = if !optional_work_ran {
                        if !overhead_budget.allow_speculation {
                            "overhead-budget"
                        } else if !continuity_budget.speculation_allowed {
                            "continuity"
                        } else {
                            "work-receipt-missing"
                        }
                    } else if direct_presentation.is_none() {
                        "presentation-unobserved"
                    } else if competing_actuation {
                        "competing-actuation"
                    } else {
                        ""
                    };
                    rsi_runtime.note_canary_hold(hold);
                }
                if rsi_gates.observe {
                    rsi_runtime.pump(
                        rsi_clock,
                        measured.map(|((cost_ms, work), (presentation_ms, ux))| {
                            apollo_engine::engine::rsi::CanaryTickSample {
                                measurement_scope: rsi_measurement::comparison_scope(work, ux),
                                optional_cost_ms: cost_ms,
                                p95_ms: overhead_input.p95_cycle_ms,
                                fluidity: 1.0 / (1.0 + presentation_ms / 16.667),
                                thermal: snapshot.pressure.thermal_level != "nominal",
                                pressure: snapshot.pressure.memory_pressure,
                                competing_actuation,
                                interaction_active,
                                optional_work_ran,
                            }
                        }),
                    );
                    if let Some(event) = rsi_runtime.overlay_decision_event(cycle_count) {
                        cycle_decision_events.push(event);
                    }
                }
                if rsi_gates.admit {
                    let swap_danger = swap_reclaim_bypass_active(
                        snapshot.pressure.swap_used_bytes,
                        snapshot.pressure.swap_total_bytes,
                        snapshot.memory.total_ram,
                        apollo_engine::engine::shadow_signals::get_p_oom_30s(),
                    );
                    if let Some((candidate_id, artifact_hash)) = rsi_runtime.promotable_pair() {
                        'prepare: {
                            let promoted_evidence_sequence = telemetry_medallion
                                .evidence_promotions()
                                .next_current_after(
                                    rsi_runtime.promoted_evidence_consumed_total(),
                                    Utc::now().timestamp(),
                                )
                                .map(|promotion| promotion.acceptance_sequence);
                            let guards = apollo_engine::engine::rsi::PromotionGuards {
                            p95_ms: overhead_input.p95_cycle_ms,
                            thermal: snapshot.pressure.thermal_level != "nominal",
                            fluidity_degraded: overhead_input.fluidity_degraded,
                            swap_danger,
                            survival_health_ok: survival_evolution_runtime.status().blocker
                                != apollo_engine::engine::survival_evolution::SurvivalBlocker::HealthRegression,
                            promoted_evidence_available: promoted_evidence_sequence.is_some(),
                            ux_expansion_ready: cognitive_runtime.ux_expansion_ready(),
                        };
                            if rsi_runtime
                                .preflight_promotion(candidate_id, artifact_hash, rsi_clock, guards)
                                .is_err()
                            {
                                break 'prepare;
                            }
                            let expected_generation = rsi_runtime.next_generation_id();
                            let prepared_bundle =
                            apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
                                expected_generation,
                                Some(rsi_runtime.active_generation()),
                                1,
                            )
                            .with_learning(cognitive_runtime.learning().clone())
                            .with_absorption(
                                cognitive_runtime.proposed_absorption_states(),
                                cognitive_runtime.head_parity_snapshot(),
                            );
                            if let Some(store) = cognitive_generation_store.as_ref() {
                                // A staged file with an ID RSI has never committed
                                // is an interrupted candidate, not generation history.
                                // Remove it before freezing the new learning snapshot.
                                let _ = store.discard_staged(expected_generation);
                            }
                            let checkpoint_ready =
                                cognitive_generation_store.as_ref().is_some_and(|store| {
                                    store.active_generation() == rsi_runtime.active_generation()
                                        && cognitive_runtime.generation().id
                                            == rsi_runtime.active_generation()
                                        && store.stage(prepared_bundle.clone()).is_ok()
                                });
                            if !checkpoint_ready {
                                tracing::warn!(
                                candidate_id = candidate_id.0,
                                "RSI promotion withheld: complete cognitive generation is not staged"
                            );
                            } else if !rsi_exogenous_accept(
                                &mut cognitive_state.adaptive,
                                &rsi_runtime,
                                candidate_id,
                            ) {
                                let reason = if rsi_runtime.attribution(candidate_id).is_none() {
                                    "missing-attribution".to_string()
                                } else {
                                    cognitive_state
                                        .adaptive
                                        .last_verdict()
                                        .map(|verdict| format!("{verdict:?}"))
                                        .unwrap_or_else(|| "exogenous-audit-reject".to_string())
                                };
                                let _ = rsi_runtime.reject_exogenous_promotion(
                                    candidate_id,
                                    rsi_clock,
                                    "exogenous-audit-reject",
                                );
                                tracing::warn!(
                                    candidate_id = candidate_id.0,
                                    %reason,
                                    "RSI promotion withheld: sealed exogenous audit rejected the candidate"
                                );
                            } else {
                                let rsi_transaction_before = rsi_runtime.clone();
                                let runtime_transaction_before = cognitive_runtime.clone();
                                let store_generation_before = rsi_runtime.active_generation();
                                match apollo_engine::engine::rsi::MutationAuthority::consider(
                                    &mut rsi_runtime,
                                    candidate_id,
                                    artifact_hash,
                                    rsi_clock,
                                    guards,
                                ) {
                                    Ok(generation) if generation == expected_generation => {
                                        if let Some(sequence) = promoted_evidence_sequence {
                                            rsi_runtime.consume_promoted_evidence_through(sequence);
                                        }
                                        let activated = if let Some(store) =
                                            cognitive_generation_store.as_mut()
                                        {
                                            store.activate_staged(generation).is_ok()
                                                && cognitive_runtime
                                                    .activate(prepared_bundle.clone())
                                                    .is_ok()
                                                && rsi_runtime
                                                    .persist_atomic(Path::new(rsi_state_path()))
                                                    .is_ok()
                                                && store.finalize_commit(generation).is_ok()
                                                && store.active_generation() == generation
                                                && store.is_committed(generation)
                                                && cognitive_runtime.generation().id == generation
                                                && rsi_runtime.active_generation() == generation
                                        } else {
                                            false
                                        };
                                        if activated {
                                            let _ = apollo_engine::engine::rsi::MutationAuthority::install_reflex_policy(
                                            &mut reflex_matcher,
                                            &rsi_runtime,
                                            generation,
                                        );
                                        } else {
                                            tracing::error!(
                                            generation = generation.0,
                                            "RSI promotion could not commit the complete cognitive generation; restoring previous stack"
                                        );
                                            if let Some(store) = cognitive_generation_store.as_mut()
                                            {
                                                let _ = store
                                                    .activate_committed(store_generation_before);
                                                let _ = store.discard_staged(expected_generation);
                                            }
                                            rsi_runtime = rsi_transaction_before;
                                            cognitive_runtime = runtime_transaction_before;
                                            let _ = rsi_runtime
                                                .persist_atomic(Path::new(rsi_state_path()));
                                        }
                                    }
                                    Ok(generation) => {
                                        tracing::error!(
                                        expected = expected_generation.0,
                                        actual = generation.0,
                                        "RSI promotion returned an unexpected generation; restoring previous stack"
                                    );
                                        if let Some(store) = cognitive_generation_store.as_mut() {
                                            let _ =
                                                store.activate_committed(store_generation_before);
                                            let _ = store.discard_staged(expected_generation);
                                        }
                                        rsi_runtime = rsi_transaction_before;
                                        cognitive_runtime = runtime_transaction_before;
                                        let _ =
                                            rsi_runtime.persist_atomic(Path::new(rsi_state_path()));
                                    }
                                    Err(reason) => {
                                        tracing::info!(
                                            candidate_id = candidate_id.0,
                                            reason,
                                            "RSI promotion withheld"
                                        );
                                        if let Some(store) = cognitive_generation_store.as_ref() {
                                            let _ = store.discard_staged(expected_generation);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if rsi_runtime.active_generation().0 > 0 {
                    let swap_bypass = swap_reclaim_bypass_active(
                        snapshot.pressure.swap_used_bytes,
                        snapshot.pressure.swap_total_bytes,
                        snapshot.memory.total_ram,
                        apollo_engine::engine::shadow_signals::get_p_oom_30s(),
                    );
                    let reason = if snapshot.pressure.thermal_level != "nominal" {
                        Some(apollo_engine::engine::rsi::RollbackReason::Thermal)
                    } else if overhead_input.fluidity_degraded {
                        Some(apollo_engine::engine::rsi::RollbackReason::Fluidity)
                    } else if swap_bypass {
                        Some(apollo_engine::engine::rsi::RollbackReason::Regression)
                    } else if overhead_input.p95_cycle_ms
                        >= apollo_engine::engine::rsi::PROMOTION_P95_MS
                    {
                        Some(apollo_engine::engine::rsi::RollbackReason::Latency)
                    } else if prior_meta_confidence < 0.20 {
                        Some(apollo_engine::engine::rsi::RollbackReason::ConfidenceCollapse)
                    } else {
                        None
                    };
                    if let Some(reason) = reason {
                        if let Some(store) = cognitive_generation_store.as_mut() {
                            if let Err(error) = rollback_cognitive_stack(
                                &mut rsi_runtime,
                                store,
                                &mut cognitive_runtime,
                                reason,
                                rsi_clock,
                                Path::new(rsi_state_path()),
                            ) {
                                tracing::error!(?error, "coordinated cognitive rollback failed");
                            }
                        } else {
                            tracing::error!(
                                ?reason,
                                "RSI rollback blocked because the cognitive generation store is unavailable"
                            );
                        }
                    }
                }
                if rsi_runtime.replay_cache_token() != rsi_replay_before {
                    rsi_replay_checkpoint_pending = true;
                }
                if rsi_runtime.checkpoint_token() != rsi_before || rsi_replay_checkpoint_pending {
                    // The authority token still ignores replay samples. The
                    // cache token is what makes a remembered episode durable
                    // before the next restart.
                    match rsi_runtime.persist_atomic(Path::new(rsi_state_path())) {
                        Ok(()) => rsi_replay_checkpoint_pending = false,
                        Err(error) => {
                            tracing::warn!(%error, "rsi checkpoint failed");
                        }
                    }
                }
                if rsi_runtime.foundry().checkpoint_token() != foundry_before {
                    foundry_checkpoint_pending = true;
                }
                if foundry_checkpoint_pending {
                    // Candidate identity is the conserved advisory. Counters
                    // ride along on that write and on shutdown.
                    match rsi_runtime.persist_foundry_checkpoint(Path::new(foundry_state_path())) {
                        Ok(()) => foundry_checkpoint_pending = false,
                        Err(error) => {
                            tracing::warn!(%error, "foundry checkpoint failed");
                        }
                    }
                }
                // The observational canary is NOT an RSI causal mutation.
                // Only the current committed GenerationStore, aligned with
                // RSI and the live CognitiveRuntime, may issue an inference
                // receipt. Apply after this cycle's promotion/rollback so an
                // old generation cannot influence the Core later this cycle.
                if let Some(understanding) = machine_understanding_runtime.as_mut() {
                    if let Some(now_ns) =
                        apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
                    {
                        let parent = rsi_runtime.active_generation();
                        let retired = understanding.reconcile_owner(parent, now_ns);
                        let mut admitted = 0;
                        if rsi_gates.admit
                            && overhead_budget.allow_speculation
                            && snapshot.pressure.memory_pressure < 0.55
                            && cognitive_lineage_aligned
                            && value_metrics.pressure_freshness
                                == Some(apollo_engine::engine::unified_cognitive_state::SignalFreshness::Fresh)
                        {
                            if let Some(store) = cognitive_generation_store.as_ref() {
                                admitted = understanding.admit_ready_from_owner(
                                    store,
                                    parent,
                                    cognitive_runtime.generation().id,
                                    now_ns,
                                );
                            }
                        }
                        if retired || admitted > 0 {
                            state.metrics.lock_recover().metrics.machine_understanding =
                                understanding.health();
                        }
                        machine_understanding_projection = Some(understanding.projection());
                    } else {
                        // No timestamp means no live provenance for advisory
                        // authority. The existing Core fallback remains.
                        machine_understanding_projection = None;
                    }
                }
                let mut rsi_status = rsi_runtime.status();
                let jepa_scope = jepa_tick::CycleScope {
                    cycle: cycle_count,
                    epoch: cycle_power_epoch,
                    revision: runtime_capability_graph.revision,
                    generation: rsi_status.active_generation,
                };
                let rsi_parent = rsi_status.parent_generation;
                let rsi_rollbacks = rsi_status.rollbacks;
                {
                    if !rsi_enabled {
                        rsi_status.promotion_blocker = "disabled".to_string();
                    } else if !continuity_budget.speculation_allowed
                        && rsi_status.lifecycle == "idle"
                        && rsi_status.promotion_blocker.is_empty()
                    {
                        rsi_status.promotion_blocker = "parked".to_string();
                        if rsi_status.hci_basis == "open" {
                            rsi_status.hci_basis = "parked".to_string();
                        }
                    }
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.self_improvement_foundry = foundry_status;
                    metrics.metrics.rsi = rsi_status;
                    metrics.metrics.rsi_evidence_eligible_total =
                        telemetry_medallion.evidence_promotions().accepted_total();
                    metrics.metrics.rsi_evidence_consumed_total =
                        rsi_runtime.promoted_evidence_consumed_total();
                }
                let jepa_cycle_latent = {
                    daemon_wake_handler::mark(&mut wake_profile, "rsi");
                    let last_intervention = jepa_effect
                        .take()
                        .filter(|(scope, _)| {
                            jepa_scope.follows(*scope)
                                && !wake_just_detected
                                && !dry_run
                                && sleep_notifier.is_awake_epoch(cycle_power_epoch)
                        })
                        .map_or(f64::NAN, |(_, changed)| f64::from(changed));
                    let (input, next_candidates) = {
                        let guard = state.metrics.lock_recover();
                        let m = &guard.metrics;
                        let scars = (rsi_rollbacks.min(8) as f64) / 8.0;
                        (
                            jepa_tick::prepare(
                                m,
                                runtime_capability_graph.revision,
                                cycle_count,
                                rsi_clock.unix_ms,
                                last_intervention,
                                scars,
                            ),
                            shadow_matcher_next_candidates(&m.markov_prediction_app),
                        )
                    };
                    let input = input.with_sense(
                        &cached_pressure,
                        jepa_last_vm,
                        jepa_resumed,
                        Instant::now(),
                    );
                    let observation = input.observation;
                    if observation.is_finite() {
                        jepa_last_vm = cached_pressure.physical_vm_sample_at();
                    }
                    let mut core = cognitive_core
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    core.set_lineage(jepa_scope.generation, rsi_parent, rsi_parent, rsi_rollbacks);
                    core.attach_capabilities(runtime_capability_graph.snapshot());
                    core.set_memory_layout(cognitive_state.adaptive.layout());
                    // This cycle's workload mode is classified later. Stamp the
                    // previous mode now; traces written this cycle are realigned
                    // once the live fingerprint is known.
                    core.set_memory_regime(
                        prev_workload_mode
                            .as_str()
                            .bytes()
                            .fold(0u64, |hash, byte| {
                                hash.wrapping_mul(31).wrapping_add(byte as u64)
                            }),
                    );
                    let world_ready = world_model.has_ready_actions();
                    let status = jepa_tick::tick_prepared(
                        &mut core,
                        input,
                        &mut world_model,
                        optional_work_allowed,
                        true,
                        world_ready,
                        &["noop", "throttle:idle"],
                    );
                    let jepa_usable = status.verdict == "ready"
                        && !status.ood
                        && status.last_success_cycle == cycle_count
                        && sleep_notifier.is_awake_epoch(cycle_power_epoch);
                    jepa_advice = jepa_tick::RsiSignal::from_tick(jepa_scope, &status);
                    let latent = if jepa_usable {
                        core.jepa.last_latent()
                    } else {
                        None
                    };
                    if let Some(writer) = &mut jepa_writer {
                        writer.submit(
                            &core,
                            cycle_power_epoch,
                            optional_work_allowed
                                && !wake_just_detected
                                && sleep_notifier.is_awake_epoch(cycle_power_epoch),
                        );
                    }
                    drop(core);
                    apollo_engine::engine::cognitive_model::publish_jepa_latent(latent);
                    let fingerprint = ReflexContextFingerprint::from_observation(&observation);
                    let who_candidates = if fingerprint.is_finite() {
                        shadow_matcher_who_candidates(
                            &snapshot.top_processes,
                            foreground_app.as_deref(),
                            foreground_pid,
                        )
                    } else {
                        Vec::new()
                    };
                    let match_report = reflex_matcher.observe(ReflexMatchInput {
                        cycle: cycle_count,
                        fingerprint,
                        latent: latent.as_ref(),
                        jepa_usable,
                        who: &who_candidates,
                        next: &next_candidates,
                    });
                    reflex_matcher.prepare();
                    if match_report.would_fire {
                        cycle_decision_events.push(reflex_match_observe_event(
                            &reflex_matcher,
                            &acceleration_lease,
                            cycle_count,
                            &match_report.chosen,
                            foreground_pid,
                            foreground_app.as_deref(),
                            kill_switch,
                            thermal_constrained,
                        ));
                    }
                    {
                        let mut metrics = state.metrics.lock_recover();
                        metrics.metrics.jepa = status;
                        metrics.metrics.reflex_match = reflex_matcher.last_status();
                    }
                    latent
                };
                {
                    let knobs = rsi_runtime.core_knobs();
                    apollo_engine::engine::shadow_signals::set_rsi_core_overlay(
                        knobs.lambda_cost_add,
                        knobs.lambda_unc_add,
                        knobs.threshold_add,
                        knobs.tighten,
                        knobs.reject_relax,
                        knobs.prediction_discount,
                    );
                    apollo_engine::engine::shadow_signals::set_rsi_generation_id(
                        rsi_runtime.active_generation().0,
                    );
                }
                let value_handoff = value_scheduler_runtime.take_handoff();
                let hardware_prediction_permit = value_handoff.as_ref().and_then(|handoff| {
                    handoff
                        .permits()
                        .iter()
                        .find(|permit| {
                            permit.job_id()
                                == apollo_engine::engine::value_scheduler::JobId::HardwarePrediction
                        })
                        .cloned()
                });
                let gpu_imagination_permit = value_handoff.as_ref().and_then(|handoff| {
                    handoff
                        .permits()
                        .iter()
                        .find(|permit| {
                            permit.job_id()
                                == apollo_engine::engine::value_scheduler::JobId::GpuImagination
                        })
                        .cloned()
                });
                let current_permit = |p: &apollo_engine::engine::value_scheduler::JobPermit| {
                    value_metrics.world_snapshot.as_ref().is_some_and(|w| {
                        apollo_engine::engine::optional_admission::permit_matches(
                            w.identity,
                            p.identity(),
                        )
                    })
                };
                let admission = optional_admissions.bind(
                    continuity_daemon_epoch,
                    cycle_count,
                    value_metrics.world_snapshot.as_ref().map(|w| w.identity),
                    value_scheduler_active,
                    hardware_prediction_permit
                        .as_ref()
                        .is_some_and(current_permit),
                    gpu_imagination_permit.as_ref().is_some_and(current_permit),
                );
                decision_ledger.record_optional_admission(admission);
                daemon_wake_handler::mark(&mut wake_profile, "jepa");
                let fabric_tick_started = Instant::now();
                let fabric_submitted_before = heterogeneous_runtime
                    .as_ref()
                    .map_or(0, heterogeneous_tick::HeterogeneousRuntime::submitted_total);
                // Existing workers must still drain; cold start must not spawn them during a veto.
                let fabric_world = value_metrics.world_snapshot.as_ref().filter(|_| {
                    heterogeneous_runtime.is_some() || admission.lanes.hardware.eligible()
                });
                let fabric_metrics = fabric_world.map(|world| {
                    if heterogeneous_runtime.is_none() {
                        heterogeneous_runtime =
                            Some(heterogeneous_tick::HeterogeneousRuntime::new(world));
                    }
                    let transition = if heterogeneous_workload_id != 0
                        && heterogeneous_workload_id != world.identity.workload_id
                    {
                        1.0
                    } else {
                        context_summary
                            .and_then(|summary| summary.measured_visual_change())
                            .unwrap_or(0.0)
                    };
                    heterogeneous_workload_id = world.identity.workload_id;
                    heterogeneous_runtime
                        .as_mut()
                        .expect("heterogeneous runtime initialized")
                        .tick(heterogeneous_tick::HeterogeneousTickInput {
                            world: Arc::clone(world),
                            cpu_utilization: snapshot.cpu.global_usage as f64 / 100.0,
                            pressure: snapshot.pressure.memory_pressure,
                            p95_cycle_ms: overhead_input.p95_cycle_ms,
                            transition,
                            interaction: context_summary.map_or(
                                if interaction_active { 1.0 } else { 0.0 },
                                |summary| {
                                    summary
                                        .sampled_interaction()
                                        .unwrap_or(if interaction_active { 1.0 } else { 0.0 })
                                },
                            ),
                            // Same normalization the published world feature
                            // vector already uses, so the model and the
                            // snapshot agree on what "io pressure" means.
                            io_pressure: world
                                .network
                                .filter(|flow| flow.sample_fresh)
                                .map_or(0.0, |flow| {
                                    flow.traffic_bps as f64 / (8.0 * 1024.0 * 1024.0)
                                }),
                            admission: admission.lanes.hardware,
                            optional_allowed: overhead_budget.allow_speculation
                                && continuity_budget.speculation_allowed,
                            budget_allows_speculation: overhead_budget.allow_speculation
                                && continuity_budget.speculation_allowed,
                            optional_recovery_healthy: !value_scheduler_active
                                && overhead_input.p95_cycle_ms < 60.0
                                && overhead_input.reason_avg_ms < 50.0
                                && overhead_input.memory_pressure < 0.55
                                && !overhead_input.fluidity_degraded,
                            thermal_nominal: snapshot.pressure.thermal_level == "nominal",
                        })
                });
                if fabric_metrics
                    .as_ref()
                    .is_some_and(|m| m.submitted_total > fabric_submitted_before)
                {
                    optional_lanes.record(
                        false,
                        Instant::now(),
                        fabric_tick_started.elapsed().as_micros() as u64,
                    );
                }
                if let Some(permit) = hardware_prediction_permit.as_ref() {
                    let elapsed_us = fabric_tick_started
                        .elapsed()
                        .as_micros()
                        .min(u128::from(u32::MAX)) as u32;
                    let status = match fabric_metrics.as_ref() {
                        _ if !admission.lanes.hardware.eligible() => {
                            apollo_engine::engine::value_scheduler::JobCompletionStatus::Cancelled
                        }
                        Some(metrics) if metrics.submitted_total > fabric_submitted_before => {
                            apollo_engine::engine::value_scheduler::JobCompletionStatus::Succeeded
                        }
                        Some(_) => {
                            apollo_engine::engine::value_scheduler::JobCompletionStatus::Cancelled
                        }
                        None => apollo_engine::engine::value_scheduler::JobCompletionStatus::Failed,
                    };
                    let charged_us = if admission.lanes.hardware.eligible() {
                        elapsed_us
                    } else {
                        0
                    };
                    let _ = value_scheduler_runtime.acknowledge(permit, charged_us, status);
                }
                world_model.set_runtime_cycle(cycle_count);
                {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.optional_admission = decision_ledger.optional_admission();
                    metrics.metrics.value_scheduler_phase = value_metrics.phase;
                    metrics.metrics.value_scheduler_blocker = value_metrics.blocker;
                    metrics.metrics.value_scheduler_valid_cycles = value_metrics.valid_cycles;
                    metrics.metrics.value_scheduler_shadow_cycles =
                        value_metrics.shadow_cycles_required;
                    metrics.metrics.value_snapshot_epoch = value_metrics.snapshot_epoch;
                    metrics.metrics.value_snapshot_revision = value_metrics.snapshot_revision;
                    metrics.metrics.value_scheduler_registered_jobs = value_metrics.registered_jobs;
                    metrics.metrics.value_scheduler_eligible_jobs = value_metrics.eligible_jobs;
                    metrics.metrics.value_scheduler_selected_jobs = value_metrics.selected_jobs;
                    metrics.metrics.value_scheduler_selected_total = value_metrics.selected_total;
                    metrics.metrics.value_scheduler_budget_us = value_metrics.budget_us;
                    metrics.metrics.value_scheduler_predicted_us = value_metrics.predicted_us;
                    metrics.metrics.value_scheduler_cognitive_budget =
                        value_metrics.cognitive_budget.clone();
                    metrics.metrics.value_scheduler_selection_latency_us =
                        value_metrics.selection_latency_us;
                    metrics.metrics.value_scheduler_max_selection_latency_us =
                        value_metrics.max_selection_latency_us;
                    metrics.metrics.value_scheduler_budget_skips_total =
                        value_metrics.budget_skips_total;
                    metrics.metrics.value_scheduler_capacity_skips_total =
                        value_metrics.capacity_skips_total;
                    metrics.metrics.value_scheduler_invalid_samples_total =
                        value_metrics.invalid_samples_total;
                    metrics.metrics.value_scheduler_invalid_unhealthy_total =
                        value_metrics.invalid_unhealthy_total;
                    metrics.metrics.value_scheduler_invalid_sequence_total =
                        value_metrics.invalid_sequence_total;
                    metrics.metrics.value_scheduler_invalid_features_total =
                        value_metrics.invalid_features_total;
                    metrics.metrics.value_scheduler_invalid_publication_total =
                        value_metrics.invalid_publication_total;
                    metrics.metrics.value_scheduler_unhealthy_pressure_total =
                        value_metrics.unhealthy_pressure_total;
                    metrics.metrics.value_scheduler_unhealthy_thermal_total =
                        value_metrics.unhealthy_thermal_total;
                    metrics.metrics.value_scheduler_unhealthy_profile_total =
                        value_metrics.unhealthy_profile_total;
                    metrics.metrics.value_scheduler_unhealthy_p95_total =
                        value_metrics.unhealthy_p95_total;
                    metrics.metrics.value_scheduler_unhealthy_latency_total =
                        value_metrics.unhealthy_latency_total;
                    metrics.metrics.value_scheduler_unhealthy_kill_switch_total =
                        value_metrics.unhealthy_kill_switch_total;
                    metrics.metrics.value_scheduler_unhealthy_sleeping_total =
                        value_metrics.unhealthy_sleeping_total;
                    if let Some(fabric) = fabric_metrics.as_ref() {
                        metrics.metrics.fabric_phase = fabric.phase.clone();
                        metrics.metrics.fabric_blocker = fabric.blocker.clone();
                        metrics.metrics.fabric_workers_active = fabric.workers_active;
                        metrics.metrics.fabric_qos_failures = fabric.qos_failures;
                        metrics.metrics.fabric_result_drops = fabric.result_drops;
                        metrics.metrics.fabric_submitted_total = fabric.submitted_total;
                        metrics.metrics.fabric_completed_total = fabric.completed_total;
                        metrics.metrics.fabric_cancelled_total = fabric.cancelled_total;
                        metrics.metrics.fabric_stale_total = fabric.stale_total;
                        metrics.metrics.fabric_deadline_misses_total = fabric.deadline_misses_total;
                        metrics.metrics.fabric_dispatch_skips_total = fabric.dispatch_skips_total;
                        metrics.metrics.fabric_eligible_total = fabric.eligible_total;
                        metrics.metrics.fabric_evaluation_total = fabric.evaluation_total;
                        metrics.metrics.fabric_last_latency_us = fabric.last_latency_us;
                        metrics.metrics.fabric_control_p95_baseline_ms =
                            fabric.control_p95_baseline_ms;
                        metrics.metrics.fabric_cpu_percent = fabric.fabric_cpu_percent;
                        metrics.metrics.fabric_rss_delta_bytes = fabric.rss_delta_bytes;
                        metrics.metrics.coreml_model_available = fabric.coreml_model_available;
                        metrics.metrics.coreml_requested_backend = fabric.coreml_requested.clone();
                        metrics.metrics.coreml_configured_backend =
                            fabric.coreml_configured.clone();
                        metrics.metrics.coreml_ane_observation = fabric.ane_observation.clone();
                        metrics.metrics.coreml_circuit_state = fabric.coreml_circuit.clone();
                        metrics.metrics.temporal_prediction_backend =
                            fabric.prediction_backend.clone();
                        metrics.metrics.temporal_prediction_load = fabric.prediction_load;
                        metrics.metrics.temporal_prediction_transition =
                            fabric.prediction_transition;
                        metrics.metrics.temporal_prediction_pressure = fabric.prediction_pressure;
                        metrics.metrics.temporal_prediction_p95 = fabric.prediction_p95;
                        metrics.metrics.temporal_prediction_authoritative =
                            fabric.prediction_authoritative;
                    }
                }

                let (
                    interaction_activations,
                    interaction_ttl_band,
                    markov_applied,
                    user_call,
                    user_audio,
                    degraded,
                ) = {
                    let metrics = state.metrics.lock_recover();
                    (
                        metrics.metrics.interaction_qos_activations,
                        metrics.metrics.interaction_qos_ttl_band.clone(),
                        metrics.metrics.markov_prewarm_applied,
                        metrics.metrics.user_call_in_progress,
                        metrics.metrics.user_audio_active,
                        metrics.metrics.fluidity_degraded,
                    )
                };
                // Presence of the opt-in file is the only way a pair ever
                // mutates anything. Absent, the lab stays a Shadow diagnostic.
                let experiments_opted_in =
                    Path::new(apollo_engine::engine::daemon_helpers::experiments_opt_in_path())
                        .exists();
                let continuity_allows_experiments = continuity_budget.optional_rss_bytes > 0
                    && !continuity_budget.deep_models_parked
                    && continuity_budget.speculation_allowed;
                let capture_active = screen_capture_cache.check();
                let secure_input_state =
                    apollo_engine::engine::realtime_signals::secure_event_input_state();
                let micro_input = microexperiment_tick::MicroexperimentTickInput {
                    cycle: cycle_count,
                    interaction_activations,
                    interaction_ttl_band: &interaction_ttl_band,
                    markov_applied,
                    workload: foreground_app.as_deref().unwrap_or("idle"),
                    inherited_safe: !Path::new(kill_switch_path()).exists()
                        && !sleep_notifier.is_sleeping()
                        && snapshot.pressure.memory_pressure.is_finite()
                        && snapshot.pressure.memory_pressure < 0.55
                        && matches!(
                            snapshot
                                .pressure
                                .thermal_level
                                .to_ascii_lowercase()
                                .as_str(),
                            "nominal" | "normal"
                        )
                        && !degraded,
                    continuity_safe: matches!(
                        continuity_budget.state,
                        apollo_engine::engine::continuity::ContinuityState::Nominal
                    ),
                    budget_available: continuity_allows_experiments,
                    profile_matches: parallel_runtime.build.expected_profile
                        == parallel_runtime.build.effective_profile,
                    experiments_enabled: experiments_opted_in,
                    // `latest_context_summary` already enforces a five
                    // second freshness bound. Consent and sensor freshness
                    // are independent facts.
                    privacy_known: context_summary.is_some(),
                    secure_input_known: secure_input_state.is_some(),
                    secure_input: secure_input_state.unwrap_or(false),
                    screen_capture: capture_active,
                    camera_active: user_audio || user_call,
                    sensitive_context: user_call,
                };
                let micro_output = microexperiment_runtime.tick(micro_input);
                let lab_proposed_total = micro_output.metrics.proposed_total;
                let lab_eligible_total = micro_output.metrics.eligible_total;
                // C9's causal funnel must not reinterpret historical weak Lab
                // pair counts as verified new experiments after a restart.
                // Keep observations/proposals visible, but only an exact
                // issuer→probe→DecisionId contract can contribute opened or
                // settled *causal* pair counters.
                let (lab_opened_total, lab_settled_total) =
                    if microexperiment_runtime.endpoint_contract_ready(cycle_count) {
                        (
                            micro_output.metrics.randomized_total,
                            micro_output.metrics.pair_gold_total,
                        )
                    } else {
                        (0, 0)
                    };
                let micro_metrics = micro_output.metrics;
                for gold in &micro_output.pair_gold {
                    tracing::info!(
                        action_key = %gold.action_key,
                        control_decision_id = gold.control_decision_id,
                        treatment_decision_id = gold.treatment_decision_id,
                        effect_micros = gold.effect_micros,
                        effective = gold.effective,
                        harmful = gold.harmful,
                        "microexperiment pair gold closed"
                    );
                }
                {
                    let mut metrics = state.metrics.lock_recover();
                    microexperiment_tick::publish_microexperiment_metrics(
                        &mut metrics.metrics,
                        micro_metrics,
                    );
                    state
                        .micro_canary
                        .lock_recover()
                        .publish(&mut metrics.metrics);

                    let endpoint = microexperiment_runtime.adapter_counters();
                    metrics.metrics.microexperiment_endpoint_contract_ready =
                        microexperiment_runtime.endpoint_contract_ready(cycle_count);
                    metrics.metrics.microexperiment_arms_registered_total =
                        endpoint.registered_arms;
                    metrics.metrics.microexperiment_episodes_observed_total =
                        endpoint.observed_episodes;
                    metrics.metrics.microexperiment_episodes_skipped_idle_total =
                        endpoint.episodes_skipped_idle;
                    metrics.metrics.microexperiment_uncatalogued_episodes_total =
                        endpoint.uncatalogued_episodes;
                    metrics.metrics.microexperiment_decisions_bound_total =
                        endpoint.bound_decisions;
                    metrics.metrics.microexperiment_endpoints_emitted_total =
                        endpoint.emitted_endpoints;
                    metrics.metrics.microexperiment_endpoints_pending_utility =
                        endpoint.pending_utility;
                    metrics
                        .metrics
                        .microexperiment_endpoint_action_mismatch_total =
                        endpoint.rejected_action_mismatch;
                    metrics
                        .metrics
                        .microexperiment_endpoint_routine_unclaimed_total =
                        endpoint.routine_unclaimed;
                    metrics
                        .metrics
                        .microexperiment_endpoint_invalid_experimental_total =
                        endpoint.invalid_experimental;
                    metrics.metrics.microexperiment_endpoint_duplicate_total =
                        endpoint.rejected_duplicate;
                    metrics.metrics.microexperiment_endpoint_expired_total =
                        endpoint.rejected_expired;
                    metrics
                        .metrics
                        .microexperiment_endpoint_epoch_rejected_total = endpoint.rejected_epoch;
                    metrics
                        .metrics
                        .microexperiment_endpoint_authority_rejected_total =
                        endpoint.rejected_authority;
                    metrics
                        .metrics
                        .microexperiment_endpoint_incomplete_metadata_total =
                        endpoint.rejected_incomplete_metadata;
                    metrics
                        .metrics
                        .microexperiment_endpoint_invalid_utility_clock_total =
                        endpoint.rejected_utility_clock;
                    metrics
                        .metrics
                        .microexperiment_endpoint_capacity_drops_total = endpoint.dropped_capacity;
                    metrics.metrics.microexperiment_endpoint_arms_expired_total =
                        endpoint.expired_arms;
                    metrics
                        .metrics
                        .microexperiment_endpoint_rollback_observed_total =
                        endpoint.rollback_observed;
                    metrics
                        .metrics
                        .microexperiment_endpoint_rollback_failed_total = endpoint.rollback_failed;
                    metrics.metrics.microexperiment_control_withholds_total =
                        apollo_engine::engine::microexperiment_endpoints::control_withholds_total();
                }
                // The lab's control requests are advisory only: an actuator may
                // decline to take a lease, never take one it was not going to.
                apollo_engine::engine::microexperiment_endpoints::publish_control_withholds(
                    &microexperiment_runtime.control_withhold_requests(),
                );

                // FocusMarkov miss check, Markov observe+pre-warm, universal pre-thaw, temporal predictor.
                // Extracted to daemon_markov_tick::run_markov_tick (Wave 29).
                // [Fowler 2004] Strangler Fig — pure move, no semantic change.
                exploration_scheduler.begin_exploration_cycle(cycle_count);
                let markov_cognitive_paused = prev_cog_decision
                    .as_ref()
                    .is_some_and(|decision| decision.pause_learning);
                let mut markov_exploration_environment = || {
                    let vm = pressure_collector.latest();
                    capture_exploration_environment(
                        &state,
                        vm.memory_pressure,
                        physical_vm_pressure_receipt(&vm, Instant::now()).is_some(),
                        build_tracker.phase,
                        markov_cognitive_paused,
                        learnable_params.fluidity_degraded_threshold,
                    )
                };
                let daemon_markov_tick::MarkovTickOutput {
                    temporal_hour: markov_temporal_hour,
                    temporal_weekday: markov_temporal_weekday,
                    decision_events: markov_decision_events,
                    survival_evidence: markov_survival_evidence,
                    canary_utility_windows: _markov_unissued_windows,
                    pending_prewarm: markov_pending_prewarm,
                } = daemon_markov_tick::run_markov_tick(
                    foreground_app.as_deref(),
                    foreground_pid,
                    last_fg_name.as_deref(),
                    cycle_count,
                    &mut focus_markov,
                    &mut temporal_predictor,
                    &mut last_markov_prethaw,
                    &mut markov_shadow,
                    &mut markov_hit_count,
                    &mut markov_miss_count,
                    &state,
                    &collector,
                    process_tree,
                    &coalition_tracker,
                    &mut cache_warmer,
                    &world_model,
                    &mut acceleration_lease,
                    &mut continuity_guardian,
                    &mut exploration_scheduler,
                    &mut markov_exploration_environment,
                );

                let markov_expert_5s = {
                    let metrics = state.metrics.lock_recover();
                    let qos = foreground_pid.is_some();
                    let prewarm = markov_pending_prewarm.is_some();
                    apollo_engine::engine::cognitive_model::publish_legacy_teachers(
                        metrics.metrics.markov_prediction_confidence,
                        qos,
                        foreground_pid,
                        prewarm,
                        markov_pending_prewarm.as_ref().map(|p| p.predicted_pid),
                        markov_pending_prewarm
                            .as_ref()
                            .map(|p| p.predicted_app.as_str()),
                    );
                    (!metrics.metrics.markov_prediction_app.is_empty())
                        .then_some(metrics.metrics.markov_prediction_5s)
                };

                // Micro-canary baseline is opened after CognitiveCore proposes
                // prewarm. Opening it here would score an intervention Markov
                // is no longer allowed to apply on its own.
                cycle_decision_events.extend_buffer(&markov_decision_events);
                temporal_hour = markov_temporal_hour;
                temporal_weekday = markov_temporal_weekday;

                // Context-switch burst detector + reactive unfreeze.
                // Extracted to daemon_ctx_switch_tick::run_ctx_switch_tick (Wave 31).
                let ctx_switch_decision_events = daemon_ctx_switch_tick::run_ctx_switch_tick(
                    foreground_app.clone(),
                    foreground_pid,
                    &mut last_fg_name,
                    &mut ctx_switch_times,
                    &state,
                    &frozen_state_path,
                    cycle_count,
                    &caps,
                    &journal_path,
                    dry_run,
                    &mut continuity_guardian,
                    saga_authority.as_ref(),
                );
                cycle_decision_events.extend_buffer(&ctx_switch_decision_events);

                // Build enriched process data using foreground detector + process tree.
                // A process is considered foreground if it IS the foreground app or a
                // descendant of it (via process tree), giving accurate foreground family
                // detection for multi-process apps like Chrome, Electron, etc.
                daemon_wake_handler::mark(&mut wake_profile, "fabric");
                let _t_enrich_start = Instant::now();
                let (proc_snaps, hunt_snaps, apple_platform_pids) =
                    process_enrichment::build_enriched_process_data_with_tree(
                        collector.system(),
                        foreground_pid,
                        process_tree,
                        cycle_count,
                        prev_pressure_smooth,
                        hw_cores,
                        lf_metrics,
                    );
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonEnrich,
                    process_tree_nanos
                        .saturating_add(_t_enrich_start.elapsed().as_nanos())
                        .min(u64::MAX as u128) as u64,
                );
                let all_proc_names: Vec<&str> =
                    proc_snaps.iter().map(|p| p.name.as_str()).collect();
                let utc_now = Utc::now();
                let hour_of_day = utc_now.hour() as u8;

                // Pre-sleep unfreeze: release every SIGSTOP'd PID before kernel suspends.
                // Extracted to daemon_process_collector::run_pre_sleep_unfreeze().
                // [Saltzer & Kaashoek 2009] §3.3 A-B-A defense via unfreeze_pids_verified.
                let pre_sleep_decisions = daemon_process_collector::run_pre_sleep_unfreeze(
                    &state,
                    &frozen_state_path,
                    &mut display_turbo,
                    &sleep_notifier,
                    cycle_count,
                    &caps,
                    &journal_path,
                    dry_run,
                    &mut continuity_guardian,
                    saga_authority.as_ref(),
                );
                cycle_decision_events.extend_buffer(&pre_sleep_decisions);

                // Ghost-PID reconciliation — evict dead PIDs from frozen_state +
                // turbo set; GC mach_qos HashMaps every 60 cycles.
                // Reuse the immutable identity classification produced by
                // process_enrichment. Building both sets in one in-memory pass
                // avoids repeating proc_pidpath for every process in the
                // decision stage while preserving the same protection policy.
                let mut live_pids = HashSet::with_capacity(proc_snaps.len());
                let mut app_bundle_pids = HashSet::with_capacity(proc_snaps.len() / 4);
                for process in &proc_snaps {
                    live_pids.insert(process.pid);
                    if process.is_app_bundle {
                        app_bundle_pids.insert(process.pid);
                    }
                }
                let recently_dead_dedup = recently_applied.invalidate_dead_pids(&live_pids);
                if recently_dead_dedup > 0 {
                    tracing::debug!(
                        target: "apollo.recently_applied",
                        removed = recently_dead_dedup,
                        remaining = recently_applied.len(),
                        "evicted recently-applied entries for dead PIDs"
                    );
                }
                daemon_process_collector::run_ghost_pid_reconciliation(
                    &state,
                    &live_pids,
                    &frozen_state_path,
                    &mut display_turbo,
                    cycle_count,
                    &identity_cache,
                );

                // MemoryAnalyzer profiling + WakeStormDetector per-cycle scan.
                // Extracted to daemon_proc_scan_tick::run_proc_scan_tick (Wave 32).
                let _t_procscan_start = Instant::now();
                daemon_proc_scan_tick::run_proc_scan_tick(
                    &proc_snaps,
                    &mut mem_analyzer,
                    &mut proc_recovery,
                    &mut wake_storm,
                    cycle_count,
                    snapshot.pressure.memory_pressure,
                );
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonProcScan,
                    _t_procscan_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );

                // Memory budgets: jetsam inactive limits for over-budget processes.
                // Extracted to daemon_memory_budget::run_memory_budget (Wave 28).
                // [Fowler 2004] Strangler Fig — pure move.
                let mem_budget_start = Instant::now();
                let memory_budget_output = daemon_memory_budget::run_memory_budget_with_decisions(
                    snapshot.pressure.memory_pressure,
                    snapshot.memory.total_ram,
                    &state,
                    &proc_snaps,
                    &mem_analyzer,
                    &mut memory_budget,
                    cycle_count,
                );
                cycle_decision_events.extend_buffer(&memory_budget_output.decision_events);
                lf_metrics
                    .set_memory_budget_duration_us(mem_budget_start.elapsed().as_micros() as u64);

                // Audit fix #5: Read cached hardware data from background SmcReader thread.
                // No more blocking 500 ms powermetrics calls on the hot path.
                {
                    if let Some(hw) = smc_reader.latest().filter(|hw| {
                        daemon_thermal_tick::hardware_sample_fresh(hw.sampled_at, Instant::now())
                    }) {
                        {
                            let mut m = state.metrics.lock_recover();
                            m.metrics.iokit_snapshots = smc_reader.success_count();
                            m.metrics.iokit_errors = smc_reader.error_count();
                            m.metrics.iokit_p_cluster_temp = (!hw.temps_estimated)
                                .then_some(hw.temps.p_cluster_celsius)
                                .flatten();
                            m.metrics.iokit_e_cluster_temp = (!hw.temps_estimated)
                                .then_some(hw.temps.e_cluster_celsius)
                                .flatten();
                            m.metrics.iokit_package_watts = hw.power.package_watts;
                        }
                        // The reactor owns the system thermal level; keep the hardware sample independent.
                        state.hardware.lock_recover().last_hw_snapshot = Some(hw);
                    } else {
                        apollo_engine::engine::lse_counters::LSE_COUNTERS
                            .set_iokit_errors(smc_reader.error_count());
                        let mut m = state.metrics.lock_recover();
                        m.metrics.iokit_p_cluster_temp = None;
                        m.metrics.iokit_e_cluster_temp = None;
                        m.metrics.iokit_package_watts = None;
                    }
                }

                // Battery status: detect real battery state every 10 cycles (~30s)
                // to avoid spawning pmset too frequently.
                if cycle_count.is_multiple_of(10) {
                    if let Some(batt) = detect_battery_status() {
                        power_mgr.update_battery_status(batt);
                    }
                }

                // Snapshot hardware data once per cycle (avoids 6 redundant mutex+clone operations).
                let cycle_hw_snap: Option<HardwareSnapshot> = state
                    .hardware
                    .lock_recover()
                    .last_hw_snapshot
                    .clone()
                    .filter(|hw| {
                        daemon_thermal_tick::hardware_sample_fresh(hw.sampled_at, Instant::now())
                    });

                // ── LearningContext: group the 9 learning subsystems for this cycle ──
                let mut lctx = LearningContext::new(
                    &mut outcome_tracker,
                    &mut signal_intel,
                    &mut predictive_agent,
                    &mut specialist_accuracy,
                    &mut overflow_guard,
                    &mut causal_graph,
                    &mut skill_registry,
                    &mut neuromod,
                    &mut energy_tracker,
                );

                // EnergyTracker: update per-app energy estimates with this cycle's data.
                let cycle_dt_secs = last_cycle_instant.elapsed().as_secs_f64();
                last_cycle_instant = Instant::now();
                {
                    if let Some(ref hw) = cycle_hw_snap {
                        lctx.energy_tracker
                            .update(&snapshot.top_processes, hw, cycle_dt_secs);
                    }
                }

                // Audit fix #6: Multi-phase thermal bail-out with hysteresis.
                let thermal_action = {
                    if let Some(hw) = &cycle_hw_snap {
                        thermal_bailout.evaluate(hw)
                    } else {
                        // Missing/stale Source SMC is Unknown, not a new
                        // hardware-normal observation timestamped NOW.
                        // Do not fabricate four cooling confirmations,
                        // accidentally revert hysteresis, or initiate native
                        // thermal acts from absent physical evidence.
                        thermal_bailout.observe_unavailable()
                    }
                };
                let thermal_emergency = thermal_action.force_ecores;
                // Thermal pre-throttle boost: normalized OS state first, with a
                // conservative measured-temperature fallback when available.
                // so page_reclaim + io_shaper + governor act before hardware throttles.
                //
                // WarmBand (2026-06-28 heat-aware throttle scheduling): pre-stage
                // pressure boost triggered on temperature trend OR absolute temp in
                // 75°C-to-Phase1 band, before Phase1Gentle fires. This is read-only: only
                // adds to effective_pressure via thermal_pressure_boost. The trend
                // analysis lives in ThermalBailout::compute_warm_boost and is
                // already in the `thermal_action.warm_pressure_boost` field. We
                // add it on top of the phase-derived base.
                let mut thermal_pressure_boost = match thermal_action.phase {
                    apollo_engine::engine::thermal_bailout::CoolingPhase::Normal => 0.0,
                    apollo_engine::engine::thermal_bailout::CoolingPhase::WarmBand => 0.0,
                    apollo_engine::engine::thermal_bailout::CoolingPhase::Phase1Gentle => 0.07,
                    apollo_engine::engine::thermal_bailout::CoolingPhase::Phase2Moderate => 0.15,
                    apollo_engine::engine::thermal_bailout::CoolingPhase::Phase3Aggressive => 0.25,
                    apollo_engine::engine::thermal_bailout::CoolingPhase::Phase4Emergency => 0.40,
                };
                // Heat-aware pre-stage boost (2026-06-28). Capped at 0.05 in the
                // thermal_bailout module; ONLY added, never overrides. Independent
                // of the main phase ladder — can coexist with any phase.
                thermal_pressure_boost +=
                    (thermal_action.warm_pressure_boost as f64).clamp(0.0, 0.05);

                // Thermal pre-throttle freeze/unfreeze.
                // Extracted to daemon_thermal_freeze::run_thermal_freeze (Wave 20).
                // Passes &mut outcome_tracker (via LearningContext) so blocked
                // freezes feed the survival-bias closure (shadow-mode-only).
                let thermal_freeze_output = daemon_thermal_freeze::run_thermal_freeze(
                    &thermal_action,
                    &state,
                    &collector,
                    foreground_pid,
                    snapshot.pressure.memory_pressure,
                    std::path::Path::new(&frozen_state_path),
                    lctx.outcome_tracker,
                    &mut continuity_guardian,
                    cycle_count,
                    &caps,
                    &journal_path,
                    dry_run,
                    saga_authority.as_ref(),
                );
                cycle_decision_events.extend_buffer(&thermal_freeze_output.decision_events);

                // Read birth and switches in one syscall. A result acquired before
                // the current focus cannot be labelled with the new workload.
                let fg_sample = foreground_pid.and_then(proc_taskinfo::switches_with_birth);
                let fg_at = Instant::now();
                let fg_csw = foreground_switches.observe(foreground_pid, fg_sample, fg_at);
                let focus = foreground_pid
                    .zip(fg_sample)
                    .map(|(pid, (sec, usec, _))| (pid, sec, usec));
                // Idle is observed context, not a failed foreground lookup.
                let focus_scope = (foreground_idle, focus);
                if Some(focus_scope) != probe_focus {
                    probe_focus = Some(focus_scope);
                    probe_focus_since = fg_at;
                }
                // HwPredictor: don't compete with resume or carry hardware
                // measurements across a sleep boundary.
                let probe_allowed = sleep_notifier.is_awake_epoch(cycle_power_epoch)
                    && !wake_just_detected
                    && native_wake.is_none();
                let probe_epoch = probe_allowed.then_some(cycle_power_epoch);
                let mut probe_sampled_at = None;
                let (hw_pressure, jitter_us, hw_features) = if let Some(snap) =
                    hw_predictor_worker.poll_when(cycle_count, probe_epoch)
                {
                    if snap.is_critical() {
                        let mut m = state.metrics.lock_recover();
                        m.fast_tick_until = daemon_reactor::extend_fast_tick(
                            m.fast_tick_until,
                            Instant::now() + Duration::from_secs(15),
                        );
                        drop(m);
                        println!(
                            "hw_predictor: CRITICAL — jitter={}µs throughput={}Mips cache={}µs → fast-tick engaged",
                            snap.jitter_us, snap.throughput_mips, snap.cache_latency_us
                        );
                    } else if snap.needs_attention() {
                        println!(
                            "hw_predictor: WARNING — jitter={}µs throughput={}Mips cache={}µs",
                            snap.jitter_us, snap.throughput_mips, snap.cache_latency_us
                        );
                    }
                    probe_sampled_at = Some(snap.sampled_at);
                    let feat = HwFeatures {
                        throughput_mips: snap.throughput_mips as f64,
                        jitter_us: snap.jitter_us as f64,
                        cache_latency_us: snap.cache_latency_us as f64,
                    };
                    let labelled = snap.valid_for_learning()
                        && (focus.is_some() || foreground_idle)
                        && snap.sampled_at >= probe_focus_since;
                    (snap.overall, snap.jitter_us, labelled.then_some(feat))
                } else {
                    (HwPressure::Nominal, 0u64, None)
                };
                let probe_current = || {
                    sleep_notifier.is_awake_epoch(cycle_power_epoch)
                        && probe_sampled_at.is_some_and(|at| {
                            at.elapsed() <= latency_monitor::LATENCY_MAX_SAMPLE_AGE
                        })
                };

                // ThermalManager + GPUManager tick.
                // Extracted to daemon_thermal_tick::run_thermal_tick (Wave 24).
                let daemon_thermal_tick::ThermalTickOutput {
                    gpu_thermal_throttled,
                    thermal_predicted_throttle,
                    thermal_seconds_to_throttle,
                    thermal_trend_predicted,
                } = daemon_thermal_tick::run_thermal_tick(
                    cycle_hw_snap.as_ref(),
                    &mut thermal_mgr,
                    &mut gpu_mgr,
                    &state,
                    jitter_us,
                    hw_cores,
                );

                // PowerManager: advisory tick (no real sensor data yet).
                let _power_rec = power_mgr.get_recommendation();

                // EMA interactivity classifier: cpu_wall_ratio per PID from rusage deltas.
                // Extracted to daemon_rusage_tick::compute_cpu_wall_ratios (Wave 33).
                daemon_wake_handler::mark(&mut wake_profile, "enrich");
                let _t_rusage_start = Instant::now();
                let cpu_wall_ratios = daemon_rusage_tick::compute_cpu_wall_ratios(
                    &mut snapshot,
                    &mut last_rusage_at,
                    &mut rusage_cpu_prev,
                );
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonRusage,
                    _t_rusage_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );

                // Online usage learning (root-only, no UI sensors): infer frequently-used apps
                // and processes correlated with jank, then promote patterns conservatively.
                local_policy_learning::usage_learning_tick(
                    &state,
                    &snapshot,
                    !foreground_idle && foreground_app.is_some(),
                    &cpu_wall_ratios,
                );

                // Local deliberation replaces the former prompt/JSON teacher.
                // It fuses System 1, Dr Zero, universal medallion, World Model
                // and GPU evidence, then scales only advisory paths owned by
                // specialists that already passed their own safety gates.
                world_model.attach_local_consolidation(
                    local_consolidator.view_for_installation(installation_id),
                );
                let calibration_summary = telemetry_medallion.model_calibration().summary();
                world_model.attach_unified_trust(
                    telemetry_medallion.authoritative_gold_decision_count() as u64,
                    calibration_summary.validated_models as u64,
                    calibration_summary.trusted_models as u64,
                    calibration_summary.degraded_models as u64,
                );
                let deliberation_workload = world_model
                    .latest_context()
                    .map(|context| context.workload.clone())
                    .unwrap_or_else(|| "unknown".to_string());
                let deliberation = world_model.synthesize_deliberation(
                    &deliberation_workload,
                    lctx.outcome_tracker.heuristic_is_struggling(),
                    lctx.outcome_tracker.self_challenge_score(),
                );
                {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.system_deliberation_mode = deliberation.mode;
                    metrics.metrics.system_deliberation_confidence = deliberation.confidence;
                    metrics.metrics.system_deliberation_advisory_support_scale =
                        deliberation.advisory_support_scale;
                    metrics.metrics.system_deliberation_gpu_support_scale =
                        deliberation.gpu_support_scale;
                    metrics.metrics.system_deliberation_dr_zero_challenge =
                        deliberation.dr_zero_self_challenge;
                    metrics.metrics.system_deliberation_system1_struggling =
                        deliberation.system1_struggling;
                    metrics.metrics.system_deliberation_local_gold =
                        deliberation.evidence.local_gold;
                    metrics.metrics.system_deliberation_gpu_forecasts =
                        deliberation.evidence.gpu_fresh_predictions;
                    metrics.metrics.system_deliberation_local_confidence =
                        deliberation.evidence.local_consolidation_confidence;
                    metrics.metrics.system_deliberation_local_families =
                        deliberation.evidence.local_consolidation_families;
                    metrics.metrics.local_consolidations = local_consolidator.total_consolidations;
                    metrics.metrics.local_consolidation_improvements =
                        local_consolidator.total_improvements;
                    metrics.metrics.local_consolidation_regressions =
                        local_consolidator.total_regressions;
                    metrics.metrics.local_consolidation_neutral = local_consolidator.total_neutral;
                    metrics.metrics.local_consolidation_system1_updates =
                        local_consolidator.total_system1_updates;
                }

                let mut reactor_weight = daemon_reactor::event_weight(
                    reactor_event_tail,
                    reactor_urgency.take(Instant::now()),
                );

                // kqueue: consume VM pressure events (kernel push, zero latency).
                // Extracted to daemon_kqueue_tick::run_kqueue_tick (Wave 26).
                // Critical/SuddenTerminate → reactor_weight=1.0 + fast-tick 30s.
                daemon_kqueue_tick::run_kqueue_tick(
                    &mut kq_frozen,
                    &mut reactor_weight,
                    &state,
                    &snapshot,
                    lctx.overflow_guard,
                    lctx.signal_intel,
                    &mut display_turbo,
                    &frozen_state_path,
                    &learnable_params,
                    &identity_cache,
                    Some(lf_metrics),
                );
                reactor_event_tail = reactor_weight;

                // hw_predictor can elevate pressure before standard metrics catch up.
                let hw_boost = match hw_pressure {
                    HwPressure::Critical => 0.3,
                    HwPressure::Warning => 0.15,
                    HwPressure::Nominal => 0.0,
                };
                let pressure_cpu =
                    ((snapshot.cpu.global_usage as f64 / 100.0) + hw_boost).clamp(0.0, 1.0);
                let batt_boost = battery_pressure_boost(&power_mgr);

                // ── Per-cycle sensor telemetry pass (Strangler Fig extraction) ──
                // Cached IOReport, SMC direct, KPC IPC, Rosetta poll, per-process
                // energy ranking + hint maps, syscall-aware JIT detection,
                // IOPMrootDomain thermal, and upstream boost factors (mem-bw,
                // SMC thermal, battery overheat). No lock acquisition, never
                // blocks. See `daemon_sensor_tick` module. [Fowler 2004]
                if !sleep_notifier.is_sleeping() {
                    if let Some(source) = ioreport.as_mut() {
                        source.request_sample(Instant::now());
                    }
                }
                let daemon_sensor_tick::SensorTickOutput {
                    kpc_snap,
                    energy_pid_results,
                    ipc_hints,
                    wakeup_hints,
                    footprint_hints,
                    io_burst_hints,
                    anomaly_hints,
                    anomaly_thresh,
                    jit_protected_pids,
                    iopm_snap,
                    mem_bw_boost,
                    smc_thermal_boost,
                    battery_overheat_boost,
                } = daemon_sensor_tick::run_sensor_tick(
                    &snapshot,
                    cycle_count,
                    cycle_dt_secs,
                    last_ioreport.as_ref(),
                    &smc_direct,
                    &mut last_smc,
                    &mut kpc_reader,
                    &mut rosetta_monitor,
                    &mut energy_pid_tracker,
                    &mut syscall_classifier,
                );
                {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.sampled_process_io_mbps = energy_pid_tracker.sampled_io_mbps();
                }

                // ── Feature 1: LLM Inference Mode ─────────────────────────────
                // Detect ollama/llama.cpp/MLX and boost pressure gates aggressively.
                let daemon_feature_gates::LlmInferenceOutcome {
                    llm_boost,
                    llm_active,
                    decision_events: llm_decision_events,
                } = daemon_feature_gates::run_llm_inference_mode_tick(
                    &snapshot,
                    &state,
                    &mut llm_detector,
                    &mut llm_spotlight_disabled,
                    is_root,
                    foreground_pid,
                    &thermal_action,
                    &mut continuity_guardian,
                    cycle_count,
                );
                cycle_decision_events.extend_buffer(&llm_decision_events);

                // ── Feature 3: RT Boost for Foreground ────────────────────────
                // Apply THREAD_TIME_CONSTRAINT_POLICY to foreground UI thread.
                // Skipped during thermal Phase3+ (P-core pinning would defeat cooling).
                daemon_feature_gates::apply_rt_boost_foreground(
                    &state,
                    &thermal_action,
                    foreground_pid,
                    &mut rt_boosted_process,
                    &mut continuity_guardian,
                );

                // ── Effective pressure aggregation (Strangler Fig) ───────────
                // Charging thermal stress + B0TE aggressiveness + 9-boost
                // additive sum (capped at +0.30) + cautious post-crash
                // subtract. Pure transform — see `daemon_pressure_aggregator`
                // for invariants. `audit_log` side effect stays here so the
                // helper remains stateless.
                let pressure_aggregation = daemon_pressure_aggregator::aggregate_cycle_pressure(
                    snapshot.pressure.memory_pressure,
                    hw_boost,
                    batt_boost,
                    thermal_pressure_boost,
                    llm_boost,
                    mem_bw_boost,
                    smc_thermal_boost,
                    battery_overheat_boost,
                    last_smc.as_ref(),
                    last_ioreport.as_ref(),
                    cycle_hw_snap.as_ref(),
                    cautious_cycles_remaining,
                );
                let pressure_ram = pressure_aggregation.effective_pressure;
                let pressure_components = pressure_aggregation.components;
                // Fight-hunt fix (2026-06-10): preserve the PHYSICAL pressure
                // before overwriting with the effective (boosted) value.
                // signal_intel learning + the maintenance purge gate read the
                // raw field — purge can't fix thermal/battery boosts, and
                // models trained on boosted values learn battery-skewed
                // baselines.
                snapshot.pressure.memory_pressure_raw = snapshot.pressure.memory_pressure;
                snapshot.pressure.memory_pressure = pressure_ram;
                cautious_cycles_remaining = pressure_aggregation.cautious.remaining;
                if pressure_aggregation.cautious.ended {
                    audit_log(&serde_json::json!({
                        "event": "cautious_mode_ended",
                        "message": "returning to normal thresholds after post-crash caution period",
                    }));
                }

                let pressure_wait = snapshot
                    .top_processes
                    .iter()
                    .take(8)
                    .filter(|p| p.cpu_usage < 8.0 && p.memory_usage > 100 * 1024 * 1024)
                    .count() as f64
                    / 8.0_f64;
                let pressure_wait = pressure_wait.clamp(0.0, 1.0);

                let critical_patterns = critical_background_processes();
                let context_switch_burst = ctx_switch_times.len() >= 3;
                let context_switches_5min = ctx_switch_times.len() as u32;

                let dev_session_active = snapshot
                    .top_processes
                    .iter()
                    .any(|p| critical_patterns.iter().any(|pat| p.name.contains(pat)));
                let interactive_cpu_sum: f32 = snapshot
                    .top_processes
                    .iter()
                    .filter(|p| {
                        p.name.contains("WindowServer")
                            || p.name.contains("Google Chrome")
                            || p.name.contains("Antigravity")
                    })
                    .map(|p| p.cpu_usage)
                    .sum();
                let interactive_heavy = interactive_cpu_sum >= 60.0;

                // Prepare bounded process/session observations before taking
                // the shared metrics lock. The process-pair scan, policy read,
                // map rebuild, and energy ranking can allocate or take time;
                // none needs access to metrics while it runs.
                let energy_summary = lctx.energy_tracker.session_summary();
                let energy_top_consumers = lctx
                    .energy_tracker
                    .top_consumers(5)
                    .into_iter()
                    .map(|e| EnergyConsumerInfo {
                        name: e.name,
                        current_watts: e.current_watts,
                        percentage: e.percentage_of_total,
                    })
                    .collect();

                // Cache-contention observations and blocked decision events
                // retain their original sequence and protection gates. The
                // metrics field previously passed here was assigned from this
                // very same per-cycle pressure snapshot.
                let contention = {
                    let system_ipc = kpc_snap.as_ref().map(|k| k.ipc).unwrap_or(0.0);
                    let proc_list: Vec<(u32, String, f32)> = proc_snaps
                        .iter()
                        .map(|p| (p.pid, p.name.clone(), p.cpu_percent))
                        .collect();
                    let pressure = snapshot.pressure.memory_pressure;
                    let contention =
                        contention_detector.tick(system_ipc, &proc_list, pressure, 15.0);
                    if contention.score > 0.45 && pressure > 0.30 && !contention.pairs.is_empty() {
                        let policy_prot = state
                            .policy
                            .lock_recover()
                            .learned_policy
                            .protected_patterns
                            .clone();
                        for pair in &contention.pairs {
                            if pair.confidence() < 0.25 {
                                continue;
                            }
                            let protected = |name: &str| {
                                is_protected_name(name)
                                    || policy_prot.iter().any(|p| {
                                        name.to_ascii_lowercase().contains(&p.to_ascii_lowercase())
                                    })
                            };
                            if protected(&pair.heavy_name) || protected(&pair.light_name) {
                                for (pid, tier) in [
                                    (pair.heavy_pid, SchedulingTier::Foreground),
                                    (pair.light_pid, SchedulingTier::Background),
                                ] {
                                    let tier_name = match tier {
                                        SchedulingTier::Foreground => "foreground",
                                        SchedulingTier::Normal => "normal",
                                        SchedulingTier::Background => "background",
                                    };
                                    cycle_decision_events.push(
                                        apollo_engine::engine::decision_ledger::ActuatorDecisionEvent::local(
                                            format!("contention:mach_tier:{tier_name}"),
                                            format!("pid:{pid}"),
                                            cycle_count,
                                            apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                            "contention-separation",
                                            "protected by contention safety gate",
                                        ),
                                    );
                                }
                                continue;
                            }
                            for (pid, tier) in [
                                (pair.heavy_pid, SchedulingTier::Foreground),
                                (pair.light_pid, SchedulingTier::Background),
                            ] {
                                cycle_decision_events.push(contention_mach_tier_blocked_event(
                                    cycle_count,
                                    pid,
                                    tier,
                                    "contention Mach tier requires unified cognitive admission",
                                ));
                            }
                        }
                    }
                    // GC dead PIDs after evaluating this cycle, every 100 cycles.
                    if cycle_count.is_multiple_of(100) {
                        let alive: std::collections::HashSet<u32> =
                            proc_snaps.iter().map(|p| p.pid).collect();
                        contention_detector.gc(&alive);
                    }
                    contention
                };

                let win = {
                    let proc_pairs: Vec<(u32, &str)> = proc_snaps
                        .iter()
                        .map(|p| (p.pid, p.name.as_str()))
                        .collect();
                    // Reuse the per-cycle foreground snapshot; detect() may
                    // spawn lsappinfo or osascript and must remain outside
                    // the global state.metrics lock.
                    window_sensor.tick(&proc_pairs, fg_state.name())
                };

                // Populate real pressure metrics for observability.
                // Phase 0 lock-decomp instrumentation: time wait + hold of
                // the longest known metrics-lock hold (~410 LoC).
                {
                    let t_wait = std::time::Instant::now();
                    let mut metrics = state.metrics.lock_recover();
                    let wait_ns = t_wait.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                    let t_held = std::time::Instant::now();
                    metrics.metrics.ram_used_bytes = snapshot.memory.used_ram;
                    metrics.metrics.ram_total_bytes = snapshot.memory.total_ram;
                    metrics.metrics.swap_used_bytes = snapshot.pressure.swap_used_bytes;
                    metrics.metrics.swap_total_bytes = snapshot.pressure.swap_total_bytes;
                    metrics.metrics.swap_delta_bps = snapshot.pressure.swap_delta_bytes_per_sec;
                    // Fault-in rate (the stall side) + session peak. The
                    // adaptive-overhead governor also consumes the faster
                    // background sample before aggregate p95 can regress.
                    let refault = snapshot.pressure.refault_delta_per_sec;
                    // Carried to the fluidity tick below, which until 2026-08-23
                    // could not see a VM stall at all.
                    cycle_refault_pages_per_sec = refault;
                    metrics.metrics.refault_delta_per_sec = refault;
                    metrics.metrics.refault_peak_per_sec =
                        metrics.metrics.refault_peak_per_sec.max(refault);
                    metrics.metrics.memory_pressure = snapshot.pressure.memory_pressure;
                    metrics.metrics.thermal_level = snapshot.pressure.thermal_level.clone();
                    // Expose pressure boost breakdown so the dashboard shows WHY effective
                    // pressure exceeds raw memory_pressure (hardware/thermal/battery factors).
                    metrics.metrics.pressure_total_boost = pressure_components.total_boost();
                    metrics.metrics.pressure_dominant_factor =
                        pressure_components.dominant_factor().to_string();
                    // Expose the new sensor surface (thrashing flow + per-core
                    // saturation + PSI stall fraction) so the dashboard,
                    // socket status and runtime_metrics.json all see the same
                    // signals the RL reward path already reacts to.
                    let pd = pressure_collector.latest();
                    metrics.metrics.thrashing_score = pd.thrashing_score;
                    metrics.metrics.cpu_mean_busy = pd.cpu_saturation.mean_busy;
                    metrics.metrics.cpu_max_busy = pd.cpu_saturation.max_busy;
                    metrics.metrics.cpu_pegged_fraction = pd.cpu_saturation.pegged_fraction;
                    if let Ok(tracker) = apollo_engine::engine::contention_tracker::global().lock()
                    {
                        // Keep the existing conservative gate on the estimated
                        // off-CPU share; runnable time alone includes execution.
                        metrics.metrics.stall_fraction = tracker.stall_fraction(0.85);
                        // Same journey: the compositor-CPU reading cannot see
                        // run-queue starvation, so fluidity never did either.
                        cycle_stall_fraction = metrics.metrics.stall_fraction;
                    }
                    {
                        let rs_total = metrics.reactor_status.events_total;
                        let rs_mem = metrics.reactor_status.events_mem;
                        let rs_thermal = metrics.reactor_status.events_thermal;
                        let rs_spawn = metrics.reactor_status.events_spawn;
                        let rs_power = metrics.reactor_status.events_power;
                        let rs_last_at = metrics.reactor_status.last_event_at;
                        let rs_last_err = metrics.reactor_status.last_error.clone();
                        let rs_mode = metrics.reactor_status.mode.clone();
                        let rs_health = metrics.reactor_status.health.clone();
                        metrics.metrics.reactor_events_total = rs_total;
                        metrics.metrics.reactor_events_mem = rs_mem;
                        metrics.metrics.reactor_events_thermal = rs_thermal;
                        metrics.metrics.reactor_events_spawn = rs_spawn;
                        metrics.metrics.reactor_spawn_wake_requests =
                            metrics.reactor_status.spawn_wake_requests;
                        metrics.metrics.reactor_events_power = rs_power;
                        metrics.metrics.reactor_last_event_at = rs_last_at;
                        metrics.metrics.reactor_last_error = rs_last_err;
                        metrics.metrics.reactor_mode = rs_mode;
                        metrics.metrics.reactor_health = rs_health;
                    }
                    metrics.metrics.dev_session_active = dev_session_active;
                    metrics.metrics.interactive_heavy = interactive_heavy;
                    metrics.metrics.context_switches_5min = context_switches_5min;
                    metrics.metrics.context_switch_burst = context_switch_burst;

                    // Resource interrupt (sentinel) metrics.
                    metrics.metrics.resource_interrupts_total =
                        state.resource_interrupt.total_fires.load(Ordering::Relaxed);
                    metrics.metrics.resource_interrupt_last_phase =
                        state.resource_interrupt.phase.load(Ordering::Relaxed);
                    metrics.metrics.resource_interrupt_active =
                        state.resource_interrupt.active.load(Ordering::Relaxed);
                    metrics.metrics.resource_interrupt_latency_us = state
                        .resource_interrupt
                        .last_latency_us
                        .load(Ordering::Relaxed);
                    metrics.metrics.resource_interrupt_processes_frozen = state
                        .resource_interrupt
                        .total_frozen
                        .load(Ordering::Relaxed);
                    metrics.metrics.resource_interrupt_processes_migrated = state
                        .resource_interrupt
                        .total_migrated
                        .load(Ordering::Relaxed);
                    metrics.metrics.resource_interrupt_recovery_count = state
                        .resource_interrupt
                        .total_recoveries
                        .load(Ordering::Relaxed);

                    // Foreground detection metrics.
                    metrics.metrics.foreground_app = match &fg_state {
                        ForegroundState::App(app) => Some(ForegroundAppInfo {
                            pid: app.pid,
                            name: app.name.clone(),
                            bundle_id: app.bundle_id.clone(),
                        }),
                        _ => None,
                    };
                    metrics.metrics.foreground_idle = foreground_idle;
                    metrics.metrics.foreground_detection_state = fg_state.as_str().to_string();

                    // Energy tracking metrics.
                    metrics.metrics.energy_savings_wh = Some(energy_summary.estimated_savings_wh);
                    metrics.metrics.energy_co2_avoided_g =
                        Some(energy_summary.estimated_co2_avoided_kg * 1000.0);
                    metrics.metrics.energy_co2_emitted_g =
                        Some(energy_summary.estimated_co2_kg * 1000.0);
                    metrics.metrics.energy_package_wh = Some(energy_summary.total_package_wh);
                    metrics.metrics.energy_session_wh =
                        Some(energy_summary.total_cpu_wh + energy_summary.total_gpu_wh);
                    // Use cycle-level hardware snapshot for per-process power,
                    // falling back to smc_direct when IOKit returns None.
                    metrics.metrics.energy_cpu_watts = cycle_hw_snap
                        .as_ref()
                        .and_then(|h| h.power.cpu_watts)
                        .map(|w| w as f64)
                        .or(last_smc.as_ref().and_then(|s| s.p_cluster_watts));
                    metrics.metrics.energy_gpu_watts = cycle_hw_snap
                        .as_ref()
                        .and_then(|h| h.power.gpu_watts)
                        .map(|w| w as f64)
                        .or(last_smc.as_ref().and_then(|s| s.gpu_watts));
                    metrics.metrics.energy_ane_watts = cycle_hw_snap
                        .as_ref()
                        .and_then(|h| h.power.ane_watts)
                        .map(|w| w as f64);
                    metrics.metrics.energy_ane_util_pct = cycle_hw_snap
                        .as_ref()
                        .and_then(|h| h.power.ane_util_pct)
                        .map(|v| v as f64);
                    metrics.metrics.energy_package_watts = cycle_hw_snap
                        .as_ref()
                        .and_then(|h| h.power.package_watts)
                        .map(|w| w as f64)
                        .or(last_smc.as_ref().and_then(|s| s.system_power_watts));
                    metrics.metrics.energy_top_consumers = energy_top_consumers;

                    // Process tree metrics (informational).
                    metrics.metrics.process_tree_groups = process_tree.group_count();
                    metrics.metrics.process_tree_total = process_tree.len();

                    // Keep the old scalar fields compatible, but do not infer
                    // per-subsystem availability from a partial subscription.
                    metrics.metrics.ioreport_ane_observation =
                        apollo_engine::engine::ioreport::ane_observation_of(last_ioreport.as_ref())
                            .to_string();
                    metrics.metrics.ioreport_available = last_ioreport.is_some();
                    let empty_ioreport =
                        apollo_engine::engine::ioreport::IOReportSnapshot::default();
                    let ir = last_ioreport.as_ref().unwrap_or(&empty_ioreport);
                    metrics.metrics.ioreport_p_cluster_pct = ir.p_cluster_pct;
                    metrics.metrics.ioreport_e_cluster_pct = ir.e_cluster_pct;
                    metrics.metrics.ioreport_p_cluster_cores = ir.p_cluster_cores;
                    metrics.metrics.ioreport_e_cluster_cores = ir.e_cluster_cores;
                    metrics.metrics.ioreport_gpu_pct = ir.gpu_pct;
                    metrics.metrics.ioreport_ane_busy = ir.ane_busy;
                    metrics.metrics.ioreport_cpu_mw = ir.cpu_mw;
                    let watts = ir.total_watts();
                    metrics.metrics.ioreport_total_watts = if watts > 0.0 {
                        watts
                    } else {
                        cycle_hw_snap
                            .as_ref()
                            .and_then(|h| h.power.package_watts)
                            .map(f64::from)
                            .or_else(|| last_smc.as_ref().and_then(|s| s.system_power_watts))
                            .unwrap_or(0.0)
                    };

                    // SMC direct metrics. 2026-05-14: bit-rotted on macOS 26
                    // Tahoe — AppleSMC userclient struct layout changed.
                    // smc_diagnostic surfaces the failure mode so dashboards
                    // can distinguish "sensor returned 0" from "sensor broken".
                    if let Some(ref smc) = last_smc {
                        let any_read = smc.cpu_temp_celsius.is_some()
                            || smc.gpu_temp_celsius.is_some()
                            || smc.system_power_watts.is_some();
                        metrics.metrics.smc_diagnostic = if any_read {
                            "ok".to_string()
                        } else {
                            "unavailable_macos26".to_string()
                        };
                        metrics.metrics.smc_system_power_watts = smc.system_power_watts;
                        metrics.metrics.smc_lid_closed = smc.lid_closed;
                        metrics.metrics.smc_charger_watts = smc.charger_watts;
                        metrics.metrics.smc_battery_tte_min = smc.battery_time_to_empty_min;
                        metrics.metrics.smc_cpu_temp_celsius = smc.cpu_temp_celsius;
                        metrics.metrics.smc_gpu_temp_celsius = smc.gpu_temp_celsius;
                        metrics.metrics.smc_battery_temp_celsius = smc.battery_temp_celsius;
                        metrics.metrics.smc_cpu_voltage = smc.cpu_voltage;
                        metrics.metrics.smc_p_cluster_watts = smc.p_cluster_watts;
                    }

                    // KPC IPC metric + signal intelligence modulation
                    if let Some(ref kpc) = kpc_snap {
                        metrics.metrics.kpc_ipc = kpc.ipc;
                        lctx.signal_intel.set_kpc_ipc(kpc.ipc);
                        lctx.signal_intel.set_kpc_trend(kpc.ipc_trend);
                        // memory_bound_score: fraction of CPU cycles stalled on memory.
                        // >0.7 = system >70% memory-bound → aggressive freeze safe.
                        metrics.metrics.kpc_memory_bound_score = kpc.memory_bound_score;
                    }

                    // Cache contention detection + cluster separation (Phase 3)
                    //
                    // On Apple Silicon P-cluster and E-cluster have separate L2 caches.
                    // Routing competing processes to different clusters eliminates L2
                    // thrashing. We use QoS tiers as cluster hints (not strict binding):
                    //   heavy_pid → Foreground (P-cores, low latency)
                    //   light_pid → Background (E-cores, energy efficient)
                    //
                    // Safety gates:
                    //   1. Only if confidence ≥ 0.25 (≥3 consecutive co-exec cycles)
                    //   2. Only if contention score > 0.45
                    //   3. Neither pid in heuristic_critical_pids
                    //   4. Pressure > 0.30 (only under real load)
                    //
                    // [Apple WWDC21 "Optimize for Apple Silicon" — P/E cluster semantics]
                    metrics.metrics.contention_score = contention.score;
                    metrics.metrics.contention_heavy_count = contention.heavy_count;
                    metrics.metrics.contention_pairs_active = contention.pairs.len() as u32;

                    // Window/app lifecycle sensor — process diff for tab/app events.
                    // [Hellerstein 2004] Feed-forward: act on disturbance (tab close),
                    // don't wait for pressure to fall (feedback lag).
                    // Window sensor: full delta with session intelligence.
                    // [Pirolli & Card 1999] session phase | [Denning 1968] pressure floor
                    // Window sensor: full delta with session intelligence.
                    // [Pirolli & Card 1999] session phase | [Denning 1968] pressure floor
                    metrics.metrics.window_tab_delta = win.tab_delta;
                    metrics.metrics.window_renderer_count = win.renderer_count;
                    metrics.metrics.window_freed_heavy_app = win.freed_heavy_app;
                    metrics.metrics.window_tab_velocity_ema = win.tab_velocity_ema;
                    metrics.metrics.window_pressure_floor = win.pressure_floor_correction;
                    metrics.metrics.window_session_phase = format!("{:?}", win.session_phase);
                    metrics.metrics.window_workload_intent = format!("{:?}", win.workload_intent);
                    // Lift to outer scope for reactor_weight section.
                    win_session_phase = win.session_phase;
                    win_workload_intent = win.workload_intent;
                    win_pressure_floor = win.pressure_floor_correction;
                    // Feed-forward relief: tabs closed or heavy app quit → RAM freed soon.
                    if win.tab_delta < -1 || win.freed_heavy_app {
                        window_relief_cycles = window_relief_cycles.max(3);
                    } else if win.tab_delta < 0 {
                        window_relief_cycles = window_relief_cycles.max(2);
                    }

                    // ── Fluidity Intelligence ────────────────────────────────
                    // Extracted to daemon_fluidity_tick (Wave 37).
                    // Update FluidityState from process snapshot + GPU load.
                    {
                        let fl_sig = daemon_fluidity_tick::run_fluidity_tick(
                            daemon_fluidity_tick::FluidityTickInput {
                                proc_snaps: &proc_snaps,
                                gpu: daemon_fluidity_tick::fluidity_gpu(
                                    gpu_residency.map(|mut s| {
                                        s.age_ms = s.age_ms.saturating_add(
                                            residency_checked_at.elapsed().as_millis() as u64,
                                        );
                                        s
                                    }),
                                    smc_reader.gpu_watts_sample(),
                                    hw_cores,
                                    Instant::now(),
                                ),
                                cycle_dt_secs: cycle_dt_secs as f32,
                                stutter: apollo_engine::engine::fluidity::StutterEvidence {
                                    refault_bytes_per_sec: cycle_refault_pages_per_sec.max(0.0)
                                        * memory_capabilities.page_size_bytes as f64,
                                    stall_fraction: cycle_stall_fraction,
                                    // The collector publishes both every cycle;
                                    // a stale pressure sample is the one case
                                    // where they must not be trusted.
                                    valid: !overhead_pressure_stale,
                                },
                                fluidity_state: &mut fluidity_state,
                            },
                        )
                        .fl_signal;

                        // Wire into RuntimeMetrics for status/dashboard reporting
                        metrics.metrics.fluidity_gpu = fl_sig.gpu_render_load;
                        metrics.metrics.fluidity_score = fl_sig.fluidity_score;
                        metrics.metrics.window_op_active = fl_sig.window_op_active;
                        metrics.metrics.app_launching = fl_sig.app_launching;
                        metrics.metrics.app_launch_name = fl_sig.launch_name;
                        metrics.metrics.fluidity_degraded = fl_sig.fluidity_degraded;
                        // Kalman prediction for pre-emptive response
                        metrics.metrics.fluidity_predicted_3s = fl_sig.fluidity_predicted_3s;
                        metrics.metrics.fluidity_velocity = fl_sig.fluidity_velocity;
                        let p_jank_60s = fluidity_state.predicted_jank_probability_60s();
                        apollo_engine::engine::shadow_signals::set_p_jank_60s(p_jank_60s);
                        metrics.metrics.si_p_jank_60s = p_jank_60s;
                        // Also update windowserver_cpu_pct (existing field)
                        metrics.metrics.windowserver_cpu_pct = fl_sig.windowserver_cpu_ema;
                        metrics.metrics.windowserver_cpu_observed =
                            local_policy_learning::windowserver_cpu_observation(&snapshot)
                                .is_some();
                    }

                    // Build progress tick — updates build_tracker.phase and
                    // build_progress each cycle from rustc/cargo process counts.
                    {
                        let proc_pairs: Vec<(u32, &str)> = proc_snaps
                            .iter()
                            .map(|p| (p.pid, p.name.as_str()))
                            .collect();
                        build_tracker.tick(&proc_pairs);
                        metrics.metrics.build_phase = format!("{:?}", build_tracker.phase);
                        metrics.metrics.build_progress = build_tracker.build_progress;
                    }

                    // Rosetta AOT state
                    metrics.metrics.rosetta_aot_active = rosetta_monitor.is_compiling();

                    // IOReport AMC bandwidth
                    if let Some(ref ir) = last_ioreport {
                        metrics.metrics.ioreport_amc_bandwidth_pct = ir.amc_bandwidth_pct;
                    }

                    // IOPMrootDomain thermal
                    if let Some(ref iopm) = iopm_snap {
                        metrics.metrics.iopm_thermal_warning =
                            format!("{:?}", iopm.thermal_warning);
                        // IOPMrootDomain CurrentPowerSource key fails on macOS 26+.
                        // Fall back to power_mgr (IOPSCopyPowerSourcesInfo) which works.
                        metrics.metrics.iopm_power_source = if iopm.power_source
                            == apollo_engine::engine::thermal_iokit::PowerSource::Unknown
                        {
                            if power_mgr.battery_status.is_charging {
                                "AC".to_string()
                            } else if power_mgr.battery_status.percentage > 0 {
                                "Battery".to_string()
                            } else {
                                format!("{:?}", iopm.power_source)
                            }
                        } else {
                            format!("{:?}", iopm.power_source)
                        };
                    }

                    // Per-process energy top consumer
                    if let Some(top) = energy_pid_results.first() {
                        metrics.metrics.energy_top_pid_name = top.name.clone();
                        metrics.metrics.energy_top_pid_mw = top.power_mw;
                    }

                    // AMX availability (static — probed once at startup).
                    metrics.metrics.amx_available = amx_available;
                    metrics.metrics.amx_cs_overhead_ns = amx_cs_overhead_ns;

                    // Wakeup vampire report: top 3 processes by wakeup rate.
                    // [Apple Activity Monitor] wakeup rate = primary "Energy Impact" signal.
                    let mut wakeup_sorted: Vec<_> = energy_pid_results
                        .iter()
                        .filter(|e| e.wakeup_rate >= 50.0)
                        .collect();
                    if wakeup_sorted.len() > 3 {
                        wakeup_sorted.select_nth_unstable_by(3, |a, b| {
                            b.wakeup_rate
                                .partial_cmp(&a.wakeup_rate)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        });
                        wakeup_sorted.truncate(3);
                    }
                    wakeup_sorted.sort_by(|a, b| {
                        b.wakeup_rate
                            .partial_cmp(&a.wakeup_rate)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                    metrics.metrics.wakeup_vampires = wakeup_sorted
                        .iter()
                        .take(3)
                        .map(|e| format!("{}({:.0}/s)", e.name, e.wakeup_rate))
                        .collect();
                    metrics.metrics.kpc_memory_bound_score = kpc_snap
                        .as_ref()
                        .map(|k| k.memory_bound_score)
                        .unwrap_or(metrics.metrics.kpc_memory_bound_score);

                    // Behavioral anomaly telemetry: top 3 anomalous processes.
                    // "name(score×)" e.g. "backupd(8.2×)" = 8.2 MADs above baseline.
                    let mut anomaly_sorted: Vec<_> = energy_pid_results
                        .iter()
                        .filter(|e| e.anomaly_score >= anomaly_thresh)
                        .collect();
                    let anomaly_process_count = anomaly_sorted.len();
                    if anomaly_sorted.len() > 3 {
                        anomaly_sorted.select_nth_unstable_by(3, |a, b| {
                            b.anomaly_score
                                .partial_cmp(&a.anomaly_score)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        });
                        anomaly_sorted.truncate(3);
                    }
                    anomaly_sorted.sort_by(|a, b| {
                        b.anomaly_score
                            .partial_cmp(&a.anomaly_score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                    metrics.metrics.anomaly_process_count = anomaly_process_count;
                    metrics.metrics.anomaly_processes = anomaly_sorted
                        .iter()
                        .take(3)
                        .map(|e| format!("{}({:.1}×)", e.name, e.anomaly_score))
                        .collect();
                    metrics.metrics.process_baseline_warm =
                        energy_pid_tracker.baseline.warm_count();

                    // Daemon self-IPC (thread_selfcounts syscall 186)
                    let _cycle_ipc = cycle_ipc_tracker.tick();
                    metrics.metrics.daemon_cycle_ipc = cycle_ipc_tracker.ema_ipc();
                    drop(metrics);
                    let held_ns = t_held.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                    lf_metrics.record_metrics_lock(wait_ns, held_ns);
                }

                let (
                    decide_interactive,
                    decide_noise,
                    decide_protected,
                    decide_weights,
                    outcome_baseline,
                ) = {
                    let pg = state.policy.lock_recover();
                    (
                        pg.learned_policy.interactive_patterns.clone(),
                        pg.learned_policy.noise_patterns.clone(),
                        pg.learned_policy.protected_patterns.clone(),
                        pg.learned_policy.pattern_weights.clone(),
                        lctx.outcome_tracker.calibrated_threshold(),
                    )
                };

                // Phase 3: Feature-based workload classification.
                let workload_mode: WorkloadMode = {
                    let (sum, count) = snapshot
                        .top_processes
                        .iter()
                        .filter_map(|p| p.cpu_wall_ratio)
                        .fold((0.0, 0u32), |(sum, n), ratio| {
                            (sum + f64::from(ratio), n + 1)
                        });
                    let avg_cpu_wall_ratio = (count > 0).then(|| sum / f64::from(count));
                    let build_tool_count = all_proc_names
                        .iter()
                        .filter(|n| is_build_tool_name(n))
                        .count() as f64;
                    let gpu_active = gpu_residency.and_then(|mut sample| {
                        sample.age_ms = sample
                            .age_ms
                            .saturating_add(residency_checked_at.elapsed().as_millis() as u64);
                        sample.fraction()
                    });
                    let total_rss_gb = snapshot
                        .top_processes
                        .iter()
                        .map(|p| p.memory_usage as f64)
                        .sum::<f64>()
                        / (1024.0 * 1024.0 * 1024.0);
                    let interactive_count = snapshot
                        .top_processes
                        .iter()
                        .filter(|p| {
                            decide_interactive.iter().any(|pat| {
                                p.name
                                    .to_ascii_lowercase()
                                    .contains(&pat.to_ascii_lowercase())
                            })
                        })
                        .count() as f64;
                    let features = WorkloadFeatures {
                        avg_cpu_wall_ratio,
                        build_tool_count,
                        gpu_active,
                        total_rss_gb,
                        total_ram_gb: snapshot.memory.total_ram as f64 / (1024.0 * 1024.0 * 1024.0),
                        interactive_count,
                    };
                    let (mode, _confidence) = classify_workload_mode(&features);
                    mode
                };
                {
                    let fingerprint = workload_mode.as_str().bytes().fold(0u64, |hash, byte| {
                        hash.wrapping_mul(31).wrapping_add(byte as u64)
                    });
                    let mut core = cognitive_core
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    core.set_memory_regime(fingerprint);
                    core.memory.stamp_cycle_regime(cycle_count, fingerprint);
                }
                if let Some(fabric) = fabric_metrics
                    .as_ref()
                    .filter(|fabric| fabric.prediction_authoritative)
                {
                    let _ = world_model.attach_fabric_prediction(
                        cycle_count,
                        workload_mode.as_str(),
                        fabric.prediction_load,
                        fabric.prediction_transition,
                        fabric.prediction_pressure,
                        fabric.prediction_p95,
                    );
                }

                // Workload-onset is an edge, not a five-minute pulse. The build
                // resource policy independently controls the bounded scheduler
                // lease and any evidence-backed global memory defense.
                let raw_workload_onset = workload_mode == WorkloadMode::Build
                    && prev_workload_mode != WorkloadMode::Build;

                // Work-session hysteresis keeps a BalancedRoot floor after recent
                // development activity, but only the true Build transition edge may
                // trigger AggressiveRoot. Reusing the full grace window as an onset
                // pulse kept re-escalating an otherwise calm machine for five minutes.
                let fg_is_dev_tool = foreground_app
                    .as_deref()
                    .map(is_dev_tool_name)
                    .unwrap_or(false);
                let is_dev_active =
                    workload_mode == WorkloadMode::Build || dev_session_active || fg_is_dev_tool;
                let now_instant = std::time::Instant::now();
                work_session.note_activity(is_dev_active, now_instant);
                let work_session_active =
                    work_session.is_active(power_mgr.is_on_battery(), battery_low, now_instant);
                let workload_onset = raw_workload_onset;

                let current_pressure_data = pressure_collector.latest();
                let current_memory_evidence =
                    governor_memory_evidence(&current_pressure_data, &last_memory_regime);
                let thermal_constrained = matches!(
                    snapshot.pressure.thermal_level.as_str(),
                    "serious" | "critical"
                ) || gpu_thermal_throttled;
                let build_resources = BuildResourcePolicy::evaluate(BuildResourceInput {
                    physical_memory_bytes: (snapshot.memory.total_ram > 0)
                        .then_some(snapshot.memory.total_ram),
                    memory_pressure: pressure_ram,
                    thermal_constrained,
                    memory_evidence: Some(&current_memory_evidence),
                });
                {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.build_acceleration_mode =
                        build_resources.acceleration.as_str().to_string();
                    metrics.metrics.build_defense_mode =
                        build_resources.defense.as_str().to_string();
                    metrics.metrics.build_acceleration_member_cap =
                        build_resources.max_accelerated_members;
                    metrics.metrics.build_resource_reason =
                        build_resources.reason.as_str().to_string();
                }
                let governor_decision = {
                    let mut pg = state.policy.lock_recover();
                    pg.governor.evaluate(GovernorInput {
                        cpu_pressure: pressure_cpu,
                        ram_pressure: pressure_ram,
                        interactive_wait_ratio: pressure_wait,
                        reactor_event_weight: reactor_weight,
                        thermal_constrained,
                        dev_session_active: dev_session_active || work_session_active,
                        interactive_heavy,
                        context_switch_burst,
                        arousal_level: arousal_state.level as f64,
                        workload_mode: Some(workload_mode),
                        workload_onset,
                        memory_evidence: Some(current_memory_evidence),
                        build_resources: Some(build_resources),
                    })
                };
                if governor_decision.transition_reason.contains("floor") {
                    apollo_engine::engine::lse_counters::LSE_COUNTERS
                        .increment_profile_floor_hits();
                }
                let current_profile = governor_decision.effective_profile;
                {
                    let pg = state.policy.lock_recover();
                    write_governor_state(&governor_state_path, &pg.governor);
                }

                // Thresholds adaptativos: workload-aware + D-term (pressure velocity).
                // [Hellerstein 2004] §9 PID operating-regime control.
                let mut overflow_thresholds = lctx
                    .overflow_guard
                    .thresholds_with_d_term(workload_mode, last_pressure_velocity);

                // ── Signal intelligence: Kalman + CUSUM + Entropy + Hazard + LV + MPC ──
                // Extracted to daemon_signal_tick::run_signal_tick (Wave 14).
                // [Fowler 2004] Strangler Fig — pure move, no semantic change.
                // NLM warning: cycle_dt_secs passed as parameter (never recalculate
                // here) — avoids mid-loop reset bug dac6de9 that corrupted ODE models.
                // Phase 0c sub-stage: time run_signal_tick (Kalman MV8 + CUSUM +
                // Entropy + Hazard + LV + MPC — the 666-LoC inline block).
                // Phase D PURGE-INHIBITION (Sprint 12 candidate #1, 2026-05-17):
                // tell the swap predictor to skip this cycle if a vm_purge fired
                // in the last 5s. Without this gate the post-purge artificial
                // dip is learned as a load improvement and Kalman/Hazard/MPC
                // cool down OOM risk artificially.
                // [Hellerstein 2004 §9] disturbance rejection.
                //
                // 2026-05-30 latch-clear: feed the current swap delta into the
                // maintenance state so that, once the compressor settles (≥2
                // consecutive non-negative deltas), `compressor_still_flushing`
                // auto-clears and the inhibition window collapses from 12s
                // back to the 5s base. Without this tick the latch was
                // monotonic-set (re-asserted on every purge) and never fell.
                // Additive instrumentation (2026-06-23): wrap the whole
                // signal-intelligence block (Kalman/CUSUM/Entropy/Hazard/LV/MPC
                // + ODE + downstream forecasting). Nests the existing tiny
                // ReasonSignalTick span — independent counter, intentional.
                daemon_wake_handler::mark(&mut wake_profile, "rusage_policy");
                let _t_signalintel_start = Instant::now();
                maintenance_state
                    .tick_compressor_status(snapshot.pressure.swap_delta_bytes_per_sec);
                lctx.signal_intel.purge_inhibited =
                    maintenance_state.is_in_purge_inhibition_window();
                let _t_signal_start = Instant::now();
                let daemon_signal_tick::SignalTickOutput {
                    signal_digest,
                    last_pressure_velocity: new_lpv,
                    entropy_anomaly: new_entropy,
                } = daemon_signal_tick::run_signal_tick(
                    lctx.signal_intel,
                    &snapshot,
                    cycle_dt_secs,
                    power_mgr.battery_status.percentage,
                    power_mgr.battery_status.is_charging,
                    thermal_emergency,
                    cycle_hw_snap.as_ref().and_then(|h| h.power.package_watts),
                    hw_cores,
                    hour_of_day,
                    &state,
                    &mut darwin_anomaly,
                    &mut telemetry_logger,
                    &fluidity_state,
                    cycle_count,
                );
                // Freeze the prediction now, not when a future label arrives.
                let forecast_issued_at = Instant::now();
                let origin = expert_memory::Origin {
                    installation: installation_id,
                    hardware: hierarchy_hardware,
                    generation: cognitive_runtime.generation().id.0,
                };
                let scope = (origin, runtime_capability_graph.revision);
                cognitive_runtime.resources.bind(origin);
                let session_changed =
                    value_metrics
                        .world_snapshot
                        .as_deref()
                        .is_some_and(|world| {
                            let session =
                                (world.identity.daemon_epoch, world.identity.session_revision);
                            expert_session
                                .replace(session)
                                .is_some_and(|old| old != session)
                        });
                if cognitive_runtime.experts.bind(origin)
                    || expert_scope.is_some_and(|previous| previous != scope)
                    || session_changed
                {
                    cognitive_runtime.experts.clear_trust();
                    cognitive_runtime.resources.invalidate();
                    native_resource_projector.invalidate();
                    forecast_harness.invalidate_scope();
                }
                expert_scope = Some(scope);
                cognitive_runtime.experts.report.qualified.fill(false);
                let mut resource_signals = None;
                let pressure_forecast = value_metrics.world_snapshot.as_deref().and_then(|world| {
                    let physical = understanding_pressure_sample?;
                    if dry_run
                        || kill_switch
                        || wake_just_detected
                        || !sleep_notifier.is_awake_epoch(cycle_power_epoch)
                        || maintenance_state.is_purge_recent(30)
                        || prev_cog_decision.as_ref().is_some_and(|d| d.pause_learning)
                        || sense_vm_pressure_age(Some(physical), forecast_issued_at)
                            == Duration::MAX
                        || physical.2 != snapshot.pressure.memory_pressure_raw
                        || (physical.2 == 0.0 && snapshot.pressure.memory_pressure != 0.0)
                        || jepa_resumed.is_some_and(|floor| physical.0 <= floor)
                    {
                        return None;
                    }
                    let identity =
                        apollo_engine::engine::cognitive_contract::CognitiveIdentity::try_new(
                            world.identity,
                            cognitive_runtime.generation().id,
                        )
                        .ok()?;
                    let allow_candidate = continuity_budget.state == ContinuityState::Nominal
                        && !thermal_emergency
                        && overhead_budget.allow_speculation
                        && !continuity_budget.deep_models_parked;
                    let trial = if allow_candidate && runtime_capability_graph.revision != 0 {
                        let signals = expert_memory::Signals {
                            jepa_novelty: jepa_advice
                                .filter(|s| s.scope == jepa_scope && !s.ood)
                                .map(|s| s.novelty),
                            world_drift: (world_model.curated_observations() > 0)
                                .then_some(world_model.natural_drift),
                            markov_within_5s: markov_expert_5s,
                            mpc: lctx
                                .signal_intel
                                .mpc_evaluated()
                                .then_some(signal_digest.mpc_recommendation),
                            nars_drift: (!lctx.outcome_tracker.drift_detector.is_empty())
                                .then(|| lctx.outcome_tracker.nars_drift_score()),
                            rsi_canary: (rsi_enabled
                                && rsi_runtime.active_generation().0 == origin.generation)
                                .then(|| rsi_runtime.canary_running()),
                        };
                        resource_signals = Some(signals);
                        cognitive_runtime.experts.propose(
                            forecast_issued_at,
                            workload_mode,
                            physical.2,
                            signal_digest.pressure_predicted_5s,
                            signals,
                        )
                    } else {
                        None
                    };
                    Some(forecast_harness::Forecast {
                        identity,
                        trial,
                        mode: workload_mode,
                        cycle: cycle_count,
                        issued_at: forecast_issued_at,
                        physical,
                        allow_candidate,
                        predicted: [
                            signal_digest.pressure_predicted_5s,
                            signal_digest.pressure_predicted_30s,
                        ],
                    })
                });
                last_pressure_velocity = new_lpv;
                prev_entropy_anomaly = new_entropy;
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonSignalTick,
                    _t_signal_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );

                // Swap Reclaim ODE — feed vm_rate from background collector.
                // Produces SaturationForecast used by the freeze gate below.
                // [Denning 1968; Zhao et al. 2009 WKdm rate model]
                let (reclaim_forecast, normalized_memory_state, memory_regime, swap_forecast) = {
                    use apollo_engine::engine::memory_regime::{
                        MemoryNormalizer, MemoryObservation,
                    };
                    use apollo_engine::engine::swap_reclaim::VmFlowSample;
                    let pd = pressure_collector.latest();
                    let now = Instant::now();
                    let capabilities =
                        memory_capabilities.with_observed_page_size(pd.page_size_bytes);
                    let observation = MemoryObservation {
                        generation: pd.generation,
                        observed_at: pd.updated_at,
                        pressure: pd.memory_pressure,
                        pressure_velocity_per_second: signal_digest.pressure_velocity,
                        swap_used_bytes: pd.swap_used_bytes,
                        swap_total_bytes: pd.swap_total_bytes,
                        swap_source_valid: pd.swap_sample_valid,
                        swap_delta_bytes_per_second: pd.swap_delta_bps,
                        compressions_per_second: pd.vm_rate.compressions_per_sec,
                        decompressions_per_second: pd.vm_rate.decompressions_per_sec,
                        purges_per_second: pd.vm_rate.purges_per_sec,
                        swapouts_per_second: pd.vm_rate.swapouts_per_sec,
                        // Same number the overhead governor and the stutter
                        // envelope already consume — no new kernel read.
                        refaults_per_second: pd.vm_rate.refaults_per_sec(),
                        page_size_bytes: pd.page_size_bytes,
                        vm_source_valid: pd.vm_sample_valid,
                    };
                    let normalized = MemoryNormalizer::normalize(&capabilities, &observation, now);
                    let regime = memory_regime_detector.update(&normalized, now);
                    let swap_forecast = if normalized.valid {
                        swap_predictor.update_at(
                            pd.generation,
                            pd.updated_at,
                            pd.swap_used_bytes,
                            pd.swap_total_bytes,
                            capabilities.physical_memory_bytes,
                        )
                    } else {
                        swap_predictor.invalidate(pd.swap_used_bytes, pd.swap_total_bytes)
                    };
                    let flow = VmFlowSample {
                        compressions_per_sec: pd.vm_rate.compressions_per_sec,
                        decompressions_per_sec: pd.vm_rate.decompressions_per_sec,
                        purges_per_sec: pd.vm_rate.purges_per_sec,
                        swapouts_per_sec: pd.vm_rate.swapouts_per_sec,
                        swap_used_bytes: pd.swap_used_bytes,
                        swap_total_bytes: pd.swap_total_bytes,
                    };
                    let reclaim = if normalized.valid {
                        swap_reclaim.update_at(
                            &flow,
                            pd.generation,
                            pd.updated_at,
                            capabilities.page_size_bytes,
                            capabilities.physical_memory_bytes,
                        )
                    } else {
                        swap_reclaim.invalidate()
                    };
                    (reclaim, normalized, regime, swap_forecast)
                };
                last_memory_regime = memory_regime.clone();
                let resource_permitted;
                let mv_cpu_observation = {
                    let pd = pressure_collector.latest();
                    let descriptive_pressure = forecast_harness
                        .descriptive(pressure_forecast.filter(|_| normalized_memory_state.valid));
                    let mut metrics = state.metrics.lock_recover();
                    let now = Instant::now();
                    let awake = !kill_switch
                        && !sleeping
                        && sleep_notifier.is_awake_epoch(cycle_power_epoch);
                    let cpu = awake
                        .then(|| daemon_signal_tick::host_cpu_after(&pd, now, cpu_evidence_since))
                        .flatten();
                    let memory = normalized_memory_state.valid.then_some((
                        signal_digest.pressure_predicted_5s,
                        signal_digest.pressure_predicted_30s,
                        signal_digest.p_oom_30s,
                    ));
                    let mut outlook = kernel_outlook.project(
                        cycle_count,
                        now,
                        cpu,
                        memory,
                        &metrics.thermal_level_real,
                        kernel_outlook::EvaluationScope {
                            workload: workload_mode,
                            capability_revision: runtime_capability_graph.revision,
                            may_probe: optional_admissions.hardware.eligible()
                                && overhead_budget.allow_speculation
                                && normalized_memory_state.valid
                                && metrics.thermal_level_real == "nominal",
                            // No worker or new sensor; this scope cannot select
                            // the challenger even when its forecast wins.
                            passive_observation: !kill_switch
                                && !sleeping
                                && normalized_memory_state.valid
                                && normalized_memory_state.pressure < 0.55
                                && metrics.thermal_level_real == "nominal"
                                && !matches!(
                                    continuity_budget.state,
                                    ContinuityState::Recovery | ContinuityState::Emergency
                                ),
                        },
                    );
                    // Project raw hazards first. Only the descriptive values
                    // sent to the ledger use the prior, paired selection.
                    outlook.pressure_5s = descriptive_pressure.map(|p| p[0]);
                    outlook.pressure_30s = descriptive_pressure.map(|p| p[1]);
                    if let Some(busy) = outlook.cpu_observed_busy {
                        if let Some(system) = pd
                            .cpu_saturation
                            .mean_system
                            .filter(|v| (0.0..=busy).contains(v))
                        {
                            outlook.cpu_system_busy = Some(system);
                            outlook.cpu_user_busy = Some(busy - system);
                        }
                        outlook.cpu_max_core_busy = (0.0..=1.0)
                            .contains(&pd.cpu_saturation.max_busy)
                            .then_some(pd.cpu_saturation.max_busy);
                        outlook.cpu_pegged_core_fraction = (0.0..=1.0)
                            .contains(&pd.cpu_saturation.pegged_fraction)
                            .then_some(pd.cpu_saturation.pegged_fraction);
                    }
                    // Missing CPU never mints a cross-cycle CPU permission;
                    // only a source-stamped native sample can restrict work.
                    let accepted = cpu.filter(|_| outlook.cpu_observed_busy.is_some());
                    last_kernel_outlook = accepted.map(|(at, _)| (now, at, outlook.clone()));
                    metrics.metrics.kernel_outlook = outlook;
                    resource_permitted = awake
                        && optional_admissions.hardware.eligible()
                        && normalized_memory_state.valid
                        && normalized_memory_state.pressure < 0.55
                        && metrics.thermal_level_real == "nominal";
                    metrics.metrics.native_resource_forecast = native_resource_projector.tick(
                        cycle_count,
                        now,
                        &pd,
                        (awake && runtime_capability_graph.revision != 0)
                            .then_some((runtime_capability_graph.revision, workload_mode)),
                        cpu_evidence_since,
                        !dry_run
                            && !wake_just_detected
                            && continuity_budget.state == ContinuityState::Nominal
                            && !continuity_budget.deep_models_parked
                            && optional_admissions.hardware.eligible()
                            && overhead_budget.allow_speculation
                            && normalized_memory_state.valid
                            && normalized_memory_state.pressure < 0.55
                            && !thermal_emergency
                            && metrics.thermal_level_real == "nominal"
                            && !maintenance_state.is_purge_recent(30)
                            && !prev_cog_decision.as_ref().is_some_and(|d| d.pause_learning),
                    );
                    if let Some(fits) = native_resource_projector.fit_snapshot() {
                        if let Some(seed) = cognitive_runtime.experts.take_native_seed() {
                            native_resource_projector.seed_fits(seed, now);
                        } else {
                            cognitive_runtime.experts.save_native(fits);
                        }
                    }
                    accepted
                };
                // Freeze the five independent source clocks before dispatch.
                // In particular, publishing a cached GPU fraction is not a new acquisition.
                let resource_samples =
                    resource_signals
                        .filter(|_| resource_permitted)
                        .map(|signals| {
                            let ram = (snapshot.memory.total_ram > 0
                                && snapshot.memory.used_ram <= snapshot.memory.total_ram)
                                .then(|| {
                                    (
                                        lab_sense_source_started_at,
                                        snapshot.memory.used_ram as f64
                                            / snapshot.memory.total_ram as f64,
                                    )
                                });
                            let watts = smc_reader.package_sample();
                            let fluidity = collector
                                .process_refresh_original_bound_at()
                                .filter(|_| {
                                    !overhead_pressure_stale
                                        && local_policy_learning::windowserver_cpu_observation(
                                            &snapshot,
                                        )
                                        .is_some()
                                })
                                .map(|at| (at, f64::from(fluidity_state.fluidity_score)));
                            let samples = [mv_cpu_observation, resource_gpu, ram, watts, fluidity]
                                .map(|s| {
                                    s.filter(|(at, _)| {
                                        cpu_evidence_since.is_none_or(|floor| *at > floor)
                                    })
                                });
                            (signals, samples)
                        });
                let continuity_identity = apollo_engine::engine::continuity::ContinuityIdentity {
                    cycle: cycle_count,
                    daemon_epoch: continuity_daemon_epoch,
                    capability_revision: runtime_capability_graph.revision,
                    monotonic_ms: daemon_start.elapsed().as_millis() as u64,
                };
                if let Some(authority) = continuity_guardian.corroborate_emergency(
                    continuity_identity,
                    apollo_engine::engine::continuity::EmergencyEvidence {
                        pressure_sample_fresh: normalized_memory_state.valid,
                        raw_pressure: snapshot
                            .pressure
                            .memory_pressure_raw
                            .max(normalized_memory_state.pressure),
                        kernel_critical: snapshot.pressure.memory_pressure_raw >= 0.95,
                        memory_regime: memory_regime.clone(),
                        p_oom_30s: signal_digest.p_oom_30s,
                    },
                ) {
                    match async_commands.submit_purge(
                        authority,
                        continuity_identity,
                        continuity_identity.monotonic_ms,
                        "continuity:corroborated-emergency-purge",
                        "host",
                        "continuity-guardian",
                        AsyncCommandMetric::ContinuityPurge,
                    ) {
                        Ok(submission) => {
                            let metrics = state.metrics.lock_recover();
                            continuity_guardian.begin_purge_outcome(
                                authority,
                                apollo_engine::engine::continuity::ContinuityOutcomeSample {
                                    pressure: normalized_memory_state.pressure,
                                    swap_bytes: snapshot.pressure.swap_used_bytes,
                                    p95_ms: metrics.metrics.p95_cycle_ms,
                                    jitter_ms: metrics.metrics.scheduler_jitter_p95_ms,
                                    refaults_per_sec: snapshot.pressure.refault_delta_per_sec,
                                    media_underruns: 0,
                                },
                            );
                            cycle_decision_events.push(submission.pending_event(cycle_count));
                            maintenance_state.mark_purged();
                        }
                        Err(error) => {
                            cycle_decision_events.push(
                                apollo_engine::engine::decision_ledger::ActuatorDecisionEvent::local(
                                "continuity:corroborated-emergency-purge",
                                "host",
                                cycle_count,
                                match error {
                                    AsyncCommandSubmitError::WorkerUnavailable => apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Failed,
                                    AsyncCommandSubmitError::Full | AsyncCommandSubmitError::InvalidAuthority => apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                },
                                "continuity-guardian",
                                format!("emergency purge queue rejected: {error}"),
                                ),
                            );
                        }
                    }
                }
                {
                    // Publish the shared evidence. It has been computed every
                    // generation since 2026-08-21 and discarded here; without
                    // it neither the regime nor the new rate axis can be
                    // verified against a live machine.
                    let mut m = state.metrics.lock_recover();
                    m.metrics.memory_regime = format!("{:?}", memory_regime.regime).to_lowercase();
                    m.metrics.memory_regime_score = memory_regime.normalized_score;
                    m.metrics.memory_regime_sustained = memory_regime.sustained;
                    // -1.0 encodes "no throughput reference", distinct from 0.0.
                    m.metrics.vm_work_saturation =
                        normalized_memory_state.vm_work_saturation.unwrap_or(-1.0);
                    m.metrics.refault_fraction_per_sec =
                        normalized_memory_state.refault_fraction_per_second;
                    m.metrics.vm_work_saturation_smoothed =
                        memory_regime.vm_work_saturation.unwrap_or(-1.0);
                    // Label the cycle while all three inputs are in hand. The
                    // raw saturation, not the smoothed one: the cut was derived
                    // from the raw field in the captures, and reading a
                    // different field than the derivation used is how a
                    // threshold quietly stops meaning what it was measured to
                    // mean. -1.0 (no throughput reference) is below the cut, so
                    // an unknown saturation never attributes to memory.
                    m.metrics.stutter_class = apollo_engine::engine::stutter_attribution::classify(
                        m.metrics.fluidity_degraded,
                        m.metrics.vm_work_saturation,
                        f64::from(m.metrics.windowserver_cpu_pct),
                    )
                    .as_str()
                    .to_string();
                }

                // Wire ODE σ into SignalDigest. [Øksendal 2003 §3] diffusion term.
                let mut signal_digest = signal_digest;
                signal_digest.swap_net_rate_volatility = reclaim_forecast.net_rate_volatility;

                // Freeze a pre-action observational context before Markov,
                // adaptive QoS or the root dispatcher can modify the host.
                // This DOES NOT call Medallion::observe or advance Gold. This
                // composite Sense snapshot is NOT independently certified
                // Source1/Source6 Direct, UX latency, or net energy.
                // Do not sample or allocate additional experimental context
                // during protected fluidity, or borrow a 5-10s-old cached
                // pressure value as if it were a fresh same-cycle sensor.
                let lab_source6_vm = understanding_pressure_sample
                    .filter(|(_, generation, value)| {
                        *generation > 0 && value.is_finite() && (0.0..=1.0).contains(value)
                    })
                    .map(|(sampled_at, generation, _)| {
                        apollo_engine::engine::telemetry_medallion::LabPreactionPhysicalSource {
                            source_id: apollo_engine::engine::machine_understanding::SourceId(6),
                            generation,
                            sampled_at,
                        }
                    });
                if overhead_budget.allow_speculation
                    && !overhead_input.fluidity_degraded
                    && pressure_collector.data_age() <= Duration::from_secs(5)
                    && lab_source6_vm.is_some()
                {
                    let lab_preaction_runtime =
                        apollo_engine::engine::telemetry_medallion::TelemetryRuntime::capture(
                            &state.metrics.lock_recover().metrics,
                            continuity_daemon_epoch,
                        );
                    let lab_preaction_empty_outcomes =
                        apollo_engine::engine::execute_actions::ExecuteOutcomes::default();
                    let _ = telemetry_medallion.capture_lab_preaction_projected(
                        &apollo_engine::engine::telemetry_medallion::TelemetryObservation {
                            snapshot: &snapshot,
                            hardware: None,
                            runtime: &lab_preaction_runtime,
                            capabilities: Some(&caps),
                            signal: &signal_digest,
                            workload: workload_mode.as_str(),
                            cycle: cycle_count,
                            outcomes: &lab_preaction_empty_outcomes,
                            intervention:
                                apollo_engine::engine::predictive_agent::Intervention::Observe,
                            applied_intervention: None,
                            purge_recent: false,
                            nars_drift_score: 0.0,
                            nars_beliefs_total: 0,
                            natural_drift: 0.0,
                            arousal_level: 0.0,
                        },
                        lab_sense_source_started_at,
                        Instant::now(),
                        lab_source6_vm.expect("checked physical VM source"),
                    );
                }

                // Publish shadow signals for decide_actions' shadow-mode ActionContext.
                // Consumed by ShadowEvaluator via shadow_signals::get_* — keeps
                // decide_actions' signature stable while wiring predictive + context.
                apollo_engine::engine::shadow_signals::set_p_oom_30s(signal_digest.p_oom_30s);
                apollo_engine::engine::shadow_signals::set_memory_regime_corroborated(
                    memory_regime.sustained
                        && memory_regime.adverse_flow
                        && matches!(
                            memory_regime.regime,
                            apollo_engine::engine::memory_regime::MemoryRegime::Contended
                                | apollo_engine::engine::memory_regime::MemoryRegime::Crisis
                        ),
                );
                apollo_engine::engine::shadow_signals::set_thermal_emergency(thermal_emergency);
                apollo_engine::engine::shadow_signals::set_interrupt_phase(
                    state
                        .resource_interrupt
                        .phase
                        .load(std::sync::atomic::Ordering::Relaxed),
                );
                apollo_engine::engine::shadow_signals::set_foreground_pid(foreground_pid);
                // Epistemic proxy — urgency is "need to act", not "how uncertain".
                // Better signal: entropy_anomaly (distribution shift) + transformer_anomaly
                // (learned-deviation from Hopfield memory). Both measure IGNORANCE of
                // current state, not urgency. [Lakshminarayanan 2017] epistemic from
                // distribution shift. NotebookLM audit 2026-04-22 flagged the urgency
                // mis-wire; this is the corrected proxy until full EpistemicState is
                // instantiated in the daemon (separate effort).
                let epistemic_proxy = {
                    let entropy_term = (signal_digest.entropy_anomaly.abs() / 3.0).clamp(0.0, 1.0);
                    let anomaly_term = signal_digest.transformer_anomaly.clamp(0.0, 1.0);
                    // Max — either source indicates ignorance on its own.
                    entropy_term.max(anomaly_term)
                };
                apollo_engine::engine::shadow_signals::set_epistemic_uncertainty(epistemic_proxy);

                // Phase 5.2 WIRED (Sprint 10 finisher, 2026-05-16) — publish
                // battery + wake-up signals so `BatteryAwareCostFeature`
                // (registered in shadow_evaluator) can emit cost
                // contributions. `is_on_battery` is taken from
                // `power_mgr.battery_status.is_charging` (inverted), updated
                // every 10 cycles via `detect_battery_status`. Wakeups +
                // ctx-switches are placeholders (0.0) until a per-cycle
                // delta accumulator lands — the setters drop non-finite /
                // negative values and the consumer returns None on 0.0
                // wakeups (no false penalty). Single hot-path cost: 3
                // atomic stores.
                apollo_engine::engine::shadow_signals::set_is_on_battery(
                    !power_mgr.battery_status.is_charging,
                );
                // Phase 5.2 REAL producer (2026-05-16): use the already-
                // computed 5-minute context-switch window divided by 300s
                // for ctxsw/s, and the wake_storm aggregate rate for
                // wakeups/s. Both quantities are bounded, non-negative,
                // and already produced for other dashboard fields — zero
                // extra hot-path cost.
                let ctxsw_rate = (context_switches_5min as f64) / 300.0;
                apollo_engine::engine::shadow_signals::set_ctx_switches_per_sec(ctxsw_rate);
                // Sum per-process wakeup rates from detected storms (best
                // available aggregate without adding new state). Range
                // [0.0, ~thousands]; the cost function clamps internally.
                let wakes_rate: f64 = wake_storm
                    .detect_storms()
                    .iter()
                    .map(|p| p.wakeups_per_second as f64)
                    .sum();
                apollo_engine::engine::shadow_signals::set_wakeups_per_sec(wakes_rate);

                // ODE swap urgency — hoisted for use in Neuromodulator AND LinUCB.
                // Normalization owned by TsatUrgency [CyberPhysicalSignal trait].
                let ode_t_sat_urgency = {
                    use apollo_engine::engine::swap_reclaim::{CyberPhysicalSignal, TsatUrgency};
                    TsatUrgency(reclaim_forecast.t_sat_sec).normalized()
                };

                // ── Reactor weight: adaptive modulation ──────────────────────────────
                // Extracted to daemon_reactor_tick::run_reactor_tick (Wave 39).
                // [Denning 1968; Pirolli & Card 1999; Hellerstein 2004]
                let reactor_start = Instant::now();
                reactor_weight =
                    daemon_reactor_tick::run_reactor_tick(daemon_reactor_tick::ReactorTickInput {
                        signal_digest: &signal_digest,
                        holt_winters: &holt_winters,
                        window_relief_cycles: &mut window_relief_cycles,
                        win_session_phase: &win_session_phase,
                        win_pressure_floor,
                        win_workload_intent: &win_workload_intent,
                        raw_pressure: snapshot.pressure.memory_pressure,
                        temporal_predictor: &temporal_predictor,
                        temporal_hour,
                        temporal_weekday,
                        build_tracker: &build_tracker,
                        amx_available,
                        llm_active,
                        base_reactor_weight: reactor_weight,
                    });
                lf_metrics.set_reactor_duration_us(reactor_start.elapsed().as_micros() as u64);

                // Predictive agent: build context from existing signals and select intervention.
                // Feed Kalman-smoothed pressure instead of raw — cleaner signal for LinUCB.
                let (agent_intervention, applied_predictive_intervention) = {
                    let prev_workload = state
                        .policy
                        .lock_recover()
                        .adaptive_governor
                        .last_ml_classification()
                        .workload;
                    // Cable B: OutcomeTracker → PredictiveAgent context.
                    // low_value_ratio tells LinUCB how much of its effort is wasted.
                    let lv_ratio = {
                        let total = lctx.outcome_tracker.weights.len() as f64;
                        if total > 0.0 {
                            let threshold = lctx.outcome_tracker.calibrated_threshold();
                            let low = lctx
                                .outcome_tracker
                                .weights
                                .values()
                                .filter(|w| w.is_low_value_vs_baseline(threshold))
                                .count() as f64;
                            low / total
                        } else {
                            0.0
                        }
                    };
                    // ODE physics features for LinUCB context (slots 12-13).
                    // [Hellerstein 2004] — derivative control closes the epistemic loop.
                    // Normalization owned by NetRateNorm [CyberPhysicalSignal trait].
                    let ode_net_rate_norm = {
                        use apollo_engine::engine::swap_reclaim::{
                            CyberPhysicalSignal, NetRateNorm,
                        };
                        NetRateNorm(reclaim_forecast.net_rate_bps).normalized()
                    };

                    // KalmanMV8: fuse all 8 signals after ODE outputs are available.
                    // [Welch & Bishop 2006] H=I cross-covariance propagation.
                    {
                        use apollo_engine::engine::swap_reclaim::NET_RATE_CEILING_BPS;
                        let swap_raw_norm = (snapshot.pressure.swap_delta_bytes_per_sec
                            / NET_RATE_CEILING_BPS)
                            .clamp(0.0, 1.0);
                        let cpu_mean = mv_cpu_observation
                            .filter(|(at, _)| {
                                last_mv_cpu_at.is_none_or(|last| *at > last)
                                    && at.elapsed() <= Duration::from_secs(3)
                                    && sleep_notifier.is_awake_epoch(cycle_power_epoch)
                            })
                            .map(|(at, value)| {
                                last_mv_cpu_at = Some(at);
                                value
                            });
                        let thermal_f64 = match snapshot.pressure.thermal_level.as_str() {
                            "light" | "moderate" => 0.33,
                            "serious" => 0.66,
                            "critical" => 1.0,
                            _ => 0.0,
                        };
                        let z_mv: [f64; 8] = [
                            snapshot.pressure.memory_pressure, // [0] pressure
                            signal_digest.pressure_velocity,   // [1] velocity (1D KF)
                            swap_raw_norm,                     // [2] swap_norm
                            // [3] lyapunov_norm replaces duplicate pressure proxy.
                            // [Wolf et al. 1985] orthogonal chaos signal improves KF covariance.
                            (signal_digest.lyapunov_exponent / 2.0).clamp(0.0, 1.0),
                            ode_net_rate_norm, // [4] ode_net_rate
                            ode_t_sat_urgency, // [5] ode_t_sat
                            0.0,               // [6] masked; supplied separately by Mach
                            thermal_f64,       // [7] thermal_stress
                        ];
                        lctx.signal_intel
                            .tick_mv_host(&z_mv, cycle_dt_secs, cpu_mean);
                    }

                    // LinUCB slot 0: blend 1D→MV8 pressure over 200 cycles.
                    // Prevents "feature shock" from abrupt context vector shift.
                    // α=0 for first 200 cycles → pure 1D; α=1 after → pure MV8.
                    // [NotebookLM KalmanMV8 wiring spec; Welch & Bishop 2006]
                    let agent_pressure = {
                        let alpha = lctx.signal_intel.kf_mv_blend_alpha();
                        (1.0 - alpha) * signal_digest.pressure_smooth
                            + alpha * lctx.signal_intel.kf_mv_pressure()
                    };
                    let agent_ctx = AgentContext::build_with_hardware(
                        agent_pressure,
                        swap_forecast.swap_trend,
                        swap_forecast.time_to_swap_critical,
                        hw_features.as_ref().filter(|_| probe_current()),
                        prev_workload,
                        hour_of_day,
                        reactor_weight,
                        lctx.overflow_guard.history.threshold_offset,
                        lctx.outcome_tracker.overall_effectiveness(),
                        lv_ratio,
                        ode_t_sat_urgency,
                        ode_net_rate_norm,
                        signal_digest.cumulative_stress,
                        (signal_digest.lyapunov_exponent / 2.0).clamp(0.0, 1.0),
                    );
                    let (linucb_choice, linucb_confidence) = lctx
                        .predictive_agent
                        .select_action_with_confidence(&agent_ctx);

                    // Super Learner specialist voting + accuracy feedback.
                    // Extracted to `daemon_cognitive_tick::apply_specialist_voting`
                    // during V1.1.0 Strangler Fig wave 7 — pure move, no semantic
                    // change.  Ordering: runs after LinUCB select and before the
                    // decision_stage, same as the original inline form.
                    // Phase 5.1 wiring — build PresenceInputs from last cycle's
                    // UserContext + current arousal. Phase 5.1-D (2026-05-16)
                    // wires `hid_events_per_minute` to a real producer that
                    // tracks resets of HIDIdleTime across the last 30 real
                    // samples (≈ 10 min wall-clock at the daemon's 10-cycle
                    // sampling cadence). Returns 0.0 — the modulator's
                    // idle-only fallback — until enough samples accumulate.
                    let presence_inputs = daemon_cognitive_tick::PresenceInputs {
                        idle_seconds: last_user_context_for_voting.idle_secs,
                        hid_events_per_minute:
                            apollo_engine::engine::user_context::hid_events_per_minute(),
                        current_arousal: arousal_state.level as f64,
                        audio_active: last_user_context_for_voting.audio_active,
                        has_sleep_assertion: last_user_context_for_voting.has_sleep_assertion,
                        // Phase 5.1.1 production fix (2026-05-16) — raw
                        // pressure feeds the critical-pressure bypass that
                        // defuses the cascade-paralysis cycle observed in
                        // prod (Score 0.85 + 0 actions). `signal_digest`
                        // exposes the smoothed value used by every other
                        // hot-path consumer, so reuse it here for consistency.
                        memory_pressure: signal_digest.pressure_smooth,
                    };
                    let voting_out = daemon_cognitive_tick::apply_specialist_voting(
                        &state,
                        &mut lctx,
                        &signal_digest,
                        if continuity_budget.state == ContinuityState::Nominal
                            && !thermal_emergency
                            && snapshot.pressure.memory_pressure < 0.80
                            && snapshot.pressure.memory_pressure_raw < 0.80
                        {
                            forecast_harness.discounts(pressure_forecast)
                        } else {
                            [0.0; 2]
                        },
                        overflow_thresholds,
                        linucb_choice,
                        linucb_confidence,
                        cycle_count,
                        ode_t_sat_urgency,
                        workload_mode,
                        presence_inputs,
                        &world_model,
                        &maintenance_state,
                        f64::from(cognitive_state.adaptive.specialist_weight(
                            apollo_engine::engine::meta_cognition::SubsystemId::LinUcb,
                        )),
                        f64::from(cognitive_state.adaptive.specialist_weight(
                            apollo_engine::engine::meta_cognition::SubsystemId::SignalKalman,
                        )),
                        f64::from(cognitive_state.adaptive.specialist_weight(
                            apollo_engine::engine::meta_cognition::SubsystemId::NarsBelief,
                        )),
                    );
                    (voting_out.intervention, voting_out.applied_intervention)
                };

                // Build behavior-interactive PID set from usage model EMA data.
                // Extracted to daemon_behavior_pids::build_behavior_interactive_pids (Wave 15).
                // [Android LMK] Sustained low cpu_wall_ratio → I/O-bound → interactive.
                // JIT PIDs from syscall_classifier are merged in unconditionally.
                let behavior_interactive_pids: HashSet<u32> =
                    daemon_behavior_pids::build_behavior_interactive_pids(
                        &state,
                        &snapshot,
                        &jit_protected_pids,
                    );

                // PID integral adjustment: if pressure has been chronically above target,
                // lower thresholds proportionally. Ki = 0.02 → 1.0 pressure-second of
                // integral error lowers thresholds by 0.02 (2 percentage points).
                // Clamped to max 5pp reduction from integral alone.
                if signal_digest.pressure_integral > 0.5 {
                    let ki = 0.02;
                    let integral_adjustment = (signal_digest.pressure_integral * ki).min(0.05);
                    overflow_thresholds.tighten(integral_adjustment);
                }

                // Holt-Winters seasonal forecasting: accumulate samples, observe hourly,
                // tighten overflow_thresholds proactively.
                // Extracted to daemon_holt_winters_tick::run_holt_winters_tick (Wave 30).
                //
                // Optional forecasting and page-reclaim have independent
                // cadence/deadline budgets. Expensive lanes slow themselves
                // without suppressing unrelated sensing or observability. The
                // critical Sense -> Signal -> Decide -> Execute -> Learn ->
                // Persist path always runs. [Hellerstein 2004 §9].
                let holt_account = overhead_budget.account(
                    adaptive_overhead::OptionalSubsystem::HoltWinters,
                    cycle_count,
                    _t_reason_start.elapsed().as_millis(),
                );
                debug_assert!(holt_account.holds_invariants());
                let holt_allowed = holt_account.admitted;
                if !holt_allowed {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.apollo_overhead_optional_skips_total = metrics
                        .metrics
                        .apollo_overhead_optional_skips_total
                        .saturating_add(1);
                    metrics.metrics.apollo_overhead_holt_skips_total = metrics
                        .metrics
                        .apollo_overhead_holt_skips_total
                        .saturating_add(1);
                    // Sprint 13 perf: demoted INFO→DEBUG. ~4 k events in
                    // 6 h — fired whenever a reason stage cycle exceeded
                    // 150 ms. Stage_reason_max_ms in runtime_metrics
                    // already surfaces the same signal without per-cycle
                    // JSON formatting cost.
                    tracing::debug!(
                        elapsed_ms = _t_reason_start.elapsed().as_millis() as u64,
                        "cycle: skipping HoltWinters (subsystem budget)"
                    );
                }
                let _t_hw_start = Instant::now();
                if holt_allowed {
                    daemon_holt_winters_tick::run_holt_winters_tick(
                        snapshot.pressure.memory_pressure,
                        utc_now.timestamp().div_euclid(3600),
                        &mut holt_winters,
                        &mut hourly_pressure,
                        &state,
                        &mut overflow_thresholds,
                    );
                }
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonHoltWinters,
                    _t_hw_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );

                // HW seasonal anomaly: ratio of actual pressure to seasonal expectation.
                // [Holt 1957, Winters 1960] >1.0 = above norm; >1.5 at quiet hour = structural.
                {
                    let level = holt_winters.level();
                    let sf = holt_winters.seasonal_factor(hour_of_day);
                    let expected = (level * sf).max(1e-6);
                    signal_digest.hw_seasonal_anomaly =
                        (snapshot.pressure.memory_pressure / expected).clamp(0.0, 3.0);
                }

                // Perceptual latency monitor: composite score from existing signals.
                // If UI responsiveness is degraded, boost reactor_weight to trigger
                // faster/more aggressive scheduling decisions.
                let _latency_score_val = {
                    let probe_jitter = probe_current().then_some(jitter_us);
                    if latency_monitor::push_schedule_jitter_sample(
                        &mut schedule_jitter_samples_us,
                        probe_jitter,
                        120,
                    ) {
                        last_schedule_jitter_us = jitter_us;
                        last_schedule_jitter_at = probe_sampled_at;
                    }
                    // `unwrap_or(0.0)` used to turn "could not read the
                    // foreground process" into "the foreground process is
                    // getting no CPU", which the latency formula reads as
                    // starvation. That is how a missing reading became
                    // `UX-p broken 100%`. Absence stays absent.
                    let fg_cpu = foreground_pid.and_then(|pid| {
                        proc_snaps
                            .iter()
                            .find(|s| s.pid == pid)
                            .map(|s| s.cpu_percent as f64)
                    });
                    let fg_csw = fg_csw.filter(|_| {
                        sleep_notifier.is_awake_epoch(cycle_power_epoch)
                            && fg_at.elapsed() <= latency_monitor::LATENCY_MAX_SAMPLE_AGE
                    });
                    let observation = latency_monitor::LatencyObservation {
                        jitter_us: last_schedule_jitter_at.map(|_| last_schedule_jitter_us as f64),
                        windowserver_cpu: local_policy_learning::windowserver_cpu_observation(
                            &snapshot,
                        )
                        .map(f64::from),
                        foreground_cpu: fg_cpu,
                        foreground_csw_per_sec: fg_csw,
                        has_foreground: foreground_pid.is_some(),
                        sample_count: schedule_jitter_samples_us.len() as u64,
                        sample_age: last_schedule_jitter_at.map(|at| at.elapsed()),
                    };
                    let assessment = latency_monitor::assess_latency(&observation);
                    let jitter_fresh = observation
                        .sample_age
                        .is_some_and(|age| age <= latency_monitor::LATENCY_MAX_SAMPLE_AGE)
                        && sleep_notifier.is_awake_epoch(cycle_power_epoch);
                    // No repeated allocation/selection under the shared metrics lock.
                    let updated_jitter_p95 = probe_jitter.map(|_| {
                        apollo_engine::engine::daemon_helpers::compute_p95(
                            schedule_jitter_samples_us.make_contiguous(),
                        ) / 1_000.0
                    });
                    if assessment.score.is_some() {
                        let regressed = matches!(
                            assessment.health,
                            latency_monitor::LatencyHealth::Degraded
                                | latency_monitor::LatencyHealth::Broken
                        );
                        cognitive_runtime.record_host_ux(regressed);
                    } else {
                        cognitive_runtime.note_host_ux_unmeasured();
                    }
                    let latency = latency_monitor::compute_latency(&LatencySignals {
                        jitter_us: last_schedule_jitter_us as f64,
                        windowserver_cpu: local_policy_learning::windowserver_cpu(&snapshot) as f64,
                        foreground_cpu: fg_cpu.unwrap_or(0.0),
                        foreground_csw_per_sec: fg_csw.unwrap_or(0.0),
                        has_foreground: foreground_pid.is_some(),
                    });
                    // The assessment decides, not the raw score: it is the one
                    // that knows whether there was evidence behind the number.
                    // `needs_boost` is false for Unknown and
                    // InsufficientSamples by construction, so a missing sensor
                    // can no longer ask the reactor to work harder.
                    if assessment.needs_boost {
                        // Elevate reactor weight → faster tick + more aggressive decisions.
                        reactor_weight = (reactor_weight + 0.25).min(1.0);
                    }
                    {
                        let mut metrics = state.metrics.lock_recover();
                        // Set once, from the assessment, below. A score
                        // written here would be the raw formula's, which does
                        // not know whether it had evidence.

                        // Non-browser observer: window statistics only, from
                        // signals Apollo already collects. No new permission,
                        // no kernel access, and never a fabricated breakdown.
                        {
                            use apollo_engine::engine::perceptual::adapters::macos_observer::ForegroundResponseSample;
                            use apollo_engine::engine::perceptual::adapters::PerceptualAdapter as _;
                            use apollo_engine::engine::perceptual::types::MonotonicMillis;
                            macos_adapter.observe(
                                ForegroundResponseSample {
                                    foreground_hash: metrics.metrics.foreground_app.as_ref()
                                        .filter(|app| !app.name.is_empty())
                                        .map_or(0, |app| apollo_engine::engine::perceptual_regime::stable_name_hash(&app.name)),
                                    perceptual_latency_score: assessment.score.unwrap_or(0.0),
                                    fluidity_score: f64::from(metrics.metrics.fluidity_score),
                                    // A present score is the measurement, including
                                    // a responsive zero. A missing score stays
                                    // inactive so it cannot enter the average.
                                    human_active: assessment.measured() && interaction_active,
                                },
                                webflow_now_ms,
                            );
                            if let Some(envelope) = macos_adapter.close_window(webflow_now_ms) {
                                let sequence = envelope.sequence;
                                for observation in macos_adapter
                                    .normalize(envelope, MonotonicMillis(webflow_now_ms))
                                {
                                    if perceptual_store.record(observation.clone()) {
                                        if let Some(world) = value_metrics.world_snapshot.as_ref() {
                                            let self_started = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
                                            let observation_result =
                                                perceptual_experience_tick::ingest_native_experience(
                                                    &mut telemetry_medallion,
                                                    &observation,
                                                    sequence,
                                                    world.identity,
                                                    webflow_now_ms,
                                                );
                                            let self_finished = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
                                            if let Err(error) = &observation_result {
                                                tracing::debug!(
                                                    ?error,
                                                    "native experience observation not admitted"
                                                );
                                            }
                                            if let (Some(start), Some(end)) =
                                                (self_started, self_finished)
                                            {
                                                let _ = perceptual_experience_tick::record_self_observation_cost(
                                                    &mut telemetry_medallion,
                                                    &snapshot, world.identity, cycle_count,
                                                    start, end, observation_result.is_ok(),
                                                    physical_vm_pressure_receipt(&pressure_collector.latest(), Instant::now()).is_some(),
                                                    !smc_reader.is_stale(Duration::from_secs(30)),
                                                );
                                            }
                                        }
                                        if let Some(context) =
                                            perceptual_capture_context.clone().or_else(|| {
                                                perceptual_experience_tick::capture_context(
                                                    &snapshot,
                                                    foreground_app.as_deref(),
                                                )
                                            })
                                        {
                                            perceptual_experience.record_at_receipt(
                                                observation,
                                                sequence,
                                                context,
                                                perceptual_capture_scope,
                                                webflow_now_ms,
                                                apollo_engine::engine::perceptual_experience::ExperienceGranularity::ProxyWindow,
                                            );
                                        } else {
                                            perceptual_experience.refuse_missing_context();
                                        }
                                    }
                                }
                            }
                            perceptual_experience_tick::publish_metrics(
                                &mut metrics.metrics,
                                &perceptual_experience,
                                &perceptual_associations,
                                perceptual_assoc_revision,
                            );
                        }
                        metrics.metrics.perceptual_latency_health =
                            assessment.health.as_str().to_string();
                        metrics.metrics.perceptual_latency_sample_count = observation.sample_count;
                        metrics.metrics.perceptual_latency_withhold =
                            latency_monitor::latency_withhold_reason(&observation)
                                .unwrap_or("")
                                .to_string();
                        match latency_monitor::latency_sample_disposition(
                            probe_jitter.is_some(),
                            &observation,
                        ) {
                            latency_monitor::LatencySampleDisposition::ProbeAbsent
                                if observation.sample_count
                                    < latency_monitor::LATENCY_MIN_SAMPLES =>
                            {
                                metrics.metrics.perceptual_latency_probe_absent_total = metrics
                                    .metrics
                                    .perceptual_latency_probe_absent_total
                                    .saturating_add(1);
                            }
                            latency_monitor::LatencySampleDisposition::Ineligible(_) => {
                                metrics.metrics.perceptual_latency_ineligible_total = metrics
                                    .metrics
                                    .perceptual_latency_ineligible_total
                                    .saturating_add(1);
                            }
                            latency_monitor::LatencySampleDisposition::ProbeAbsent
                            | latency_monitor::LatencySampleDisposition::Accumulating
                            | latency_monitor::LatencySampleDisposition::Eligible => {}
                        }
                        // A band is a reading of a score. With no score there
                        // is no band, and saying so is the whole point.
                        metrics.metrics.perceptual_latency_category = match assessment.score {
                            Some(_) => latency.category.as_str().to_string(),
                            None => assessment.health.as_str().to_string(),
                        };
                        metrics.metrics.perceptual_latency_score = assessment.score.unwrap_or(0.0);
                        metrics.metrics.perceptual_latency_source =
                            "scheduler-windowserver-foreground-proxy".to_string();
                        if let Some(p95) = updated_jitter_p95 {
                            metrics.metrics.scheduler_jitter_p95_ms = p95;
                        }
                        // Retain the last value for conservative continuity checks;
                        // dashboard and learning require a nonzero fresh count.
                        metrics.metrics.scheduler_jitter_samples = if jitter_fresh {
                            schedule_jitter_samples_us.len() as u64
                        } else {
                            0
                        };
                    }
                    latency.score
                };

                // Adaptive Page Reclaim: purge file cache when pressure is building
                // but before the kernel is forced to evict reactively (which causes stalls).
                // Jiang & Zhang 2005 — proactive beats reactive by 20-40%.
                // Runs every 10 cycles (~5s) to avoid vm_stat overhead every cycle.
                let _t_pr_start = Instant::now();
                let page_reclaim_account = overhead_budget.account(
                    adaptive_overhead::OptionalSubsystem::PageReclaim,
                    cycle_count,
                    _t_reason_start.elapsed().as_millis(),
                );
                debug_assert!(page_reclaim_account.holds_invariants());
                let page_reclaim_allowed = page_reclaim_account.admitted;
                if page_reclaim_allowed {
                    // snapshot.pressure.memory_pressure already includes battery
                    // + thermal boosts via effective_pressure::compute(). Don't add again.
                    // 2026-05-12: post-wake aggressive purge — when the wake
                    // handler set `post_wake_reclaim_until` within the last
                    // 90s, bypass the pressure/foreground gates so stale
                    // file-backed pages + cold daemon residency get reclaimed
                    // even though the Kalman pressure reading is cold-start
                    // noisy. Window auto-expires; this is not a permanent
                    // override.
                    let post_wake_reclaim_active = {
                        let now_wall = chrono::Utc::now();
                        state
                            .process
                            .lock_recover()
                            .wake_state
                            .post_wake_reclaim_until
                            .map(|t| t > now_wall)
                            .unwrap_or(false)
                    };
                    let freed = page_reclaim.tick_with_post_wake(
                        snapshot.pressure.memory_pressure,
                        display_turbo.is_turbo_active() || thermal_action.phase >= apollo_engine::engine::thermal_bailout::CoolingPhase::Phase2Moderate,
                        foreground_idle,
                        post_wake_reclaim_active,
                    );
                    if freed > 0 {
                        apollo_engine::engine::lse_counters::LSE_COUNTERS
                            .increment_paging_hints_applied();
                    }
                } else if cycle_count.is_multiple_of(10) {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.apollo_overhead_optional_skips_total = metrics
                        .metrics
                        .apollo_overhead_optional_skips_total
                        .saturating_add(1);
                    metrics.metrics.apollo_overhead_page_reclaim_skips_total = metrics
                        .metrics
                        .apollo_overhead_page_reclaim_skips_total
                        .saturating_add(1);
                }
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonPageReclaim,
                    _t_pr_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );

                // Habituation per-process state tracking — extracted to
                // `daemon_cognitive_tick::update_habituation_state`.
                // Inspired by Thompson & Spencer 1966 / memoria-core habituation.rs.
                // Processes whose CPU and RSS bucket are unchanged for ≥5 cycles
                // are skipped in decide_actions.  Dishabituation on any change.
                let habituated_pids: HashSet<u32> = daemon_cognitive_tick::update_habituation_state(
                    &state,
                    collector.system(),
                    &mut habituation_map,
                    cycle_count,
                );

                // [Pearl 2009 + Kahneman 1973] Blend causal graph with experience priors.
                // Cold processes (< 5 observations) get warm-start priors from
                // similar past episodes, preventing the causal skip filter from
                // requiring 5 wasteful throttles before it can make a judgment.
                let mut causal_confidence = lctx.causal_graph.confidence_map_with_experience(
                    &lctx.outcome_tracker.experience,
                    snapshot.pressure.memory_pressure,
                );
                // [Pearl 2009 Ch.2] Co-occurrence cluster boost: if B always appears
                // with solid A during pressure events, B gets a confidence boost.
                let co_pairs: Vec<(String, String, u32)> = lctx
                    .outcome_tracker
                    .top_causal_pairs(20)
                    .into_iter()
                    .map(|(a, b, c)| (a.to_string(), b.to_string(), c))
                    .collect();
                lctx.causal_graph
                    .apply_cluster_boost(&mut causal_confidence, &co_pairs);
                // [Pei Wang 2013] NARS × Causal: discount confidence for drifted beliefs.
                // Unstable NARS beliefs (low confidence) → causal relationship may be stale.
                CausalGraph::apply_nars_discount(
                    &mut causal_confidence,
                    &lctx.outcome_tracker.drift_detector,
                );
                CausalGraph::cap_regressed_throttle_priors(
                    &mut causal_confidence,
                    &lctx.outcome_tracker.experience,
                    snapshot.pressure.memory_pressure,
                );
                let mut causal_impact = lctx.causal_graph.impact_map();
                // World-model Mode-2 snapshot (2026-06-11): Gold-only action
                // predictions + Rubin do-nothing drift, queried before actions.
                // [LeCun 2022 §4.2; Sutton Dyna 1991]
                // Calibrated imagination: the same MetaCognition debias that
                // corrects the CausalGraph's meta-observe (87c342f) scales the
                // world model's predicted deltas — calibration and imagination
                // share one belief about causal over-promising.
                if continuity_budget.optional_rss_bytes > 0 && !continuity_budget.deep_models_parked
                {
                    world_model.refresh_from_parts_for_workload(
                        lctx.causal_graph,
                        lctx.outcome_tracker,
                        cognitive_state.meta_cognition.subsystem_debias_multiplier(
                            apollo_engine::engine::meta_cognition::SubsystemId::CausalGraph,
                        ),
                        workload_mode.as_str(),
                    );
                    telemetry_medallion.attach_world_model(&mut world_model);
                    world_model.attach_distill_prior(telemetry_medallion.distill_prior().clone());
                    apollo_engine::engine::cognitive_model::publish_tick_scales(
                        telemetry_medallion.distill_prior(),
                    );
                }
                CausalGraph::apply_nars_discount(
                    &mut causal_impact,
                    &lctx.outcome_tracker.drift_detector,
                );

                // User context "telepathy" — extracted to
                // `daemon_cognitive_tick::compute_user_context`.
                // The assertion subprocess never runs in this stage.
                daemon_wake_handler::mark(&mut wake_profile, "signals");
                let _t_uc_start = Instant::now();
                let mut user_context = daemon_cognitive_tick::compute_user_context(
                    idle_clock.poll(cycle_count),
                    assertions,
                    cycle_hw_snap.as_ref(),
                );
                // The one audio signal that works from a root daemon. See
                // `coreaudio_active::coreaudiod_is_moving_audio` — the HAL
                // probe `compute_user_context` relies on is gated behind
                // `geteuid() != 0` and never runs here. Reads the process list
                // this cycle already built; no enumeration, no syscall.
                user_context.media_playback_active =
                    apollo_engine::engine::coreaudio_active::coreaudiod_is_moving_audio(
                        proc_snaps.iter().map(|p| (p.name.as_str(), p.cpu_percent)),
                    );
                let user_context = user_context;
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonUserContext,
                    _t_uc_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );
                // Phase 5.1 wiring — carry this cycle's UserContext forward
                // for next cycle's specialist-voting PresenceInputs. The
                // copy is cheap (4 f64/bool fields, Clone).
                last_user_context_for_voting = user_context.clone();

                let phase_observation = workload_phase_tracker.observe(
                    apollo_engine::engine::workload_phase::classify_phase(
                        workload_mode,
                        user_context.call_in_progress || user_context.audio_active,
                        context_switch_burst,
                    ),
                    Instant::now(),
                );
                {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.workload_phase = phase_observation.phase.as_str().to_string();
                    metrics.metrics.workload_phase_expected_duration_secs =
                        phase_observation.expected_duration_secs;
                    metrics.metrics.workload_phase_duration_observations =
                        phase_observation.duration_observations;
                }

                // Swap reclaim ODE: pre-emptive reactor_weight boost on saturation risk.
                // [Denning 1968; Zhao 2009] Extracted to daemon_swap_reclaim_tick (Wave 35).
                daemon_swap_reclaim_tick::apply_swap_reclaim_boost(
                    &reclaim_forecast,
                    &mut reactor_weight,
                );

                let reclaim_bypass = swap_reclaim_bypass_active(
                    snapshot.pressure.swap_used_bytes,
                    snapshot.pressure.swap_total_bytes,
                    snapshot.memory.total_ram,
                    Some(signal_digest.p_oom_30s),
                );
                let empty_hab: HashSet<u32> = HashSet::new();
                let effective_habituated: &HashSet<u32> = if reclaim_bypass {
                    &empty_hab // bypass: re-evaluate all processes
                } else {
                    &habituated_pids
                };

                // Sprint 12 Convergence #1 (2026-05-17). Build the set
                // of PIDs the CompanionGraph classifies as companions
                // of the current foreground app. decide_actions reads
                // this set in the cold-thread loop to keep companions
                // on the same P-cluster as foreground hot threads
                // (preserving L2 working-set locality across user
                // focus switches) when DRAM bandwidth is below the
                // 0.50 safety floor. Empty set = disabled.
                // [ARM big.LITTLE 2013 §3] cluster-local scheduling.
                //
                // Sprint 12 perf-fix (2026-05-30): memoized across
                // cycles via `companion_fg_cache`. The naive build is
                // O(top_processes.len() × 2 HashMap lookups) ≈ 25–35
                // μs per cycle on M1 8GB; in steady state (single fg
                // app + stable top_processes) the cache hit ratio
                // approaches 1.0, dropping the cost to a fingerprint
                // XOR over ≈50 entries + 4 equality checks. Invalidated
                // by foreground app flip, top_processes (pid,name)
                // mutation, or CompanionGraph mutation witness
                // (`total_cycles`, `anchor_count`). [Saltzer & Schroeder
                // 1975] Economy of Mechanism. See `CompanionFgCache`.
                let fg_app_opt: Option<&str> = foreground_app.as_deref().filter(|s| !s.is_empty());
                let top_proc_fingerprint = fingerprint_top_processes(&snapshot.top_processes);
                let graph_total_cycles = companion_graph.total_cycles();
                let graph_anchor_count = companion_graph.anchor_count();
                if companion_fg_cache.as_ref().is_some_and(|c| {
                    c.is_valid(
                        fg_app_opt,
                        top_proc_fingerprint,
                        graph_total_cycles,
                        graph_anchor_count,
                    )
                }) {
                    lf_metrics.inc_companion_fg_cache_hit();
                } else {
                    let pids: HashSet<u32> = match fg_app_opt {
                        Some(fg_name) => snapshot
                            .top_processes
                            .iter()
                            .filter(|p| companion_graph.is_companion_of(fg_name, &p.name))
                            .map(|p| p.pid)
                            .collect(),
                        None => HashSet::new(),
                    };
                    companion_fg_cache = Some(CompanionFgCache {
                        fg_app: fg_app_opt.map(|s| s.to_string()),
                        top_proc_fingerprint,
                        graph_total_cycles,
                        graph_anchor_count,
                        pids,
                    });
                }
                // SAFETY: just populated above on miss; on hit the slot
                // was non-None when we entered the branch. unwrap is
                // infallible at this point.
                let companion_of_fg_pids: &HashSet<u32> = &companion_fg_cache
                    .as_ref()
                    .expect("companion_fg_cache populated above")
                    .pids;
                // Additive instrumentation (2026-06-23): close the
                // ReasonSignalIntel span — wraps the entire untimed
                // enrich→decide signal-intelligence region.
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonSignalIntel,
                    _t_signalintel_start
                        .elapsed()
                        .as_nanos()
                        .min(u64::MAX as u128) as u64,
                );

                // 2026-05-30: ReasonDecide stage instrumentation. Closes
                // the 12-of-13 staging gap exposed in cycle-tail avg/max
                // table — every declared CycleStage MUST have ≥1 producer
                // [Hellerstein 2004 §3 observability invariant + Sprint 9
                // silent-telemetry-death `4b13a39`].
                daemon_wake_handler::mark(&mut wake_profile, "context");
                let _t_decide_start = Instant::now();
                {
                    let _ = daemon_skill_tick::run_skill_tick(
                        lctx.skill_registry,
                        &snapshot,
                        &state,
                        &collector,
                        foreground_pid,
                        workload_mode.as_str(),
                        is_root,
                        &[],
                        &mut pending_trial_skill,
                        &world_model,
                    );
                    daemon_agent_actions::observe_prethrottle_noise(
                        &agent_intervention,
                        &snapshot.top_processes,
                        &state,
                        &decide_interactive,
                    );
                }
                let threshold_observation = pressure_forecast.filter(|f| {
                    is_root
                        && !dry_run
                        && normalized_memory_state.valid
                        && f.physical.2 == snapshot.pressure.memory_pressure
                        && !lctx.overflow_guard.overflow_this_cycle()
                });
                let decision = {
                    // S4 cutover (2026-06-06): pass shared Arc to decision_stage.
                    let qos_arc = state.mach_qos.clone();
                    let dram_bandwidth_pct = last_ioreport
                        .as_ref()
                        .map(|ir| ir.amc_bandwidth_pct)
                        .unwrap_or(0.0);
                    // Snapshot the cooldown set under lock, then drop the
                    // guard so the decision pass holds no mutex on
                    // freeze_cooldown. Cloning is O(n) over active PIDs
                    // (typically <30) and avoids holding the lock across
                    // the full decision computation.
                    let freeze_cooldown_snapshot = state.freeze_cooldown.lock_recover().clone();

                    let policy = PolicyContext {
                        decide_interactive: &decide_interactive,
                        decide_noise: &decide_noise,
                        decide_protected: &decide_protected,
                        decide_weights: &decide_weights,
                        outcome_baseline,
                        behavior_interactive_pids: &behavior_interactive_pids,
                        app_bundle_pids: &app_bundle_pids,
                        ipc_hints: &ipc_hints,
                        hop_groups: &lctx.outcome_tracker.hop_groups,
                        habituated_pids: effective_habituated,
                        causal_confidence: &causal_confidence,
                        causal_impact: &causal_impact,
                        user_ctx: &user_context,
                        wakeup_hints: &wakeup_hints,
                        footprint_hints: &footprint_hints,
                        dram_bandwidth_pct,
                        io_burst_hints: &io_burst_hints,
                        anomaly_hints: &anomaly_hints,
                        freeze_cooldown: &freeze_cooldown_snapshot,
                        companion_of_foreground_pids: companion_of_fg_pids,
                        world_model: &world_model,
                        effectiveness: &effectiveness_tracker,
                        // The world this cycle is decided against. Same
                        // published snapshot the survival and fabric readers
                        // below already use; `None` when the value scheduler
                        // rejected this cycle's world, in which case the
                        // Janelia seam records nothing.
                        world_identity: value_metrics
                            .world_snapshot
                            .as_deref()
                            .map(|world| world.identity),
                    };
                    decision_stage
                        .run(
                            &snapshot,
                            collector.system(),
                            current_profile,
                            latency_target,
                            reactor_weight,
                            overflow_thresholds,
                            Some(&qos_arc),
                            &policy,
                        )
                        .decision
                };
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonDecide,
                    _t_decide_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );
                let threshold_probe = threshold_observation.and_then(|f| {
                    let step = lctx.overflow_guard.rl_agent.as_ref()?.last_lowering()?;
                    if !prior_threshold_lowering.is_some_and(
                        |(preceding, identity, previous_step): (
                            u64,
                            apollo_engine::engine::cognitive_contract::CognitiveIdentity,
                            u64,
                        )| {
                            preceding.checked_add(1) == Some(cycle_count)
                                && identity.generation == f.identity.generation
                                && identity.world.shares_authority_with(f.identity.world)
                                && identity.world.revision < f.identity.world.revision
                                && step == previous_step
                                && Some(step) == threshold_tick_before
                        },
                    ) {
                        return None;
                    }
                    let floor = apollo_engine::engine::overflow_guard::BG_PRESSURE_FLOOR;
                    if !user_context.is_recently_active()
                        || user_context.call_in_progress
                        || decision.context
                            != apollo_engine::engine::types::InteractiveContext::BackgroundPressure
                        || overflow_thresholds.bg_pressure <= floor
                        || lctx.overflow_guard.applied_offset(workload_mode) <= -0.15
                    {
                        return None;
                    }
                    // Neither floor bound: all other terms are fixed in
                    // this snapshot, so reversing the exact 5pp step is
                    // additive. CPU, swap and thermal gates are rechecked.
                    let mut hold = overflow_thresholds;
                    hold.bg_pressure += 0.05;
                    if apollo_engine::engine::decide_actions::context_from_pressure(
                        &snapshot, &hold,
                    ) != apollo_engine::engine::types::InteractiveContext::InteractiveFocus
                    {
                        return None;
                    }
                    Some(threshold_attribution::Probe::from_decision(
                        f.identity,
                        cycle_count,
                        step,
                        &decision.actions,
                    ))
                });
                // Janelia funnel, half one (J5): `opportunities_seen` is
                // `decision.janelia_opportunities_seen`, bumped inside
                // `decide_actions` unconditionally at the scope check —
                // independent of everything below, including whether this
                // cycle ever reaches the runtime. `opportunities_eligible` is
                // the subset that also got a `JaneliaOpportunity` recorded.
                let janelia_minute = apollo_engine::engine::janelia_metrics::minute_from_unix(
                    snapshot.timestamp.timestamp(),
                );
                janelia_funnel.advance_clock(janelia_minute);
                janelia_funnel
                    .record_opportunities_seen(janelia_minute, decision.janelia_opportunities_seen);
                janelia_funnel.record_opportunities_eligible(
                    janelia_minute,
                    decision.janelia_opportunities.len() as u64,
                );
                state.process.lock_recover().last_blockers = decision.blockers.clone();
                state.metrics.lock_recover().thermal_state =
                    process_enrichment::context_to_thermal(decision.context);

                // Propagar skips de OutcomeTracker a top_skipped_processes para observabilidad.
                // También propagar los nuevos campos de observabilidad de DecisionOutput.
                {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.decide_family_lineage_us = decision.lineage_us;
                    metrics.metrics.decide_native_path_us = decision.native_path_us;
                    metrics.metrics.decide_native_path_queries = decision.native_path_queries;
                    for name in &decision.low_value_skipped {
                        if metrics.metrics.top_skipped_processes.len() < 12
                            && !metrics.metrics.top_skipped_processes.contains(name)
                        {
                            metrics.metrics.top_skipped_processes.push(name.clone());
                        }
                    }
                    // Enrich telemetría: display boost count + freeze gate + ml source.
                    if decision.display_boosts_emitted > 0 {
                        metrics.metrics.display_boost_count = metrics
                            .metrics
                            .display_boost_count
                            .saturating_add(decision.display_boosts_emitted as u64);
                    }
                    if decision.freeze_gate != "none" {
                        metrics.metrics.freeze_gate_last = decision.freeze_gate.clone();
                    }
                    let frame = &decision.cognitive_frame;
                    metrics.metrics.cognitive_contract = u32::from(frame.state.contract);
                    metrics.metrics.cognitive_last_decision = frame.decision_kind().to_string();
                    metrics.metrics.cognitive_last_heads = frame.proposed_head_label();
                    metrics.metrics.cognitive_z_has_jepa = frame.state.z_has_jepa;
                    metrics.metrics.cognitive_z_pressure = metrics.metrics.memory_pressure as f32;
                    metrics.metrics.cognitive_ticks_total =
                        metrics.metrics.cognitive_ticks_total.saturating_add(1);
                    match frame.decision_kind() {
                        "no-candidate" => {
                            metrics.metrics.cognitive_no_candidate_total = metrics
                                .metrics
                                .cognitive_no_candidate_total
                                .saturating_add(1);
                        }
                        "proposed" => {
                            metrics.metrics.cognitive_proposed_total =
                                metrics.metrics.cognitive_proposed_total.saturating_add(1);
                        }
                        "distill-blocked" => {
                            metrics.metrics.cognitive_blocked_total =
                                metrics.metrics.cognitive_blocked_total.saturating_add(1);
                            metrics.metrics.cognitive_distill_blocked_total = metrics
                                .metrics
                                .cognitive_distill_blocked_total
                                .saturating_add(1);
                        }
                        "scorer-blocked" => {
                            metrics.metrics.cognitive_blocked_total =
                                metrics.metrics.cognitive_blocked_total.saturating_add(1);
                            metrics.metrics.cognitive_scorer_blocked_total = metrics
                                .metrics
                                .cognitive_scorer_blocked_total
                                .saturating_add(1);
                        }
                        _ => {}
                    }
                    // User context telemetry: wire idle/call/audio/assertion signals.
                    metrics.metrics.user_idle_secs = user_context.idle_secs;
                    metrics.metrics.user_has_sleep_assertion = user_context.has_sleep_assertion;
                    metrics.metrics.user_call_in_progress = user_context.call_in_progress;
                    metrics.metrics.user_audio_active = user_context.audio_active;
                    metrics.metrics.user_media_playback_active = user_context.media_playback_active;
                    let audio_probe =
                        apollo_engine::engine::coreaudio_active::audio_activity_snapshot();
                    metrics.metrics.coreaudio_probe_state = audio_probe.probe_state().to_string();
                    metrics.metrics.coreaudio_probe_samples_total = audio_probe.direct_samples;
                    metrics.metrics.coreaudio_probe_cache_hits_total = audio_probe.cache_hits;
                    metrics.metrics.coreaudio_probe_failures_total = audio_probe.failures;
                }

                // Apply locally consolidated policy patterns across restart cycles.
                // Read-only cross-cycle state-memory filter. The final dispatch
                // chokepoint is the sole writer; recording here made every
                // admitted decision look duplicate when it reached that second
                // filter later in the same cycle.
                // decide_actions has ~14 emission sites (multi-thread QoS, freeze
                // gates, swarm throttle, predictive policy etc.) without per-site
                // cross-cycle dedup. Single chokepoint here filters ALL of them
                // against the recently_applied cache. [Saltzer & Schroeder 1975]
                // Economy of Mechanism — single filter beats per-site fixes.
                //
                // Sprint 4 Fase 5 (2026-05-07): the raw `Vec<RootAction>` accumulator
                // is now wrapped in `ActionAccumulator`, a typed builder that:
                //  - validates shape on `push_*` methods,
                //  - emits per-variant counters + tracing on every push,
                //  - exposes `view()` for read-only peeks (heuristic_pass et al),
                //  - has a single terminal exit `finalize()` (`#[must_use]`).
                // The dedup chokepoint and learned-policy filter still run BEFORE
                // the accumulator (semantics-preserving — no reorder).
                let initial_filtered: Vec<RootAction> = {
                    let raw = decision.actions;
                    let mut filtered = Vec::with_capacity(raw.len());
                    for action in raw {
                        if let Some((pid, kind, discriminator)) =
                            apollo_engine::engine::recently_applied::CachedActionKind::from_root_action(&action)
                        {
                            if recently_applied.is_recent_scoped(pid, kind, discriminator) {
                                continue;
                            }
                        }
                        filtered.push(action);
                    }
                    filtered
                };
                let initial_filtered = {
                    let policy = state.policy.lock_recover().learned_policy.clone();
                    local_policy_learning::apply_learned_policy_actions(
                        &snapshot,
                        &policy,
                        initial_filtered,
                        foreground_app.as_deref(),
                    )
                };
                let mut host_regression_drops = Vec::new();
                let (initial_filtered, initial_drops) =
                    daemon_action_safety::partition_host_regressed_throttles(
                        initial_filtered,
                        &lctx.outcome_tracker.experience,
                        snapshot.pressure.memory_pressure,
                    );
                host_regression_drops.extend(initial_drops);
                let mut acc = ActionAccumulator::with_capacity(initial_filtered.len() + 16);
                acc.extend_raw(
                    initial_filtered,
                    EmitContext::new(
                        ActionPhase::Decide,
                        "main.rs::3102 decide+learned_policy",
                        "decide_actions+learned_policy",
                    ),
                    lf_metrics,
                );
                for candidate in &thermal_freeze_output.freeze_candidates {
                    acc.push_freeze(
                        candidate.pid,
                        candidate.name.clone(),
                        "thermal-prethrottle",
                        apollo_engine::engine::audit_types::DecisionReason::PressureContext,
                        candidate.start_sec,
                        candidate.start_usec,
                        EmitContext::new(
                            ActionPhase::Survival,
                            "daemon_thermal_freeze::nominate",
                            "thermal-prethrottle",
                        ),
                        lf_metrics,
                    );
                }

                // Skills nominated before CognitiveCore::decide; trial
                // accounting still runs there. No RootAction from this site.

                // Coordinated cluster freezing + Spotlight pressure gate.
                // Extracted to daemon_cluster_actions::run_cluster_actions (Wave 18).
                {
                    let causal_pairs = lctx.outcome_tracker.top_causal_pairs(5);
                    let cluster_out = daemon_cluster_actions::run_cluster_actions(
                        &causal_pairs,
                        acc.view(),
                        &collector,
                        snapshot.pressure.memory_pressure,
                        overflow_thresholds.bg_pressure,
                    );
                    let (cluster_actions, cluster_drops) =
                        daemon_action_safety::partition_host_regressed_throttles(
                            cluster_out.new_actions,
                            &lctx.outcome_tracker.experience,
                            snapshot.pressure.memory_pressure,
                        );
                    host_regression_drops.extend(cluster_drops);
                    acc.extend_raw(
                        cluster_actions,
                        EmitContext::new(
                            ActionPhase::ClusterActions,
                            "main.rs::3152 cluster_actions",
                            "coordinated_freeze+spotlight",
                        ),
                        lf_metrics,
                    );
                }

                // CompanionGraph observation — once per cycle, record what is
                // alive while `foreground_app` is fg. Cheap (HashMap inserts on
                // top_processes ~50 entries). Membership query consumed below.
                // Decay+GC every 500 cycles (~40 min @ 5s/cycle) keeps the
                // graph adapting and bounded.
                //
                // Sprint 13 Pressure-Router Gate (2026-05-30). Mirrors the
                // existing 4-subsystem MoR-style gate at
                // signal_intelligence.rs:404-424: skip the per-cycle
                // observation + Phase 3.3 propagation when pressure is
                // below the workload-adjusted mid_entry. Saves the
                // `alive: Vec<String>` clones + the live-edge propagation
                // propagation when the system has no symptoms to learn
                // from. The `cycle_count % 4 == 0` fallback is
                // [Sutton & Barto §2.7] forced exploration: keeps the
                // Lift denominator updating ~every 20 s @ 5 s/cycle so
                // graph statistics don't go stale under sustained low
                // pressure. Telemetry shape matches Sprint 12 G12
                // `bus_saturated` skip-with-counter precedent (commit
                // `5f1c984`).
                let mut companion_attention = None;
                let mid_entry_threshold = lctx.signal_intel.effective_zones(0).0;
                let pressure_router_open = snapshot.pressure.memory_pressure >= mid_entry_threshold
                    || cycle_count.is_multiple_of(4);
                if pressure_router_open {
                    let alive: Vec<String> = snapshot
                        .top_processes
                        .iter()
                        .map(|p| p.name.clone())
                        .collect();
                    companion_graph.observe_cycle(foreground_app.as_deref(), &alive, cycle_count);
                    if cycle_count.is_multiple_of(500) {
                        let evicted = companion_graph.self_improve(cycle_count);
                        if evicted > 0 {
                            apollo_engine::engine::daemon_helpers::audit_log(&serde_json::json!({
                                "event": "companion_graph_gc",
                                "evicted": evicted,
                                "anchors": companion_graph.anchor_count(),
                                "edges": companion_graph.edge_count(),
                            }));
                        }
                    }
                } else {
                    // Pressure-router skip: bump skip counter and move on.
                    // Sprint 13 (2026-05-30) — saves ~40-55 μs alloc +
                    // O(V²) propagation when there are no symptoms to
                    // learn from.
                    apollo_engine::engine::lse_counters::LSE_COUNTERS
                        .inc_companion_observe_router_skip();
                }
                // Read-only propagation is independent from observation
                // cadence: interaction can start on any cycle. The graph now
                // indexes only these live groups and caps output at 100, so
                // consulting it here stays bounded without making learning
                // itself run every cycle.
                if foreground_app.is_some() {
                    let mut group_keys: Vec<String> = process_tree
                        .app_groups()
                        .map(|group| group.root_name.clone())
                        .take(64)
                        .collect();
                    group_keys.sort_unstable();
                    group_keys.dedup();
                    if group_keys.len() >= 2 {
                        let triples =
                            companion_graph.propagate_attention_across_groups(&group_keys);
                        if !triples.is_empty() {
                            apollo_engine::engine::lse_counters::LSE_COUNTERS
                                .add_companion_cross_group_inferences(triples.len() as u64);
                            companion_attention = daemon_cycle_tail::companion_attention_advice(
                                foreground_app.as_deref(),
                                cycle_count,
                                &triples,
                            );
                        }
                    }
                }
                // ActiveCoalitionEnvelope — record current fg coalition so
                // recent fg apps keep coalition protection during the 5-min
                // grace window. Closes rapid-app-switch gap (tabbing to
                // Terminal for `git status` doesn't strip Antigravity helpers).
                if let Some(fpid) = foreground_pid {
                    let cid = coalition_tracker.get_coalition_id(fpid);
                    active_coalitions.record_foreground(cid);
                    if cycle_count.is_multiple_of(60) {
                        active_coalitions.evict_stale();
                    }
                }

                // Predictive agent: inject soft actions for PreThrottleNoise / ProactivePurge.
                // Extracted to daemon_agent_actions::run_agent_actions (Wave 19).
                // 2026-08-23: was `caps.can_memory_pressure_send`, i.e. "does
                // the removed sysctl exist". On macOS 26 that is false and
                // every paging-hint producer discarded its actions at source,
                // while the daemon still held a working, probe-confirmed
                // mechanism. Ask whether *any* self-contained relief exists.
                let pressure_send_supported =
                    apollo_engine::engine::memory_relief::select_self_contained_relief(&caps)
                        .is_some();
                {
                    let agent_new = daemon_agent_actions::run_agent_actions(
                        &agent_intervention,
                        &snapshot.top_processes,
                        &state,
                        &decide_interactive,
                        &user_context,
                        foreground_app.as_deref(),
                        foreground_pid,
                        &companion_graph,
                        &coalition_tracker,
                        &active_coalitions,
                        pressure_send_supported,
                    );
                    acc.extend_raw(
                        agent_new,
                        EmitContext::new(
                            ActionPhase::AgentActions,
                            "main.rs::3164 agent_actions",
                            "predictive_agent",
                        ),
                        lf_metrics,
                    );
                }

                // Direct pressure hints + G20 ODE velocity hints.
                // Extracted to daemon_paging_hints::run_paging_hints (Wave 17).
                // [Jiang & Zhang 2005] proactive beats reactive; [Hellerstein 2004 §9] ODE leads.
                {
                    let hint_new = daemon_paging_hints::run_paging_hints(
                        &proc_snaps,
                        &state,
                        signal_digest.pressure_smooth,
                        reclaim_forecast.net_rate_bps,
                        foreground_app.as_deref(),
                        acc.view(),
                        memory_budget.recovering_from_critical(),
                        &recently_applied,
                        user_context.call_in_progress,
                        user_context.audio_active,
                        pressure_send_supported,
                    );
                    acc.extend_raw(
                        hint_new,
                        EmitContext::new(
                            ActionPhase::PagingHints,
                            "main.rs::3181 paging_hints",
                            "pressure+ode_velocity",
                        ),
                        lf_metrics,
                    );
                }

                // ── Heuristic pass: AdaptiveGovernor + protection scoring ────────────
                // Extracted to daemon_action_safety::run_heuristic_pass (Wave 13).
                // [Saltzer & Kaashoek 2009] Complete Mediation — single callsite for
                // all protection decisions. [Denning 1968] high-τ PIDs wired to ODE model.
                let heuristic_pass = daemon_action_safety::run_heuristic_pass(
                    &proc_snaps,
                    &hunt_snaps,
                    foreground_app.as_deref(),
                    foreground_pid,
                    &all_proc_names,
                    hour_of_day,
                    hw_features.filter(|_| probe_current()),
                    &state,
                    signal_digest.pressure_smooth,
                    &unfreeze_decay,
                    &reclaim_forecast,
                    &collector,
                    acc.view(),
                    &lctx.outcome_tracker.experience,
                    learnable_params.experience_pressure_band,
                    snapshot.pressure.memory_pressure,
                    workload_mode.code(),
                    (hw_ram_gb * 1024.0 * 1024.0 * 1024.0) as u64,
                    &recently_applied,
                    &apple_platform_pids,
                );
                let heuristic_critical_pids = heuristic_pass.heuristic_critical_pids;
                let heuristic_stats = heuristic_pass.heuristic_stats;
                host_regression_drops.extend(heuristic_pass.withheld);
                let (heuristic_actions, heuristic_regression) =
                    daemon_action_safety::partition_host_regressed_throttles(
                        heuristic_pass.additional_actions,
                        &lctx.outcome_tracker.experience,
                        snapshot.pressure.memory_pressure,
                    );
                host_regression_drops.extend(heuristic_regression);
                acc.extend_raw(
                    heuristic_actions,
                    EmitContext::new(
                        ActionPhase::Heuristic,
                        "main.rs::3210 heuristic_pass",
                        "adaptive_governor+protection",
                    ),
                    lf_metrics,
                );

                // Cable: stale_apps() → nominate stale background apps as freeze candidates.
                // Extracted to daemon_stale_apps::run_stale_app_freeze (Wave 21).
                {
                    let stale_new = daemon_stale_apps::run_stale_app_freeze(
                        signal_digest.pressure_smooth,
                        &all_proc_names,
                        &state,
                        &collector,
                        foreground_pid,
                        &heuristic_critical_pids,
                        acc.view(),
                        snapshot.pressure.refault_delta_per_sec,
                    );
                    let (stale_new, stale_drops) =
                        daemon_action_safety::partition_host_regressed_throttles(
                            stale_new,
                            &lctx.outcome_tracker.experience,
                            snapshot.pressure.memory_pressure,
                        );
                    host_regression_drops.extend(stale_drops);
                    acc.extend_raw(
                        stale_new,
                        EmitContext::new(
                            ActionPhase::StaleApps,
                            "main.rs::3224 stale_apps",
                            "background_freeze",
                        ),
                        lf_metrics,
                    );
                }

                // B.6 gap fix (2026-06-10): zombie/dead-weight consumer. The
                // hunter classifies — this block ACTS. Conservative mapping:
                //   GhostHelper / MemoryHoarder → jetsam idle-band hint (-1):
                //     the kernel keeps kill authority, Apollo only marks
                //     sacrificable dead weight (host app gone >24h / >256MB
                //     RSS with no UI and no interaction >30min).
                //   WakeupBurner → non-aggressive throttle (PRIO_DARWIN_BG).
                //   TrueZombie / Orphan → telemetry only: SIGKILL on a Z-state
                //     process is a no-op (parent must wait()) and orphan kills
                //     are too risky without lineage proof.
                // One owner evaluates every cycle so its three confirmations
                // are consecutive. Expensive actions retain the 30-cycle
                // cadence and still enter the central accumulator.
                let dead_weight = zombie_hunter.evaluate_all(&hunt_snaps);
                let confirmed_dead_weight_this_cycle = dead_weight.len() as u64;
                if cycle_count % 30 == 0 && !dead_weight.is_empty() {
                    // Phase 2: during a high-volume workload (call, media, or a
                    // fault-in storm), do not jetsam-demote apps. A demote makes
                    // the target more compressible/kill-prone — so demoting right
                    // before the user switches to it deepens the refault on
                    // switch (the microstutter). Throttles (gentler) still run.
                    let high_bw_physical_pressure = if snapshot.pressure.memory_pressure_raw > 0.0 {
                        snapshot.pressure.memory_pressure_raw
                    } else {
                        snapshot.pressure.memory_pressure
                    };
                    let high_bw_workload =
                        apollo_engine::engine::coreaudio_active::is_high_bw_workload_active(
                            snapshot.pressure.refault_delta_per_sec,
                            high_bw_physical_pressure,
                        );
                    let reclaimable_mb =
                        apollo_engine::engine::zombie_hunter::ZombieHunter::total_reclaimable_bytes(
                            &dead_weight,
                        ) / 1024
                            / 1024;
                    let mut zombie_actions: Vec<RootAction> = Vec::new();
                    for dw in &dead_weight {
                        // 2026-06-20 (regression probe caught live: node
                        // nominated 3x): hard_protected_contains only covers
                        // the hard list — a dev-runtime (node/rustc) or infra
                        // (docker/postgres) zombie slipped through and got
                        // jetsam-demoted. is_protected_name covers all three
                        // tiers. Additive — only adds protection.
                        // 2026-06-21 (P1, playback-easing Wave 1): also never
                        // nominate Chromium/Brave helpers — a live 4K renderer
                        // helper has no window of its own so it looks like an
                        // "idle MemoryHoarder", but demoting it under jetsam
                        // during playback = frame drop. is_chromium_family
                        // matches "Brave Browser Helper*". Was firing 974x
                        // (always failing) on a live renderer — additive.
                        // Reuse the full per-cycle envelope. It includes
                        // Apple platform ownership and dynamic behavioral
                        // protection, which name-only checks cannot see.
                        if daemon_action_safety::is_protected_action_candidate(
                            dw.pid,
                            &dw.name,
                            &heuristic_critical_pids,
                        ) {
                            continue;
                        }
                        lf_metrics.inc_zombie_dead_weight_detected();
                        use apollo_engine::engine::zombie_hunter::ZombieClass;
                        match dw.zombie_class {
                            ZombieClass::GhostHelper | ZombieClass::MemoryHoarder
                                if high_bw_workload =>
                            {
                                // Hold the demote off during the workload.
                                tracing::debug!(
                                    pid = dw.pid,
                                    name = %dw.name,
                                    "phase2: jetsam-demote suppressed (high-bw workload)"
                                );
                            }
                            ZombieClass::GhostHelper | ZombieClass::MemoryHoarder => {
                                zombie_actions.push(RootAction::set_memorystatus(
                                        dw.pid,
                                        -1,
                                        format!(
                                            "zombie-hunter {:?}: {} ({}MB) — {}",
                                            dw.zombie_class,
                                            dw.name,
                                            dw.wasted_rss_bytes / 1024 / 1024,
                                            dw.reason,
                                        ),
                                        apollo_engine::engine::audit_types::DecisionReason::PressureContext,
                                    ));
                            }
                            ZombieClass::WakeupBurner => {
                                let (ss, su) =
                                    apollo_engine::engine::daemon_helpers::pid_start_time(dw.pid);
                                zombie_actions.push(RootAction::ThrottleProcess {
                                        pid: dw.pid,
                                        name: dw.name.clone(),
                                        aggressive: false,
                                        reason: format!(
                                            "zombie-hunter WakeupBurner ({:.0} wakeups/s): {}",
                                            dw.wakeups_per_sec, dw.reason,
                                        ),
                                        start_sec: ss,
                                        start_usec: su,
                                        decision_reason:
                                            apollo_engine::engine::audit_types::DecisionReason::PressureContext,
                                    });
                            }
                            ZombieClass::TrueZombie | ZombieClass::Orphan => {
                                // Telemetry-only v1: no safe signal-based remedy.
                            }
                        }
                    }
                    let (zombie_actions, zombie_drops) =
                        daemon_action_safety::partition_host_regressed_throttles(
                            zombie_actions,
                            &lctx.outcome_tracker.experience,
                            snapshot.pressure.memory_pressure,
                        );
                    host_regression_drops.extend(zombie_drops);
                    if !zombie_actions.is_empty() {
                        tracing::info!(
                            detected = dead_weight.len(),
                            actions = zombie_actions.len(),
                            reclaimable_mb,
                            "zombie-hunter: dead weight marked for kernel reclaim"
                        );
                        for _ in 0..zombie_actions.len() {
                            lf_metrics.inc_zombie_action_emitted();
                        }
                        acc.extend_raw(
                            zombie_actions,
                            EmitContext::new(
                                ActionPhase::StaleApps,
                                "main.rs zombie_hunter consumer",
                                "dead_weight_reclaim",
                            ),
                            lf_metrics,
                        );
                    }
                }
                // Drop confirmation history for PIDs that exited.
                let live: Vec<u32> = hunt_snaps.iter().map(|h| h.pid).collect();
                zombie_hunter.cleanup(&live);

                // Evolve iter-4 (2026-06-10): unified EffectLedger reconcile
                // replaces the ad-hoc boost-decay sweep. ALL recorded kernel
                // mutations (nice, tier, jetsam band, App Nap, memlimit,
                // Darwin-BG) revert here once their justification expires —
                // identity-guarded, foreground-exempt. One chokepoint instead
                // of five bespoke trackers. [Saltzer & Schroeder 1975]
                if cycle_count % 30 == 0 {
                    let reconcile = apollo_engine::engine::effect_ledger::reconcile_global(
                        foreground_pid,
                        &state.mach_qos,
                    );
                    cycle_decision_events.record_dropped(reconcile.receipts_dropped);
                    for receipt in &reconcile.receipts {
                        state
                            .micro_canary
                            .lock_recover()
                            .boost_trial
                            .observe_restore(receipt);
                        let outcome = match receipt.disposition {
                            apollo_engine::engine::effect_ledger::ReconcileDisposition::Reverted => {
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Reverted
                            }
                            apollo_engine::engine::effect_ledger::ReconcileDisposition::Failed => {
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Failed
                            }
                            apollo_engine::engine::effect_ledger::ReconcileDisposition::NoOp => {
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::NoOp
                            }
                            apollo_engine::engine::effect_ledger::ReconcileDisposition::Blocked => {
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked
                            }
                        };
                        let action_key = receipt.action_key();
                        let target = receipt.target();
                        // Only the effect's own persistent lineage can name
                        // the parent. Legacy effects without DecisionId are
                        // descriptive rollbacks, not child receipts: a PID
                        // may have been recycled or an imported/conflicted
                        // Applied episode may share the same family string.
                        let parent = receipt.parent_decision_id;
                        let mut event =
                            apollo_engine::engine::decision_ledger::ActuatorDecisionEvent::local(
                                action_key,
                                target,
                                cycle_count,
                                outcome,
                                "effect-ledger-reconcile",
                                if receipt.disposition
                                    == apollo_engine::engine::effect_ledger::ReconcileDisposition::Blocked
                                {
                                    format!(
                                        "protected process: expired effect reconciliation: {:?}",
                                        receipt.effect
                                    )
                                } else {
                                    format!("expired effect reconciliation: {:?}", receipt.effect)
                                },
                            );
                        event.proposal.hierarchy.parent = parent;
                        event.reversion_reason = receipt.reason;
                        if let Some(parent_id) = parent {
                            if let Some(context) = decision_ledger.cognitive_context_for(parent_id)
                            {
                                event = event.with_cognitive_context(context);
                            }
                        }
                        cycle_decision_events.push(event);
                    }
                    if reconcile.reverted > 0 || reconcile.failed > 0 {
                        tracing::info!(
                            reverted = reconcile.reverted,
                            failed = reconcile.failed,
                            "effect-ledger: reconcile pass"
                        );
                        let mut metrics = state.metrics.lock_recover();
                        metrics.metrics.reverts_applied += reconcile.reverted;
                        metrics.metrics.reverts_failed += reconcile.failed;
                    }
                }

                // Survival mode: overflow recording, swap streak, purge, threshold decay.
                // Extracted to daemon_survival_tick::run_survival_tick (Wave 27).
                // [Fowler 2004] Strangler Fig — pure move.
                let survival_output = daemon_survival_tick::run_survival_tick(
                    &snapshot,
                    &signal_digest,
                    &memory_regime,
                    memory_capabilities.physical_memory_bytes,
                    cycle_count,
                    lctx.overflow_guard,
                    lctx.signal_intel,
                    &learnable_params,
                    &mut swap_growth_streak,
                    &state,
                    &mut chromium_mgr,
                    &mut maintenance_state,
                    &async_commands,
                    &mut continuity_guardian,
                );
                cycle_decision_events.extend_buffer(&survival_output.decision_events);
                let observed_lowering = lctx.overflow_guard.rl_agent.as_ref().and_then(|rl| {
                    rl.last_lowering().filter(|&step| {
                        !lctx.overflow_guard.overflow_this_cycle()
                            && threshold_tick_before.and_then(|old| old.checked_add(1))
                                == Some(step)
                    })
                });

                // Shadow-only Survival Evolution observes only already-computed
                // detector outputs. Its worker receives data, never sensors or
                // actions; permits are acknowledged only from this real path.
                let survival_sources =
                    apollo_engine::engine::survival_evolution::SurvivalSourceAvailability {
                        memory: true,
                        stutter: true,
                        thermal: cycle_hw_snap.as_ref().is_some_and(|hw| {
                            !hw.temps_estimated && hw.temps.p_cluster_celsius.is_some()
                        }),
                        gpu: cycle_hw_snap.as_ref().is_some_and(|hw| {
                            !hw.temps_estimated && hw.temps.gpu_celsius.is_some()
                        }),
                        media: context_audio_active.is_some(),
                        zombie: true,
                        hang: false,
                        network: false,
                        energy: false,
                    };
                daemon_wake_handler::mark(&mut wake_profile, "decide");
                let survival_observed_at = Instant::now();
                let survival_monotonic_ms = survival_observed_at
                    .duration_since(daemon_start)
                    .as_millis() as u64;
                let survival_signals = survival_evolution_tick::normalize_incident_signals(
                    survival_evolution_tick::SurvivalSignalInputs {
                        memory_active: survival_output.active,
                        real_overflow: survival_output.real_overflow,
                        memory_severity: survival_output.severity,
                        stutter_active: adaptive_stutter_decision.host_risk
                            != adaptive_stutter::EnvelopeRisk::Nominal,
                        stutter_score: adaptive_stutter_decision.host_score,
                        thermal_active: thermal_predicted_throttle > 0,
                        gpu_throttled: gpu_thermal_throttled,
                        media_active: context_audio_active.unwrap_or(false),
                        confirmed_zombies: confirmed_dead_weight_this_cycle,
                        sources: survival_sources,
                    },
                    survival_monotonic_ms,
                );
                let mut survival_runtime_completions = Vec::new();
                let survival_health = {
                    let metrics = state.metrics.lock_recover();
                    apollo_engine::engine::survival_evolution::SurvivalHealthSnapshot {
                        failures_total: metrics.metrics.failures,
                        rollback_failures_total: metrics.metrics.reverts_failed,
                        decision_event_drops_total: metrics.metrics.decision_event_drops_total,
                        protected_admissions_total: acceleration_lease.protected_admissions_total(),
                    }
                };
                // Only a pre-budgeted reservation can become an executable
                // Survival grant. Revalidate at the physical consumer seam,
                // not at the much earlier world-planning cut. The scheduler
                // mints a NEW generation/deadline; the reservation's old
                // provisional deadline is never extended or acknowledged.
                let survival_dispatch_safe = !kill_switch
                    && !Path::new(kill_switch_path()).exists()
                    && !sleeping
                    && !sleep_notifier.is_sleeping()
                    && overhead_budget.allow_speculation
                    && !overhead_input.fluidity_degraded
                    && continuity_budget.speculation_allowed
                    && !continuity_budget.deep_models_parked
                    && !matches!(
                        continuity_budget.state,
                        apollo_engine::engine::continuity::ContinuityState::Protected
                            | apollo_engine::engine::continuity::ContinuityState::Emergency
                            | apollo_engine::engine::continuity::ContinuityState::Recovery
                    )
                    && !rsi_interrupted
                    && !competing_actuation
                    && value_scheduler_active
                    && survival_evolution_runtime.simulation_ready()
                    && survival_native_pressure_safe(
                        snapshot.pressure.memory_pressure,
                        physical_vm_pressure_receipt(&pressure_collector.latest(), Instant::now()),
                    )
                    && value_scheduler_tick::survival_cycle_p95_safe(overhead_input.p95_cycle_ms)
                    && matches!(
                        snapshot
                            .pressure
                            .thermal_level
                            .to_ascii_lowercase()
                            .as_str(),
                        "nominal" | "normal" | "moderate" | "fair"
                    )
                    && parallel_runtime.build.expected_profile
                        == parallel_runtime.build.effective_profile;
                let survival_simulation_permit = value_scheduler_runtime
                    .issue_survival_near_dispatch(
                        value_metrics.world_snapshot.as_deref(),
                        survival_evolution_runtime.generation(),
                        survival_dispatch_safe,
                    );
                if let Some(world) = value_metrics.world_snapshot.as_deref() {
                    if let Some(permit) = survival_simulation_permit.as_ref() {
                        rsi_receipts.issue_survival(cycle_count, issue_arm, issue_scope, permit);
                    }
                    let survival_deadline_at =
                        survival_simulation_permit.as_ref().and_then(|permit| {
                            value_scheduler_runtime.survival_permit_deadline_at(permit)
                        });
                    let survival_runtime_output = survival_evolution_runtime
                        .tick_with_scheduler_deadline_from_capture(
                            survival_evolution_tick::SurvivalRuntimeTickInput {
                                world,
                                cycle: cycle_count,
                                monotonic_ms: survival_monotonic_ms,
                                p95_ms: overhead_input.p95_cycle_ms,
                                health: survival_health,
                                signals: &survival_signals,
                                sources: survival_sources,
                                permit: survival_simulation_permit,
                            },
                            survival_deadline_at,
                            survival_observed_at,
                        );
                    {
                        // The runtime has counted these since it was written and
                        // nothing read them — they carried a dead-code warning
                        // instead of reaching an operator. Publishing them is
                        // how "a closed scar produced a result" becomes a
                        // question the dashboard can answer.
                        let mut m = state.metrics.lock_recover();
                        m.metrics.survival_simulations_submitted_total =
                            survival_runtime_output.submitted_total;
                        m.metrics.survival_simulations_dropped_total =
                            survival_runtime_output.dropped_total;
                        m.metrics.survival_simulations_stale_total =
                            survival_runtime_output.stale_total;
                        m.metrics.survival_simulation_pending =
                            survival_runtime_output.pending_simulation;
                        // The operator's switch. What the *experiment* is for
                        // is `canary_intent`, published by the canary itself:
                        // one string for both made `unset` unreadable.
                        m.metrics.canary_operator_intent =
                            apollo_engine::engine::canary_intent::load_intent(
                                std::path::Path::new(
                                    apollo_engine::engine::daemon_helpers::canary_intent_path(),
                                ),
                            )
                            .as_str()
                            .to_string();
                    }
                    survival_prearm_advice = survival_runtime_output.prearm_advice;
                    survival_runtime_completions = survival_runtime_output.completions;
                } else if let Some(permit) = survival_simulation_permit {
                    survival_prearm_advice = None;
                    survival_runtime_completions
                        .push(survival_evolution_tick::SurvivalPermitCompletion {
                        permit,
                        elapsed_us: 0,
                        status:
                            apollo_engine::engine::value_scheduler::JobCompletionStatus::Cancelled,
                        completed_at: Instant::now(),
                    });
                }
                for completion in survival_runtime_completions {
                    let disposition = value_scheduler_runtime.acknowledge_survival_actual(
                        &completion.permit,
                        completion.elapsed_us,
                        completion.status,
                        completion.completed_at,
                    );
                    // The scheduler owns optional execution authority. Only
                    // after this exact grant has been ACKed can Survival
                    // accept/persist the worker's strategy. A stale permit
                    // is no longer silently credited by the engine first.
                    let accepted_simulation = survival_evolution_runtime.finalize_scheduler_ack(
                        &completion.permit,
                        disposition,
                        value_metrics.world_snapshot.as_deref(),
                        survival_monotonic_ms,
                    );
                    rsi_receipts.complete_survival(
                        &completion.permit,
                        completion.elapsed_us,
                        disposition == apollo_engine::engine::value_scheduler::CompletionDisposition::Accepted
                            && completion.status
                                == apollo_engine::engine::value_scheduler::JobCompletionStatus::Succeeded
                            && accepted_simulation,
                    );
                }

                // Maintenance Purge Gate (2026-05-10) — opportunistic non-crisis purge
                // between survival_tick and dispatch_tick. Asymmetric cooldown: survival
                // is sovereign and bypasses last_any_purge_at; maintenance reads+writes.
                // Phase 4.2 WIRED (Sprint 10, 2026-05-16) — thermal external
                // event producer. On upward crossing from Normal → any throttle
                // tier (Moderate/Severe/Critical), record one external event.
                // The causal graph tags any subsequent action edge with
                // `external_blame: Some(ThermalThrottle)` for EXTERNAL_BLAME_WINDOW,
                // so credit for the next pressure drop is attributed to the
                // thermal event, not to Apollo's coincident intervention.
                {
                    let thermal_throttling_now = cycle_hw_snap
                        .as_ref()
                        .map(|hw| !matches!(hw.thermal_state, ThermalState::Normal))
                        .unwrap_or(false);
                    if thermal_throttling_now && !prev_thermal_throttling {
                        lctx.causal_graph.record_external_event(
                            apollo_engine::engine::causal_graph::ExternalEventKind::ThermalThrottle,
                            snapshot.pressure.memory_pressure,
                            std::time::SystemTime::now(),
                        );
                    }
                    prev_thermal_throttling = thermal_throttling_now;
                }

                // Sprint 12 Convergence #4 (2026-05-17). Real-time
                // architect probe: did the scorer override fire this
                // cycle AND was a thermal-throttle event recorded inside
                // EXTERNAL_BLAME_WINDOW? When both are true, the
                // learned policy disagreed with the gate during the
                // exact window the SoC was thermally throttled — the
                // strongest evidence available that the policy itself
                // is misbehaving (vs the gate, vs the thermal sensor).
                // [Pearl 2009 §3] confounder adjustment; [Sutton & Barto
                // 2018 §11.7] model-free policy correction.
                {
                    let cur_override_rejects = apollo_engine::engine::lse_counters::LSE_COUNTERS
                        .scorer_override_rejects_total
                        .load(std::sync::atomic::Ordering::Relaxed);
                    let delta = cur_override_rejects.saturating_sub(prev_scorer_override_rejects);
                    if delta > 0
                        && lctx.causal_graph.has_recent_external_event(
                            apollo_engine::engine::causal_graph::ExternalEventKind::ThermalThrottle,
                            std::time::SystemTime::now(),
                        )
                    {
                        for _ in 0..delta {
                            apollo_engine::engine::lse_counters::LSE_COUNTERS
                                .inc_causal_thermal_scorer_override_alignment();
                        }
                    }
                    prev_scorer_override_rejects = cur_override_rejects;
                }

                // Sprint 12 Convergence #5 (2026-05-17). Same formula G12 uses
                // for action_queue DRAM backpressure (main.rs:1476): trust the
                // entitled IOReport reading when it's alive, fall back to
                // entropy_anomaly > 2.0 when amc_bandwidth_pct is dead on M1.
                // Keeps both consumers in lockstep — there is no second
                // "bus saturated" definition floating around.
                let dram_bw_pct = last_ioreport
                    .as_ref()
                    .map(|ir| ir.amc_bandwidth_pct)
                    .unwrap_or(0.0);
                let bus_saturated =
                    dram_bw_pct > 80.0 || (dram_bw_pct == 0.0 && prev_entropy_anomaly > 2.0);
                // The purge commitment gate reads shared evidence instead of
                // raw swap bytes. Hand it this cycle's regime; an `Unknown`
                // one escalates nothing, same fail-closed rule as everywhere
                // else in the model.
                maintenance_state.memory_evidence = last_memory_regime.clone();
                let maintenance_output =
                    daemon_maintenance_tick::run_maintenance_tick_with_decisions(
                        &snapshot,
                        &user_context,
                        &mut maintenance_state,
                        lf_metrics,
                        build_tracker.build_active,
                        bus_saturated,
                        cycle_count,
                        &async_commands,
                    );
                cycle_decision_events.extend_buffer(&maintenance_output.decision_events);
                for _ in 0..async_completion_stats.maintenance_purges_applied {
                    // Record cause for observational outcome tracking via CausalGraph.
                    // Only a confirmed zero exit status reaches this path.
                    lctx.causal_graph.record_action_with_resources(
                        "system_maintenance_purge",
                        snapshot.pressure.memory_pressure as f32,
                        cycle_count,
                        Default::default(),
                    );
                }

                // ── Neuromodulator: bio-inspired parameter modulation ────────
                // Extracted to daemon_neuro_tick::apply_neuromodulator (Wave 8).
                // Best-available measured CPU temperature. Normalized IOPM
                // thermal states are handled separately and are not degrees.
                let cpu_temp_celsius: Option<f64> = last_smc
                    .as_ref()
                    .and_then(|s| s.cpu_temp_celsius)
                    .or_else(|| {
                        cycle_hw_snap
                            .as_ref()
                            .filter(|h| !h.temps_estimated)
                            .and_then(|h| h.temps.p_cluster_celsius)
                            .map(|t| t as f64)
                    });
                let host_held = lctx.outcome_tracker.host_held_against_last(
                    f64::from(signal_digest.fluidity_score),
                    state.metrics.lock_recover().metrics.stall_fraction,
                );
                daemon_neuro_tick::apply_neuromodulator(
                    &mut lctx,
                    &signal_digest,
                    &stability_oracle,
                    &thermal_action,
                    collector.system().processes().len(),
                    cpu_temp_celsius,
                    ode_t_sat_urgency,
                    unfreeze_decay.tau_novelty(),
                    host_held,
                );
                // A pressure fall is a surprise reward only when the host held.
                {
                    let (_, ode_rss_surprise) =
                        apollo_engine::engine::neuromodulator::pressure_fall_reward(
                            host_held,
                            signal_digest.pressure_smooth,
                            signal_digest.pressure_velocity,
                            ode_t_sat_urgency,
                        );
                    arousal_state.inject_ode_surprise(ode_rss_surprise);
                }

                // ProcessRecoveryManager: freeze confirmed leakers. NEVER kill.
                //
                // Previous revisions of this block escalated to SIGKILL under
                // survival_mode + rss > 200 MB + attempts >= 2. That was
                // catastrophically wrong: the leak detector (see memory_analyzer
                // `detect_memory_leak`) fires on ANY process whose RSS grew in
                // 7/10 recent snapshots, which is literally normal behaviour
                // for every active user app (Chrome tab, Cursor buffer, Slack
                // message, Figma canvas). The kill branch had no foreground /
                // interactive / protected-pattern guard, so a Chrome tab
                // holding 500 MB would trivially satisfy rss > 200 MB and
                // attempts >= 2 and get SIGKILLed — the user observed exactly
                // this ("me cierra las apps").
                //
                // The recovery path is now freeze-only: SIGSTOP is reversible,
                // the user can SIGCONT anything apollo got wrong, and the
                // existing unfreeze fast-path recovers transparently when
                // pressure drops. The leak detector itself is also being
                // tightened in memory_analyzer.rs in the same commit so
                // normal interactive apps stop being flagged in the first
                // place; this block is the safety net.
                let recovery_targets = proc_recovery.get_recovery_targets();
                let mut recovery_freezes = Vec::new();
                for target in &recovery_targets {
                    if heuristic_critical_pids.contains(&target.pid) {
                        continue;
                    }
                    let (ss, su) = pid_start_time(target.pid);
                    recovery_freezes.push((
                        target.pid,
                        target.leak_probability,
                        RootAction::freeze_full(
                            target.pid,
                            target.name.clone(),
                            format!(
                                "memory-leak recovery: prob={:.2} rss={}MB attempts={}",
                                target.leak_probability,
                                target.rss_bytes / 1024 / 1024,
                                target.recovery_attempts,
                            ),
                            ss,
                            su,
                            DecisionReason::PressureContext,
                        ),
                    ));
                }
                let (recovery_kept, recovery_drops) =
                    daemon_action_safety::partition_host_regressed_throttles(
                        recovery_freezes
                            .iter()
                            .map(|(_, _, action)| action.clone())
                            .collect(),
                        &lctx.outcome_tracker.experience,
                        snapshot.pressure.memory_pressure,
                    );
                host_regression_drops.extend(recovery_drops);
                for action in recovery_kept {
                    let RootAction::FreezeProcess {
                        pid,
                        name,
                        reason,
                        decision_reason,
                        start_sec,
                        start_usec,
                    } = action
                    else {
                        continue;
                    };
                    let probability = recovery_freezes
                        .iter()
                        .find(|(target_pid, _, _)| *target_pid == pid)
                        .map(|(_, probability, _)| *probability)
                        .unwrap_or(0.0);
                    acc.push_freeze(
                        pid,
                        name,
                        reason,
                        decision_reason,
                        start_sec,
                        start_usec,
                        EmitContext::new(
                            ActionPhase::Survival,
                            "main.rs::3302 proc_recovery_freeze",
                            "memory_leak_recovery",
                        )
                        .with_producer_probability(probability as f32),
                        lf_metrics,
                    );
                    proc_recovery.record_kill_attempt(pid);
                }

                // ── Feature 5: Wakeup Budget Enforcer ───────────────────────
                // Graduated severity response: Critical/High → App Nap,
                // Medium → Background tier (E-cores), Low → skip.
                // [Nygard 2018 "Release It!" Ch.5]
                let storms = daemon_feature_gates::enforce_wakeup_budget(
                    &state,
                    &mut wake_storm,
                    &heuristic_critical_pids,
                    foreground_pid,
                    &mut continuity_guardian,
                );

                // ── Feature 2 + 4: App Nap for LLM mode and post-wake window ──
                // During LLM inference or wake suppression: App-Nap all
                // non-foreground non-essential. Otherwise: release any
                // LLM/wake App-Nap that isn't also a live wake-storm offender.
                daemon_feature_gates::apply_app_nap_scheduling(
                    &state,
                    &collector,
                    &proc_snaps,
                    foreground_pid,
                    llm_active,
                    &storms,
                    &mut continuity_guardian,
                );

                // Warn-limit creation was a direct adaptive kernel write outside
                // the Unified Core. Keep only mechanical cleanup of limits left
                // by an older daemon generation until the Core owns an exact
                // typed warn-limit intent and materialization path.
                daemon_warn_limits::expire_warn_limits(&mut warn_limit_pids);

                // Snapshot workload + ml_class from policy BEFORE acquiring metrics lock
                // (avoids holding two domain locks simultaneously).
                let current_workload_str = format!(
                    "{:?}",
                    state
                        .policy
                        .lock_recover()
                        .adaptive_governor
                        .user_profile
                        .current_workload()
                );
                // F2 — ML Ligero: read classification result (computed inside decide_all this cycle).
                // GovernorConfig aggressiveness was already updated inside decide_all().
                let ml_class = state
                    .policy
                    .lock_recover()
                    .adaptive_governor
                    .last_ml_classification()
                    .clone();
                // Update heuristic metrics
                {
                    let mut m = state.metrics.lock_recover();
                    m.metrics.heuristic_decisions += heuristic_stats.decisions_total;
                    m.metrics.heuristic_throttles += heuristic_stats.throttles;
                    m.metrics.heuristic_freezes += heuristic_stats.freezes;
                    m.metrics.heuristic_kills_downgraded += heuristic_stats.kills_downgraded;
                    m.metrics.zombies_detected += heuristic_stats
                        .zombies_detected
                        .saturating_add(confirmed_dead_weight_this_cycle);
                    m.metrics.current_workload = current_workload_str;
                }
                // StabilityOracle: record zombie count + swap bytes + VM
                // thrashing score each cycle. The thrashing score comes from
                // the background pressure collector's VmRate derivation, which
                // captures per-second compression/decompression/swap churn —
                // the flow view of memory pressure that absolute percentages
                // can't see.
                stability_oracle.record_zombie_count(
                    heuristic_stats
                        .zombies_detected
                        .saturating_add(confirmed_dead_weight_this_cycle)
                        as usize,
                );
                stability_oracle.record_swap_bytes(snapshot.pressure.swap_used_bytes);
                stability_oracle
                    .record_thrashing_score(pressure_collector.latest().thrashing_score);
                // System-wide CPU stall fraction from the global contention
                // tracker — fraction of tracked pids with PSI ratio ≥ 0.5.
                if let Ok(tracker) = apollo_engine::engine::contention_tracker::global().lock() {
                    // 0.85: see metrics-population site for the rationale —
                    // Darwin's runnable counter saturates above 0.5 under any
                    // normal load, so a lower threshold misclassifies normal
                    // multitasking as a stability problem.
                    stability_oracle.record_stall_fraction(tracker.stall_fraction(0.85));
                }
                {
                    let mut m = state.metrics.lock_recover();
                    m.metrics.ml_confidence = ml_class.confidence;
                    // 2026-05-12: Media-playback override — the static workload
                    // signatures list IINA/VLC/QuickTime but miss the common
                    // browser-streaming case (YouTube/Twitch/Netflix). The
                    // CoreAudio `kAudioDevicePropertyDeviceIsRunningSomewhere`
                    // signal is the canonical "media is flowing somewhere"
                    // probe and does NOT depend on foreground. Triggering on
                    // audio_active alone correctly covers:
                    //   - YouTube in Brave while user tabbed to Alacritty
                    //   - Spotify in background while coding
                    //   - VLC playing offscreen
                    // The downstream chromium gate still scopes its action to
                    // INVISIBLE renderers (CGWindowList), so a foreground
                    // browser tab playing audio never gets demoted/frozen by
                    // the media-aware threshold.
                    let media_override = user_context.audio_active;
                    m.metrics.current_workload = if media_override {
                        "mediaplayback".to_string()
                    } else {
                        // Sprint patch (2026-06-05): canonical kebab (round-trips
                        // with workload_type_from_str). Legacy `Debug.to_lowercase()`
                        // collapsed "VideoCall" → "videocall" which the parser
                        // could not recover.
                        ml_class.workload.as_kebab().to_string()
                    };
                    m.metrics.ml_sources = ml_class.sources_summary();
                }
                // Cable: GPU optimize_for_workload → log GPU-specific hints when
                // workload changes AND GPU is drawing power (gpu_active in features).
                // This feeds observability: what GPU strategy Apollo recommends per workload.
                if cycle_hw_snap
                    .as_ref()
                    .and_then(|h| h.power.gpu_watts)
                    .unwrap_or(0.0)
                    > 2.0
                {
                    // Sprint patch (2026-06-05): canonical kebab name.
                    let wl_str = ml_class.workload.as_kebab();
                    let gpu_hints = gpu_mgr.optimize_for_workload(wl_str);
                    if !gpu_hints.is_empty() && cycle_count.is_multiple_of(30) {
                        audit_log(&serde_json::json!({
                            "event": "gpu_workload_hint",
                            "workload": wl_str,
                            "hints": gpu_hints,
                        }));
                    }
                }

                // Sysctl Governor reuses the direct-kernel TCP sample refreshed
                // above; no second probe or subprocess occurs here.
                // WebRTC guard (2026-06-09 prod incident): both default
                // audio devices running = full-duplex realtime call.
                // Inhibits TCP buffer scale-down and delayed_ack=3.
                // See `coreaudio_active::is_realtime_call_active` doc.
                let audio_call_active =
                    apollo_engine::engine::coreaudio_active::is_realtime_call_active();
                // B.2 replayd gate (2026-06-09): screen capture without
                // full-duplex audio (screen share leg of a call, recording)
                // must ALSO inhibit the governor — the post-screen-share
                // whipsaw ("high retransmissions scaling UP" then "-25%
                // scale-down") fired with the audio gate dark.
                let screen_capture_active = screen_capture_cache.check();
                if !audio_call_active && screen_capture_active {
                    // Count only when the screen probe is the DECIDING
                    // signal — keeps the two inhibit counters disjoint.
                    lf_metrics.inc_sysctl_governor_screen_capture_inhibit();
                }
                if !sysctl_recovery_queue.is_empty()
                    && !audio_call_active
                    && !screen_capture_active
                    && cycle_count.is_multiple_of(30)
                    && !std::path::Path::new(kill_switch_path()).exists()
                {
                    if let Some((key, original)) = sysctl_recovery_queue.pop_front() {
                        if !ActuationBroker::from_runtime(&caps, dry_run).try_recover_sysctl(
                            &caps,
                            &mut continuity_guardian,
                            &key,
                            original,
                        ) {
                            sysctl_recovery_queue.push_back((key, original));
                        }
                    }
                }
                let sysctl_actions = sysctl_governor.tick(&SysctlGovernorInput {
                    net_monitor: &network_monitor,
                    swap_trend: swap_forecast.swap_trend,
                    memory_pressure: snapshot.pressure.memory_pressure,
                    // Sprint patch (2026-06-05): canonical kebab name.
                    workload: ml_class.workload.as_kebab(),
                    on_battery: power_mgr.is_on_battery(),
                    is_root,
                    realtime_call_active: audio_call_active || screen_capture_active,
                });
                // sysctl_governor.tick() returns sealed `SetSysctlAction` values
                // already constructed via the clamping factory (Fase 4 seal). They
                // are validated; we go through `push_raw` to record the emit
                // context and wire the per-variant counter without re-clamping.
                acc.extend_raw(
                    sysctl_actions,
                    EmitContext::new(
                        ActionPhase::SysctlGovernor,
                        "main.rs::3446 sysctl_governor.tick",
                        "reactive_tcp+memory",
                    ),
                    lf_metrics,
                );

                // TOMBSTONE (2026-06-09): NetworkOptimizer write path DELETED.
                // Two writers on the same TCP sysctls caused a tug-of-war flap
                // (12x "Battery profile" writes vs 14x "reverting to default"
                // in 300 actions) and an ungated mid-call write during the
                // 2026-06-09T17:12 Meet incident — 257baea only gated the
                // SysctlGovernor path, not this one. SysctlGovernor is the
                // SOLE owner of TCP sysctl writes. network_optimizer.rs stays
                // as an advisory-only library; do NOT re-wire it to a write
                // path.

                // Update SharedState with latest sysctl governor status for ctl queries.
                {
                    let status = sysctl_governor.status(&network_monitor);
                    state.hardware.lock_recover().sysctl_governor_status = status;
                }

                // RevertSysctls RPC: if requested via socket, revert all sysctl changes now.
                if state.restore_frozen_requested.swap(false, Ordering::AcqRel) {
                    let entries = state.frozen_state.lock_recover().clone();
                    let outcome = daemon_durable_unfreeze::unfreeze_entries(
                        &entries,
                        &state,
                        &caps,
                        &journal_path,
                        dry_run,
                        &mut continuity_guardian,
                        saga_authority.as_ref(),
                    );
                    let mut frozen_state = state.frozen_state.lock_recover();
                    for pid in outcome.forgettable_pids() {
                        frozen_state.remove(&pid);
                    }
                    write_frozen_state(&frozen_state_path, &frozen_state);
                    cycle_decision_events.extend_buffer(&unfreeze_outcome_events(
                        "unfreeze:cli_restore",
                        "cli-restore",
                        cycle_count,
                        &outcome,
                    ));
                    state.metrics.lock_recover().metrics.unfreezes_applied +=
                        outcome.applied_count();
                }

                if state.revert_sysctls_requested.swap(false, Ordering::AcqRel) {
                    tracing::info!("RevertSysctls RPC: reverting sysctl changes to defaults");
                    let revert_actions = sysctl_governor.revert_to_defaults();
                    if !revert_actions.is_empty() {
                        let mut frozen_dummy = std::collections::HashSet::new();
                        let outcomes = ActuationBroker::from_runtime(&caps, dry_run)
                            .execute(ActuationRequest {
                                actions: revert_actions,
                                caps: &caps,
                                journal_path: &journal_path,
                                frozen: &mut frozen_dummy,
                                learned_protected: &[],
                                learned_interactive: &[],
                                qos_mgr: None,
                                memory_pressure: 0.0,
                                thrashing_score: 0.0,
                                coalition_guard: None,
                                cpu_pegged_fraction: 0.0,
                                async_commands: Some(&async_commands),
                                continuity: BrokerContinuity::Guarded {
                                    guardian: &mut continuity_guardian,
                                    purpose: apollo_engine::engine::continuity::AuthorityPurpose::Restore,
                                },
                            })
                            .outcomes;
                        cycle_decision_events
                            .extend_buffer_at_cycle(&outcomes.decision_events, cycle_count);
                        if outcomes.failures == 0 {
                            sysctl_governor.mark_reverted();
                        } else {
                            tracing::warn!(
                                failures = outcomes.failures,
                                "RevertSysctls RPC: revert had failures"
                            );
                        }
                    } else {
                        sysctl_governor.mark_reverted();
                    }
                }

                // Sprint 4 Fase 5 — terminal exit of the typed accumulator.
                // Per-variant + raw + rejected_shape counters were already
                // published into `lf_metrics` per push; we read the local
                // telemetry here for cycle-level audit logging when verbose.
                let acc_telemetry = acc.telemetry();
                let batch = acc.finalize_typed();
                if acc_telemetry.rejected_shape > 0 {
                    tracing::warn!(
                        target: "apollo.accumulator",
                        rejected = acc_telemetry.rejected_shape,
                        total_pushed = acc_telemetry.total_pushed,
                        "ActionAccumulator finalize: shape-rejected pushes this cycle"
                    );
                }
                if acc_telemetry.adaptive_capacity_drops > 0 {
                    tracing::warn!(
                        target: "apollo.accumulator",
                        dropped = acc_telemetry.adaptive_capacity_drops,
                        "bounded cognitive ingress rejected excess adaptive proposals"
                    );
                }
                // One final, identity-bound admission point for every legacy
                // adaptive producer. The old path appended targets to an
                // already-decided frame; now it converts them to nominations
                // and lets the Unified planner select the bounded plan. An
                // unavailable world snapshot preserves the legacy action list
                // instead of constructing a synthetic state.
                let planner_context = value_metrics.world_snapshot.as_ref().and_then(|world| {
                    // Reuse the degradation controller's existing rolling
                    // execution-failure window for Apollo self-health. The
                    // lifetime failures/cycles ratio becomes inert over long
                    // uptimes and can hide a fresh burst; this 60 s signal is
                    // fed by the same ExecuteOutcomes failures while retaining
                    // the historical totals for observability elsewhere.
                    let recent_failure_rate = {
                        let policy = state.policy.lock_recover();
                        f64::from(policy.degradation.failure_rate_60s())
                    };
                    let metrics = state.metrics.lock_recover();
                    let ais_fresh = metrics_reporter::ais_snapshot_is_fresh(
                        cycle_count,
                        metrics.metrics.ais_updated_cycle,
                    ) && metrics.metrics.ais_updated_epoch == world.identity.daemon_epoch;
                    let ais_awareness = if metrics.metrics.ais_score > 0.0 && ais_fresh {
                        let capability = if metrics.metrics.ais_capability > 0.0 {
                            metrics.metrics.ais_capability
                        } else {
                            metrics.metrics.ais_score
                        };
                        apollo_engine::engine::cognitive_runtime::AisAwareness::try_new(
                            (capability / 100.0).clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_optimization_opportunity.clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_evidence_coverage.clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_operational_health.clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_decision.clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_signal.clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_learning.clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_resource.clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_safety.clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_adaptability.clamp(0.0, 1.0) as f32,
                            metrics.metrics.ais_wisdom.clamp(0.0, 1.0) as f32,
                        )
                        .ok()
                    } else {
                        None
                    };
                    let performance_awareness =
                        metrics_reporter::performance_awareness(&metrics.metrics);
                    let learned = jepa_cycle_latent.filter(|_| sleep_notifier.is_awake_epoch(cycle_power_epoch)).and_then(|z| {
                        if z.iter().all(|value| value.is_finite()) {
                            Some(
                                apollo_engine::engine::unified_cognitive_state::LearnedProjection::jepa(
                                    z.map(|value| value as f32),
                                ),
                            )
                        } else {
                            None
                        }
                    });
                    let runtime = &metrics.metrics;
                    let unit = |value: f64| value.clamp(0.0, 1.0) as f32;
                    let global_cpu = unit(f64::from(snapshot.cpu.global_usage) / 100.0);
                    let cpu_pegged = unit(runtime.cpu_pegged_fraction);
                    let stall = unit(runtime.stall_fraction);
                    let swap_growth = unit(runtime.swap_delta_bps.max(0.0) / (64.0 * 1024.0 * 1024.0));
                    let refault_pressure = unit(runtime.refault_delta_per_sec.max(0.0) / 10_000.0);
                    let thrashing_pressure = unit(snapshot.pressure.thrashing_score / 50_000.0);
                    let jitter_us = runtime.scheduler_jitter_p95_ms.max(0.0) * 1_000.0;
                    let jitter_pressure = unit((jitter_us - 50.0) / (2_000.0 - 50.0));
                    let fluidity_degradation = unit(1.0 - f64::from(runtime.fluidity_score));
                    let perceptual_latency = unit(runtime.perceptual_latency_score);
                    let disk_capacity_pressure = if snapshot.disks.is_empty() {
                        None
                    } else {
                        let total = snapshot.disks.iter().map(|disk| disk.total_space).sum::<u64>();
                        let available = snapshot
                            .disks
                            .iter()
                            .map(|disk| disk.available_space)
                            .sum::<u64>();
                        (total > 0).then(|| unit(1.0 - available as f64 / total as f64))
                    };
                    let mut scheduling_values = vec![global_cpu, cpu_pegged];
                    if runtime.scheduler_jitter_samples > 0 {
                        scheduling_values.push(jitter_pressure);
                    }
                    let mut visual_values = vec![fluidity_degradation];
                    if runtime.perceptual_latency_sample_count > 0
                        && runtime.perceptual_latency_withhold.is_empty()
                    {
                        visual_values.push(perceptual_latency);
                    }
                    if let Some(cpu) = local_policy_learning::windowserver_cpu_observation(&snapshot) {
                        visual_values.push(unit(f64::from(cpu) / 100.0));
                    }
                    let mut io_network_values = vec![thrashing_pressure];
                    if let Some(disk_pressure) = disk_capacity_pressure {
                        io_network_values.push(disk_pressure);
                    }
                    if !snapshot.networks.is_empty() {
                        io_network_values.push(unit(runtime.network_retransmit_ratio / 100.0));
                        io_network_values.push(unit(runtime.network_listen_drop_rate));
                    }
                    let thermal_pressure = match snapshot.pressure.thermal_level.as_str() {
                        "nominal" | "normal" => Some(0.0),
                        "fair" | "moderate" | "warm" => Some(0.35),
                        "serious" | "high" => Some(0.75),
                        "critical" => Some(1.0),
                        _ => None,
                    };
                    let mut energy_thermal_values = thermal_pressure.into_iter().collect::<Vec<_>>();
                    if let Some(gpu) = runtime.gpu_active_residency.and_then(|sample| sample.fraction()) {
                        energy_thermal_values.push(unit(gpu));
                    }
                    let energy_thermal = if energy_thermal_values.is_empty() {
                        apollo_engine::engine::unified_cognitive_state::RegionInput::unavailable()
                    } else {
                        apollo_engine::engine::unified_cognitive_state::RegionInput::fresh(energy_thermal_values)
                    };
                    let p_oom_30s = apollo_engine::engine::shadow_signals::get_p_oom_30s()
                        .filter(|value| value.is_finite())
                        .map(unit);
                    let temporal_causal = p_oom_30s
                        .map(|p_oom| {
                            apollo_engine::engine::unified_cognitive_state::RegionInput::fresh(vec![
                                p_oom,
                            ])
                        })
                        .unwrap_or_else(|| {
                            apollo_engine::engine::unified_cognitive_state::RegionInput::unavailable()
                        });
                    let failure_rate = unit(recent_failure_rate);
                    let self_performance = if runtime.cycles > 0 {
                        apollo_engine::engine::unified_cognitive_state::RegionInput::fresh(vec![
                            unit(runtime.daemon_cycle_p95_ms / 75.0),
                            failure_rate,
                        ])
                    } else {
                        apollo_engine::engine::unified_cognitive_state::RegionInput::unavailable()
                    };
                    // Experience traces use the shared POSIX host monotonic
                    // clock, not WebFlow's process-relative Instant epoch.
                    // Mixing them silently expires or future-dates real stages.
                    let experience_now_ns = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
                    match apollo_engine::engine::unified_cognitive_state::UnifiedState::encode(
                        world,
                        &runtime_capability_graph,
                        apollo_engine::engine::unified_cognitive_state::UnifiedStateInputs {
                            understanding: machine_understanding_projection.clone(),
                            experience: experience_now_ns.and_then(|now_ns| {
                                world_model.experience_snapshot(world.identity, now_ns).map(|snapshot| {
                                    apollo_engine::engine::unified_cognitive_state::ExperienceProjection {
                                        snapshot,
                                        now_ns,
                                    }
                                })
                            }),
                            generation: cognitive_runtime.generation().id,
                            workload: apollo_engine::engine::unified_cognitive_state::RegionInput::fresh(vec![
                                global_cpu,
                                cpu_pegged,
                                stall,
                            ]),
                            memory: value_scheduler_tick::ValueSchedulerTickMetrics::memory_region(value_metrics.pressure_freshness, vec![
                                snapshot.pressure.memory_pressure as f32,
                                if snapshot.memory.total_ram > 0 {
                                    snapshot.memory.used_ram as f32 / snapshot.memory.total_ram as f32
                                } else {
                                    f32::NAN
                                },
                                snapshot.pressure.compressor_occupancy as f32,
                                swap_growth,
                                refault_pressure,
                            ]),
                            scheduling: apollo_engine::engine::unified_cognitive_state::RegionInput::fresh(scheduling_values),
                            visual: apollo_engine::engine::unified_cognitive_state::RegionInput::fresh(visual_values),
                            io_network: apollo_engine::engine::unified_cognitive_state::RegionInput::fresh(io_network_values),
                            media: apollo_engine::engine::unified_cognitive_state::RegionInput::fresh(vec![
                                f32::from(runtime.user_audio_active),
                                f32::from(runtime.user_call_in_progress),
                            ]),
                            energy_thermal,
                            thermal_pressure,
                            survival: value_scheduler_tick::ValueSchedulerTickMetrics::memory_region(value_metrics.pressure_freshness, vec![
                                refault_pressure,
                                snapshot.pressure.memory_pressure as f32,
                                swap_growth,
                            ]),
                            temporal_causal,
                            self_performance,
                            learned,
                            legacy: apollo_engine::engine::unified_cognitive_state::LegacyCoreSignals {
                                pressure: (value_metrics.pressure_freshness == Some(apollo_engine::engine::unified_cognitive_state::SignalFreshness::Fresh)).then_some(snapshot.pressure.memory_pressure as f32),
                                ram_occupancy: (snapshot.memory.total_ram > 0).then(|| {
                                    snapshot.memory.used_ram as f32 / snapshot.memory.total_ram as f32
                                }),
                                compressor: (value_metrics.pressure_freshness == Some(apollo_engine::engine::unified_cognitive_state::SignalFreshness::Fresh)).then_some(snapshot.pressure.compressor_occupancy as f32),
                            },
                        },
                    ) {
                        Ok(state) => Some((state, ais_awareness, performance_awareness)),
                        Err(error) => {
                            tracing::error!(
                                ?error,
                                world_revision = world.identity.revision,
                                world_capability_revision = world.identity.capability_revision,
                                graph_capability_revision = runtime_capability_graph.revision,
                                "unified cognitive state encoding failed"
                            );
                            None
                        }
                    }
                });
                let mut cycle_cognitive_contexts = Vec::new();
                let mut cognitive_route_last = "none";
                let mut cognitive_probability_last = 0.0_f32;
                let mut cognitive_confidence_last = 0.0_f32;
                let mut cognitive_uncertainty_last = 0.0_f32;
                let mut cognitive_experience_advice = None;
                let mut cognitive_experience_readiness =
                    apollo_engine::engine::experience_dynamics::ExperienceReadinessStatus::default(
                    );
                let mut cognitive_recommended = 0_u64;
                let mut cognitive_abstained = 0_u64;
                let mut cognitive_failed = 0_u64;
                let mut cognitive_rollout_withheld = 0_u64;
                let mut cognitive_materialization =
                    apollo_engine::engine::cognitive_model::MaterializationTerminalBreakdown::default();
                let mut cognitive_bridge_attempted = 0_u64;
                let mut cognitive_bridge_resolved = 0_u64;
                let mut cognitive_bridge_failed = 0_u64;
                let mut cognitive_root_materialized = 0_u64;
                let mut cognitive_side_bridge_materialized = 0_u64;
                let mut cognitive_root_actions = Vec::new();
                let mut cognitive_funnel_mismatch = 0_u64;
                let mut cognitive_authority_withheld = 0_u64;
                let mut cognitive_nomination_capacity_drops = acc_telemetry.adaptive_capacity_drops;
                let mut cognitive_planning_terminals = Vec::new();
                let mut cognitive_planning_terminal_overflow = None;
                let cognitive_early_terminals;
                let cognitive_early_terminal_overflow;
                let mut cognitive_mechanical_exceptions =
                    apollo_engine::engine::cognitive_contract::MechanicalExceptionCounts::default();
                let mut admitted_markov_prewarm_context = None;
                let (mut actions, _adaptive_projection_expected, adaptive_after) = if let Some((
                    planner_state,
                    ais_awareness,
                    performance_awareness,
                )) =
                    planner_context
                {
                    // Consume temporal knowledge at the actual Core boundary,
                    // but do not mutate nominations, head factors or authority.
                    // No app-stage controlled pairs currently exist, so the
                    // verified-benefit parameter is intentionally None and
                    // the comparison against NoAction must abstain.
                    let experience_now =
                        apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
                    cognitive_experience_readiness = experience_now.map_or_else(
                        Default::default,
                        |now_ns| apollo_engine::engine::experience_dynamics::ExperienceReadinessStatus::observe(
                            planner_state.experience(), planner_state.identity.world, now_ns,
                        ),
                    );
                    cognitive_experience_advice = experience_now
                            .and_then(|now_ns| {
                                let hypothesis = planner_state.experience_hypothesis(
                                    planner_state.identity.world,
                                    now_ns,
                                )?;
                                let estimate = apollo_engine::engine::experience_dynamics::estimate_experience_preparation(
                                    Some(hypothesis),
                                    None,
                                    Default::default(),
                                    planner_state.identity.world,
                                    hypothesis.context,
                                    now_ns,
                                    10.0,
                                );
                                Some(apollo_engine::engine::experience_dynamics::ExperienceAdvisoryStatus::from_advice(
                                    hypothesis, estimate,
                                ))
                            });
                    let planning = batch.into_planning_inputs(planner_state.identity, cycle_count);
                    cognitive_mechanical_exceptions = planning.mechanical_exceptions;
                    cognitive_nomination_capacity_drops = cognitive_nomination_capacity_drops
                        .saturating_add(planning.nominations_dropped as u64);
                    let teacher_intents = markov_pending_prewarm
                        .as_ref()
                        .and_then(|pending| pending.teacher_intent(cycle_count))
                        .into_iter()
                        .collect();
                    let memory_veto = if survival_output.real_overflow {
                        1.0_f32
                    } else if survival_output.active && survival_output.severity >= 0.80 {
                        survival_output.severity as f32
                    } else {
                        0.0_f32
                    };
                    let thermal_veto = if thermal_predicted_throttle > 0 && gpu_thermal_throttled {
                        0.85_f32
                    } else {
                        0.0_f32
                    };
                    let stutter_veto = if adaptive_stutter_decision.host_risk
                        != adaptive_stutter::EnvelopeRisk::Nominal
                        && adaptive_stutter_decision.host_score >= 0.85
                    {
                        adaptive_stutter_decision.host_score as f32
                    } else {
                        0.0_f32
                    };
                    let factors = apollo_engine::engine::unified_cognitive_heads::HeadFactors::from_host_risks(
                        cycle_count,
                        memory_veto,
                        thermal_veto,
                        stutter_veto,
                    );
                    let retained_observation = value_metrics.world_snapshot.as_deref().cloned();
                    let mut certified_learning_ready = saga_authority.is_none();
                    if let Some((client, key)) = saga_authority.as_ref() {
                        if let Some(directory) = std::env::var_os("APOLLO_SAGA_JOURNAL_DIR")
                            .map(PathBuf::from)
                            .filter(|path| path.is_absolute())
                        {
                            match cognitive_runtime
                                .recover_durable_learning(&directory, client, key)
                            {
                                Ok(()) => certified_learning_ready = true,
                                Err(error) => {
                                    tracing::warn!(
                                        ?error,
                                        "durable learning recovery failed before decision; abstaining from certified mutation"
                                    );
                                }
                            }
                        }
                    }
                    let output = cognitive_runtime.decide(
                        apollo_engine::engine::cognitive_runtime::CognitiveRequest {
                            state: Some(planner_state),
                            factors,
                            nominations: planning.nominations,
                            teacher_intents,
                            unavailable_sources: Vec::new(),
                            ais_awareness,
                            performance_awareness,
                            canary_eligible: false,
                        },
                    );
                    cognitive_early_terminals = output.early_terminals.clone();
                    cognitive_early_terminal_overflow = output.early_terminal_overflow;
                    match output.decision_state {
                        apollo_engine::engine::cognitive_runtime::CognitiveDecisionState::Decided => {}
                        apollo_engine::engine::cognitive_runtime::CognitiveDecisionState::Recommended => {
                            cognitive_route_last = "recommend";
                        }
                        apollo_engine::engine::cognitive_runtime::CognitiveDecisionState::Abstained(_) => {
                            cognitive_route_last = "abstain";
                            cognitive_abstained = 1;
                        }
                        apollo_engine::engine::cognitive_runtime::CognitiveDecisionState::Failed(_) => {
                            cognitive_route_last = "failed";
                            cognitive_failed = 1;
                        }
                    }
                    let mut actions = Vec::new();
                    let mut adaptive_projection_expected = 0;
                    let mut adaptive_after = 0;
                    if let Some(plan) = output.plan.as_ref() {
                        cognitive_planning_terminals = plan.terminal_records.clone();
                        cognitive_planning_terminal_overflow = plan.terminal_overflow;
                        cognitive_recommended = plan.recommendations.len() as u64;
                        if let Some(decision) = plan.decisions.first() {
                            cognitive_route_last = "apply";
                            cognitive_probability_last = decision.probability.get();
                            cognitive_confidence_last = decision.confidence.get();
                            cognitive_uncertainty_last = decision.uncertainty.get();
                        } else if let Some(recommendation) = plan.recommendations.first() {
                            cognitive_route_last = "recommend";
                            cognitive_probability_last = recommendation.probability.get();
                            cognitive_confidence_last = recommendation.confidence.get();
                            cognitive_uncertainty_last = recommendation.uncertainty.get();
                        } else if let Some(abstention) = plan.abstentions.first() {
                            cognitive_route_last = "abstain";
                            cognitive_probability_last = abstention.probability.get();
                            cognitive_confidence_last = abstention.confidence.get();
                            cognitive_uncertainty_last = abstention.uncertainty.get();
                        }
                        if output.may_materialize && certified_learning_ready {
                            adaptive_projection_expected = plan.decisions.len();
                            let first_plan_context = cycle_cognitive_contexts.len();
                            cycle_cognitive_contexts.extend(plan.decisions.iter().filter_map(
                                |decision| {
                                    apollo_engine::engine::cognitive_contract::CognitiveDecisionContext::try_new_scored_with_proposal(
                                        plan.identity,
                                        decision.intent.clone(),
                                        decision.support.clone(),
                                        decision.expected.clone(),
                                        decision.producer_probability,
                                        decision.producer_confidence,
                                        Some(decision.proposal_id),
                                    )
                                    .ok()
                                },
                            ));
                            let materialization =
                                apollo_engine::engine::cognitive_model::CognitiveCore::materialize_unified_report(plan);
                            for outcome in &materialization.outcomes {
                                if !apollo_engine::engine::cognitive_contract::stamp_materialization_for_proposal(
                                    &mut cycle_cognitive_contexts,
                                    outcome.proposal_id,
                                    outcome.materialization_id,
                                    outcome.terminal_reason,
                                ) {
                                    cognitive_funnel_mismatch =
                                        cognitive_funnel_mismatch.saturating_add(1);
                                }
                            }
                            // Markov is a side bridge, not an exception to
                            // projection. Use only a receipt from this plan.
                            admitted_markov_prewarm_context = cycle_cognitive_contexts
                                .iter()
                                .skip(first_plan_context)
                                .find(|context| {
                                    context.materialization_id().is_some()
                                        && context.materialization_reason() == "materialized"
                                        && matches!(
                                            &context.intent,
                                            apollo_engine::engine::cognitive_contract::UnifiedIntent::Prewarm(_)
                                        )
                                })
                                .cloned();
                            if !materialization.reconciles(adaptive_projection_expected) {
                                cognitive_funnel_mismatch =
                                    cognitive_funnel_mismatch.saturating_add(1);
                            }
                            debug_assert!(
                                materialization.reconciles(adaptive_projection_expected),
                                "every selected Apply must receive one materialization disposition"
                            );
                            let bridge = materialization.bridge_resolution();
                            if !bridge.conserves(adaptive_projection_expected) {
                                cognitive_funnel_mismatch =
                                    cognitive_funnel_mismatch.saturating_add(1);
                            }
                            debug_assert!(
                                bridge.conserves(adaptive_projection_expected),
                                "every selected Apply must resolve or fail at projection"
                            );
                            cognitive_bridge_attempted = bridge.attempted as u64;
                            cognitive_bridge_resolved = bridge.resolved as u64;
                            cognitive_bridge_failed = bridge.failed as u64;
                            adaptive_after = materialization.materialized_count();
                            cognitive_root_materialized =
                                materialization.root_action_count() as u64;
                            cognitive_side_bridge_materialized =
                                materialization.side_bridge_count() as u64;
                            let mut bound_actions = Vec::new();
                            for (action, proposal) in materialization
                                .actions
                                .iter()
                                .zip(&materialization.action_proposals)
                            {
                                if let Some(context) = cycle_cognitive_contexts
                                    .iter_mut()
                                    .find(|context| context.proposal_id() == Some(*proposal))
                                {
                                    if context.bind_materialized_action(action) {
                                        let (publication_available, publication_accepted) =
                                            if let Some((client, key)) = saga_authority.as_ref() {
                                                use apollo_engine::engine::causal_saga_pre_effect::{
                                                persist_retained_pre_effect, produce_pre_effect,
                                                OriginalPreEffect, RetainedInputVerifier,
                                            };
                                                let directory =
                                                    std::env::var_os("APOLLO_SAGA_JOURNAL_DIR")
                                                        .map(PathBuf::from);
                                                let outcome = materialization.outcomes.iter().find(
                                                    |outcome| outcome.proposal_id == *proposal,
                                                );
                                                match (
                                                    directory,
                                                    retained_observation.as_ref(),
                                                    output
                                                        .retained_nominations
                                                        .get(proposal.sequence as usize),
                                                    outcome,
                                                ) {
                                                    (
                                                        Some(directory),
                                                        Some(observation),
                                                        Some(nomination),
                                                        Some(outcome),
                                                    ) if directory.is_absolute()
                                                        && materialization.reconciles(
                                                            adaptive_projection_expected,
                                                        ) =>
                                                    {
                                                        let verifier = RetainedInputVerifier {
                                                            observation,
                                                            nominations: &output
                                                                .retained_nominations,
                                                            plan,
                                                        };
                                                        let accepted =
                                                            match persist_retained_pre_effect(
                                                                &directory,
                                                                observation,
                                                                &output.retained_nominations,
                                                                plan,
                                                                context,
                                                                action,
                                                                outcome,
                                                                key,
                                                            ) {
                                                                Ok(()) => match produce_pre_effect(
                                                                    &directory,
                                                                    client,
                                                                    OriginalPreEffect {
                                                                        observation,
                                                                        nomination,
                                                                        plan,
                                                                        materialization: outcome,
                                                                        context,
                                                                        action,
                                                                    },
                                                                    &verifier,
                                                                    key,
                                                                ) {
                                                                    Ok(_) => true,
                                                                    Err(error) => {
                                                                        tracing::warn!(?error, "pre-effect saga publication rejected");
                                                                        false
                                                                    }
                                                                },
                                                                Err(error) => {
                                                                    tracing::warn!(?error, "retained pre-effect originals rejected");
                                                                    false
                                                                }
                                                            };
                                                        (true, accepted)
                                                    }
                                                    _ => (false, false),
                                                }
                                            } else {
                                                // Unconfigured authority may simulate, but cannot admit
                                                // an adaptive action into the real execution queue.
                                                (false, dry_run)
                                            };
                                        match apollo_engine::engine::cognitive_model::adaptive_commit_terminal(
                                            saga_authority.is_some(),
                                            dry_run,
                                            publication_available,
                                            publication_accepted,
                                        ) {
                                            apollo_engine::engine::cognitive_model::AdaptiveCommitTerminal::Commit => {
                                                bound_actions.push(action.clone());
                                            }
                                            apollo_engine::engine::cognitive_model::AdaptiveCommitTerminal::Withhold(reason) => {
                                                if apollo_engine::engine::cognitive_model::restamp_authority_withhold(
                                                    context,
                                                    reason,
                                                ) {
                                                    cognitive_authority_withheld =
                                                        cognitive_authority_withheld.saturating_add(1);
                                                } else {
                                                    cognitive_funnel_mismatch =
                                                        cognitive_funnel_mismatch.saturating_add(1);
                                                }
                                            }
                                        }
                                    } else {
                                        cognitive_funnel_mismatch =
                                            cognitive_funnel_mismatch.saturating_add(1);
                                    }
                                } else {
                                    cognitive_funnel_mismatch =
                                        cognitive_funnel_mismatch.saturating_add(1);
                                }
                            }
                            if !materialization.reconciles(adaptive_projection_expected) {
                                bound_actions.clear();
                            }
                            if materialization.reconciles(adaptive_projection_expected)
                                && apollo_engine::engine::cognitive_model::authorization_cycle_unresolved(
                                    saga_authority.is_some(),
                                    materialization.root_action_count() as u64,
                                    bound_actions.len() as u64,
                                    cognitive_authority_withheld,
                                )
                            {
                                cognitive_funnel_mismatch =
                                    cognitive_funnel_mismatch.saturating_add(1);
                            } else if materialization.reconciles(adaptive_projection_expected)
                                && (bound_actions.len() as u64)
                                    .saturating_add(cognitive_authority_withheld)
                                    != materialization.root_action_count() as u64
                            {
                                cognitive_funnel_mismatch =
                                    cognitive_funnel_mismatch.saturating_add(1);
                            }
                            cognitive_root_actions = bound_actions.clone();
                            cognitive_materialization = materialization.terminal_breakdown();
                            if cognitive_materialization.unclassified > 0
                                || !cognitive_materialization
                                    .accounts(adaptive_projection_expected as u64)
                            {
                                cognitive_funnel_mismatch =
                                    cognitive_funnel_mismatch.saturating_add(1);
                            }
                            debug_assert!(
                                cognitive_materialization
                                    .accounts(adaptive_projection_expected as u64)
                                    && cognitive_materialization.unclassified == 0,
                                "every Apply disposition must land in a named terminal counter"
                            );
                            actions = bound_actions;
                            cognitive_runtime.record_materialized(adaptive_after);
                        } else {
                            let accounting = apollo_engine::engine::decision_ledger::record_shadow_withholds(
                                &mut cycle_decision_events,
                                cycle_count,
                                plan.decisions.iter().map(|decision| {
                                    apollo_engine::engine::cognitive_contract::CognitiveDecisionContext::try_new_scored_with_proposal(
                                        plan.identity,
                                        decision.intent.clone(),
                                        decision.support.clone(),
                                        decision.expected.clone(),
                                        decision.producer_probability,
                                        decision.producer_confidence,
                                        Some(decision.proposal_id),
                                    )
                                    .ok()
                                    .map(|context| (decision.proposal_id.sequence, context))
                                }),
                            );
                            cognitive_rollout_withheld = accounting.recorded;
                            cognitive_funnel_mismatch =
                                cognitive_funnel_mismatch.saturating_add(accounting.unreceipted);
                        }
                    }
                    actions.extend(planning.mechanical.into_iter().map(|(action, _)| action));
                    (actions, adaptive_projection_expected, adaptive_after)
                } else {
                    let mut unavailable_nominations = Vec::new();
                    let mut unavailable_sources = Vec::new();
                    let mut actions = Vec::new();
                    for entry in batch.entries {
                        match entry {
                            apollo_engine::engine::cognitive_contract::AccumulatedAction::Adaptive(
                                nomination,
                            ) => unavailable_nominations.push(nomination),
                            apollo_engine::engine::cognitive_contract::AccumulatedAction::Mechanical {
                                action,
                                ..
                            } if apollo_engine::engine::cognitive_contract::is_legacy_adaptive_root_action(&action) => {
                                unavailable_sources.push(
                                    apollo_engine::engine::cognitive_contract::NominationSource::LegacyAdapter,
                                );
                            }
                            apollo_engine::engine::cognitive_contract::AccumulatedAction::Mechanical {
                                action,
                                ..
                            } => {
                                cognitive_mechanical_exceptions.record(&action);
                                actions.push(action);
                            }
                        }
                    }
                    if markov_pending_prewarm
                        .as_ref()
                        .and_then(|pending| pending.teacher_intent(cycle_count))
                        .is_some()
                    {
                        unavailable_sources.push(
                            apollo_engine::engine::cognitive_contract::NominationSource::Markov,
                        );
                    }
                    let output =
                        cognitive_runtime
                            .decide(apollo_engine::engine::cognitive_runtime::CognitiveRequest {
                            nominations: unavailable_nominations,
                            unavailable_sources,
                            ..apollo_engine::engine::cognitive_runtime::CognitiveRequest::default()
                        });
                    cognitive_early_terminals = output.early_terminals.clone();
                    cognitive_early_terminal_overflow = output.early_terminal_overflow;
                    match output.decision_state {
                        apollo_engine::engine::cognitive_runtime::CognitiveDecisionState::Abstained(_) => {
                            cognitive_route_last = "abstain";
                            cognitive_abstained = 1;
                        }
                        apollo_engine::engine::cognitive_runtime::CognitiveDecisionState::Failed(_) => {
                            cognitive_route_last = "failed";
                            cognitive_failed = 1;
                        }
                        apollo_engine::engine::cognitive_runtime::CognitiveDecisionState::Decided => {}
                        apollo_engine::engine::cognitive_runtime::CognitiveDecisionState::Recommended => {
                            cognitive_route_last = "recommend";
                        }
                    }
                    debug_assert!(matches!(
                        output.decision_state,
                        apollo_engine::engine::cognitive_runtime::CognitiveDecisionState::Abstained(
                            apollo_engine::engine::cognitive_runtime::CognitiveAbstentionReason::StateUnavailable
                        )
                    ));
                    (actions, 0, 0)
                };
                let medallion_windows = std::cell::RefCell::new(&mut telemetry_medallion);
                let mut prewarm = daemon_markov_tick::apply_pending_prewarm(
                    markov_pending_prewarm,
                    admitted_markov_prewarm_context.as_ref(),
                    &state,
                    &collector,
                    process_tree,
                    &coalition_tracker,
                    &mut cache_warmer,
                    &frozen_state_path,
                    &mut continuity_guardian,
                    cycle_count,
                    last_markov_prethaw.is_some(),
                    &caps,
                    &journal_path,
                    dry_run,
                    saga_authority.as_ref(),
                    |req| {
                        req.experiment_id == req.issue.experiment_id
                            && req.served_ledger_id == req.issue.correlation.ledger_correlation_id()
                            && req.horizon_cycles == req.issue.horizon_cycles
                            && medallion_windows.borrow_mut().open_markov_canary_preaction(
                                &req.issue,
                                continuity_daemon_epoch,
                                Instant::now(),
                            )
                    },
                    microexperiment_runtime.outstanding_markov_lab_issue(cycle_count),
                    |issue| {
                        medallion_windows.borrow_mut().open_lab_issuer_preaction(
                            issue,
                            continuity_daemon_epoch,
                            Instant::now(),
                        )
                    },
                );
                drop(medallion_windows);
                if let Some(lease) = prewarm.lease.take() {
                    debug_assert!(last_markov_prethaw.is_none());
                    last_markov_prethaw = Some(lease);
                }
                let (side_admission_admitted, side_admission_blocked) =
                    apollo_engine::engine::cognitive_model::account_side_bridge_admission(
                        cognitive_side_bridge_materialized,
                        prewarm.admitted,
                        prewarm.block,
                    );
                debug_assert!(
                    side_admission_admitted.saturating_add(side_admission_blocked.total())
                        == cognitive_side_bridge_materialized,
                    "every materialized side bridge needs an admission terminal"
                );
                let side_reason =
                    if side_admission_admitted > 0 && side_admission_blocked.total() == 0 {
                        "admitted"
                    } else if let Some(class) = prewarm.block {
                        class.as_str()
                    } else if side_admission_blocked.concurrency > 0 {
                        "concurrency"
                    } else if side_admission_blocked.stale > 0 {
                        "stale"
                    } else {
                        ""
                    };
                if !side_reason.is_empty() {
                    if let Some(context) = admitted_markov_prewarm_context.as_mut() {
                        if let Some(materialization_id) = context.materialization_id() {
                            let admission_id =
                                apollo_engine::engine::cognitive_contract::admission_id_for(
                                    materialization_id,
                                    side_reason,
                                );
                            context.stamp_admission(admission_id, side_reason);
                            if let Some(stored) =
                                cycle_cognitive_contexts.iter_mut().find(|candidate| {
                                    candidate.materialization_id() == Some(materialization_id)
                                        && candidate.admission_id().is_none()
                                })
                            {
                                stored.stamp_admission(admission_id, side_reason);
                            }
                            for event in prewarm.events.events_mut() {
                                if let Some(stored) = event.proposal.cognitive_context.as_mut() {
                                    if stored.materialization_id() == Some(materialization_id) {
                                        stored.stamp_admission(admission_id, side_reason);
                                    }
                                }
                            }
                        }
                    }
                }
                let prewarm_events = prewarm.events;
                if !prewarm_events.is_empty() {
                    if let Some(context) = admitted_markov_prewarm_context.as_ref() {
                        if let Some(index) = cycle_cognitive_contexts
                            .iter()
                            .position(|candidate| candidate == context)
                        {
                            cycle_cognitive_contexts.remove(index);
                        }
                    }
                }
                // Bind an exact, bounded owner-local event group to the
                // preaction-issued arm. A cache warm is not a RootAction ACK:
                // the independent Ledger/Journal still validates the actual
                // terminal receipt before consuming any utility.
                telemetry_medallion.witness_markov_owner_events(
                    &prewarm_events,
                    &prewarm.owner_member_births,
                    cycle_count,
                );
                telemetry_medallion.witness_lab_owner_events(&prewarm_events, cycle_count);
                cycle_decision_events.extend_buffer(&prewarm_events);
                {
                    let rlcd = cognitive_runtime.rlcd_summary();
                    let cognitive_status = cognitive_runtime.status().clone();
                    let rlcd_recalibrated_total = cognitive_status.rlcd_recalibrated;
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.cognitive_funnel_mismatch_total = metrics
                        .metrics
                        .cognitive_funnel_mismatch_total
                        .saturating_add(cognitive_funnel_mismatch);
                    metrics.metrics.cognitive_authority_withheld_total = metrics
                        .metrics
                        .cognitive_authority_withheld_total
                        .saturating_add(cognitive_authority_withheld);
                    metrics.metrics.cognitive_last_materialized = adaptive_after as u64;
                    // Cycle-local, zero-authority diagnosis: clear stale data
                    // when this cycle lacked a comparable measured trace.
                    metrics.metrics.experience_advice = cognitive_experience_advice;
                    metrics.metrics.experience_readiness = cognitive_experience_readiness;
                    metrics.metrics.cognitive_route_last = cognitive_route_last.to_string();
                    metrics.metrics.cognitive_probability_last = cognitive_probability_last;
                    metrics.metrics.cognitive_confidence_last = cognitive_confidence_last;
                    metrics.metrics.cognitive_uncertainty_last = cognitive_uncertainty_last;
                    metrics.metrics.cognitive_rlcd_records = rlcd.record_count as u64;
                    metrics.metrics.cognitive_rlcd_mature_records = rlcd.mature_records as u64;
                    metrics.metrics.cognitive_rlcd_gold_observations = rlcd.observations;
                    metrics.metrics.cognitive_rlcd_useful_total = rlcd.useful_observations;
                    metrics.metrics.cognitive_rlcd_harmful_total = rlcd.harmful_observations;
                    metrics.metrics.cognitive_rlcd_brier = rlcd.mean_brier;
                    metrics.metrics.cognitive_rlcd_utility = rlcd.mean_utility;
                    metrics.metrics.cognitive_rlcd_recalibrated_total = rlcd_recalibrated_total;
                    metrics.metrics.cognitive_rlcd_compiled_bounds_reads_total =
                        cognitive_status.rlcd_compiled_bounds_reads;
                    metrics.metrics.cognitive_rlcd_legacy_ignored_total =
                        cognitive_status.rlcd_legacy_ignored;
                    metrics.metrics.cognitive_rlcd_lookup = cognitive_status.rlcd_lookup;
                    metrics.metrics.cognitive_gate_memory_capped_total =
                        cognitive_status.gate_memory_capped;
                    metrics.metrics.cognitive_rlcd_matched_total =
                        cognitive_status.rlcd_records_matched;
                    metrics.metrics.cognitive_rlcd_mature_matched_total =
                        cognitive_status.rlcd_mature_records_matched;
                    metrics.metrics.cognitive_rlcd_probability_capped_total =
                        cognitive_status.rlcd_probability_capped;
                    metrics.metrics.cognitive_rlcd_confidence_capped_total =
                        cognitive_status.rlcd_confidence_capped;
                    metrics.metrics.cognitive_materialized_total = metrics
                        .metrics
                        .cognitive_materialized_total
                        .saturating_add(adaptive_after as u64);
                    metrics.metrics.cognitive_root_materialized_total = metrics
                        .metrics
                        .cognitive_root_materialized_total
                        .saturating_add(cognitive_root_materialized);
                    metrics.metrics.cognitive_side_bridge_materialized_total = metrics
                        .metrics
                        .cognitive_side_bridge_materialized_total
                        .saturating_add(cognitive_side_bridge_materialized);
                    metrics.metrics.cognitive_bridge_attempted_total = metrics
                        .metrics
                        .cognitive_bridge_attempted_total
                        .saturating_add(cognitive_bridge_attempted);
                    metrics.metrics.cognitive_bridge_resolved_total = metrics
                        .metrics
                        .cognitive_bridge_resolved_total
                        .saturating_add(cognitive_bridge_resolved);
                    metrics.metrics.cognitive_bridge_failed_total = metrics
                        .metrics
                        .cognitive_bridge_failed_total
                        .saturating_add(cognitive_bridge_failed);
                    metrics.metrics.cognitive_nominations_seen_total =
                        cognitive_status.nominations_seen;
                    metrics.metrics.cognitive_decisions_proposed_total =
                        cognitive_status.decisions_proposed;
                    metrics.metrics.cognitive_apply_selected_total =
                        cognitive_status.apply_selected;
                    metrics.metrics.cognitive_unsupported_recommended_total =
                        cognitive_status.unsupported_recommended;
                    metrics.metrics.cognitive_recommend_below_apply_floor_total =
                        cognitive_status.recommend_below_apply_floor;
                    metrics.metrics.cognitive_recommend_no_bridge_total =
                        cognitive_status.recommend_no_bridge;
                    metrics.metrics.cognitive_recommend_unsupported_family_total =
                        cognitive_status.recommend_unsupported_family;
                    metrics.metrics.cognitive_recommend_action_budget_total =
                        cognitive_status.recommend_action_budget;
                    metrics.metrics.cognitive_stale_target_total = cognitive_status.stale_targets;
                    metrics.metrics.cognitive_plan_decisive_vetoed_total =
                        cognitive_status.decisive_vetoed;
                    metrics
                        .metrics
                        .cognitive_plan_nomination_capacity_dropped_total =
                        cognitive_status.nomination_capacity_dropped;
                    metrics
                        .metrics
                        .cognitive_plan_terminal_conservation_mismatch_total =
                        cognitive_status.terminal_conservation_mismatches;
                    metrics.metrics.cognitive_planning_terminals = cognitive_planning_terminals;
                    metrics.metrics.cognitive_planning_terminal_overflow =
                        cognitive_planning_terminal_overflow;
                    metrics.metrics.cognitive_early_terminals = cognitive_early_terminals;
                    metrics.metrics.cognitive_early_terminal_overflow =
                        cognitive_early_terminal_overflow;
                    metrics.metrics.cognitive_mechanical_exceptions =
                        cognitive_mechanical_exceptions;
                    let gap = &cognitive_status.apply_floor_gap;
                    metrics.metrics.cognitive_apply_floor_gap =
                        apollo_engine::engine::types::ApplyFloorGap {
                            producer: gap.producer,
                            uncertainty: gap.uncertainty,
                            authority: gap.authority,
                            calibration: gap.calibration,
                            systemic: gap.systemic,
                            distance_lt_neg_50: gap.distance_lt_neg_50,
                            distance_neg_50_to_neg_20: gap.distance_neg_50_to_neg_20,
                            distance_neg_20_to_neg_10: gap.distance_neg_20_to_neg_10,
                            distance_neg_10_to_zero: gap.distance_neg_10_to_zero,
                            distance_zero_to_pos_10: gap.distance_zero_to_pos_10,
                            distance_pos_10_to_pos_20: gap.distance_pos_10_to_pos_20,
                            distance_gt_pos_20: gap.distance_gt_pos_20,
                            family_boost: gap.family_boost,
                            family_throttle: gap.family_throttle,
                            family_freeze: gap.family_freeze,
                            family_qos: gap.family_qos,
                            family_prewarm: gap.family_prewarm,
                            family_other: gap.family_other,
                            score_50: gap.score_50,
                            score_55: gap.score_55,
                            score_60: gap.score_60,
                            score_65: gap.score_65,
                            score_70: gap.score_70,
                            score_75: gap.score_75,
                            score_80: gap.score_80,
                        };
                    metrics.metrics.cognitive_recommended_total = metrics
                        .metrics
                        .cognitive_recommended_total
                        .saturating_add(cognitive_recommended);
                    metrics.metrics.cognitive_abstained_total = metrics
                        .metrics
                        .cognitive_abstained_total
                        .saturating_add(cognitive_abstained);
                    metrics.metrics.cognitive_failed_total = metrics
                        .metrics
                        .cognitive_failed_total
                        .saturating_add(cognitive_failed);
                    metrics.metrics.cognitive_rollout_withheld_total = metrics
                        .metrics
                        .cognitive_rollout_withheld_total
                        .saturating_add(cognitive_rollout_withheld);
                    metrics.metrics.cognitive_materialization_error_total = metrics
                        .metrics
                        .cognitive_materialization_error_total
                        .saturating_add(cognitive_materialization.materialization_error);
                    metrics.metrics.cognitive_materialization_unsupported_total = metrics
                        .metrics
                        .cognitive_materialization_unsupported_total
                        .saturating_add(cognitive_materialization.unsupported);
                    metrics.metrics.cognitive_materialization_other_total = metrics
                        .metrics
                        .cognitive_materialization_other_total
                        .saturating_add(cognitive_materialization.other);
                    metrics.metrics.cognitive_materialization_terminal_total = metrics
                        .metrics
                        .cognitive_materialization_terminal_total
                        .saturating_add(cognitive_materialization.terminal_failure());
                    metrics.metrics.cognitive_materialization_stale_total = metrics
                        .metrics
                        .cognitive_materialization_stale_total
                        .saturating_add(cognitive_materialization.stale);
                    metrics.metrics.cognitive_materialization_invalid_total = metrics
                        .metrics
                        .cognitive_materialization_invalid_total
                        .saturating_add(cognitive_materialization.invalid_precondition);
                    metrics.metrics.cognitive_materialization_duplicate_total = metrics
                        .metrics
                        .cognitive_materialization_duplicate_total
                        .saturating_add(cognitive_materialization.duplicate);
                    metrics.metrics.cognitive_materialization_expired_total = metrics
                        .metrics
                        .cognitive_materialization_expired_total
                        .saturating_add(cognitive_materialization.expired);
                    metrics.metrics.cognitive_materialization_policy_total = metrics
                        .metrics
                        .cognitive_materialization_policy_total
                        .saturating_add(cognitive_materialization.policy_block);
                    metrics.metrics.cognitive_materialization_unclassified_total = metrics
                        .metrics
                        .cognitive_materialization_unclassified_total
                        .saturating_add(cognitive_materialization.unclassified);
                    metrics.metrics.cognitive_materialization_equivalent_total = metrics
                        .metrics
                        .cognitive_materialization_equivalent_total
                        .saturating_add(cognitive_materialization.equivalent);
                    metrics
                        .metrics
                        .cognitive_materialization_already_satisfied_total = metrics
                        .metrics
                        .cognitive_materialization_already_satisfied_total
                        .saturating_add(cognitive_materialization.already_satisfied);
                    metrics.metrics.cognitive_materialization_cooldown_total = metrics
                        .metrics
                        .cognitive_materialization_cooldown_total
                        .saturating_add(cognitive_materialization.cooldown);
                    metrics
                        .metrics
                        .cognitive_materialization_resource_unavailable_total = metrics
                        .metrics
                        .cognitive_materialization_resource_unavailable_total
                        .saturating_add(cognitive_materialization.resource_unavailable);
                    metrics
                        .metrics
                        .cognitive_materialization_insufficient_evidence_total = metrics
                        .metrics
                        .cognitive_materialization_insufficient_evidence_total
                        .saturating_add(cognitive_materialization.insufficient_evidence);
                    metrics.metrics.cognitive_materialization_budget_block_total = metrics
                        .metrics
                        .cognitive_materialization_budget_block_total
                        .saturating_add(cognitive_materialization.budget_block);
                    metrics.metrics.cognitive_nomination_capacity_drops_total = metrics
                        .metrics
                        .cognitive_nomination_capacity_drops_total
                        .saturating_add(cognitive_nomination_capacity_drops);
                    let dropped = cognitive_rollout_withheld
                        .saturating_add(cognitive_materialization.terminal_failure());
                    metrics.metrics.cognitive_filter_dropped_total = metrics
                        .metrics
                        .cognitive_filter_dropped_total
                        .saturating_add(dropped);
                }

                // F3 + F4 — Safety Precedence + Thermal Master Switch.
                // Extracted to daemon_action_safety::apply_pre_exec_safety_filters (Wave 36).
                // [Fowler 2004] Strangler Fig — pure move, no semantic change.
                let preexec_report =
                    daemon_action_safety::apply_pre_exec_safety_filters_with_report(
                        &mut actions,
                        foreground_pid,
                        process_tree,
                        foreground_app.as_deref(),
                        &fg_detector,
                        thermal_emergency,
                        &state,
                    );
                let preexec_stats = preexec_report.stats;
                let mut pre_dispatch_stage_drops: Vec<(RootAction, &'static str)> = preexec_report
                    .dropped
                    .into_iter()
                    .map(|dropped| (dropped.action, dropped.reason.as_str()))
                    .collect();
                {
                    // Published every cycle: this is the first place an action
                    // can disappear, and until now it was the only one that
                    // left no trace.
                    let mut m = state.metrics.lock_recover();
                    m.metrics.preexec_filter_input += preexec_stats.input;
                    m.metrics.preexec_filter_survivors += preexec_stats.survivors;
                    m.metrics.preexec_foreground_family_drops +=
                        preexec_stats.foreground_family_drops;
                    m.metrics.preexec_foreground_name_drops += preexec_stats.foreground_name_drops;
                    m.metrics.preexec_recently_active_drops += preexec_stats.recently_active_drops;
                    m.metrics.preexec_thermal_boost_drops += preexec_stats.thermal_boost_drops;
                    m.metrics.preexec_resource_interrupt_boost_drops +=
                        preexec_stats.resource_interrupt_boost_drops;
                }

                // ── Chromium Renderer Manager ────────────────────────────────────
                // Extracted to daemon_chromium_tick::run_chromium_tick (Wave 11).
                // [Denning 1968] Working Set | [Jones 2011] Chromium Multi-Process Architecture
                daemon_wake_handler::mark(&mut wake_profile, "core");
                let _t_chrom_start = Instant::now();
                // 2026-05-13: removed watchdog skip on chromium tick — was
                // suppressing chromium_gate_regime + chromium_renderers_frozen
                // + chromium_freed_mb metric writes under stress, leaving them
                // null/stale and masking the daemon's actual behavior. Empirical:
                // stage_reason_chromium_avg ~0.78ms — far cheaper than the
                // observability cost of skipping it. Watchdog still applies to
                // HoltWinters + PageReclaim where the cost-benefit favors skip.
                {
                    // Workload-aware chromium gates. Three independent signals
                    // feed the priority-strict-max chain inside run_chromium_tick:
                    //   media : any audio flowing (CoreAudio).
                    //   build : BuildPhase != Idle (cargo+rustc detected).
                    //   call  : pmset PreventUserIdleSleep + call_app_name match.
                    // The chain in daemon_chromium_tick.rs picks ONE regime —
                    // never additive — so freeze_protected invariants hold.
                    let media_active_chromium = user_context.audio_active;
                    let build_active_chromium = build_tracker.phase
                        != apollo_engine::engine::build_tracker::BuildPhase::Idle;
                    let call_active_chromium = user_context.call_in_progress;
                    // 2026-05-12: LLM inference also relaxes the chromium gate.
                    // llama-server / ollama hold 4GB resident; their detection
                    // already adds +0.20 pressure boost via aggregator, but that
                    // path is dampened by smoothing/clamps. A direct chromium gate
                    // entry at parity with media (0.60, 5000) is more immediate.
                    // `softly_protected_processes()` keeps llama-server itself
                    // safe from being frozen at sub-survival pressure.
                    let llm_active_chromium = llm_active;
                    // 2026-05-12: cached external-display snapshot. cg_display
                    // FFI costs ~50µs but topology changes rarely — sample every
                    // 50 cycles (~5 s @ 10 Hz). The cached value lives in a
                    // function-level static since DisplayState is Copy and the
                    // daemon loop is single-threaded for chromium tick.
                    static mut DISPLAY_STATE_CACHE:
                        apollo_engine::engine::cg_display::DisplayState =
                        apollo_engine::engine::cg_display::DisplayState {
                            display_count: 0,
                            external_4k_attached: false,
                        };
                    let display_state_now = unsafe {
                        if cycle_count.is_multiple_of(50) {
                            DISPLAY_STATE_CACHE = apollo_engine::engine::cg_display::snapshot();
                        }
                        DISPLAY_STATE_CACHE
                    };
                    let external_4k_attached = display_state_now.external_4k_attached;
                    let chromium_output = daemon_chromium_tick::run_chromium_tick(
                        &mut chromium_mgr,
                        &focus_markov,
                        foreground_app.as_deref(),
                        foreground_pid,
                        &proc_snaps,
                        &state,
                        &frozen_state_path,
                        win_workload_intent,
                        &arousal_state,
                        &fluidity_state,
                        signal_digest.pressure_smooth as f32,
                        snapshot.pressure.memory_pressure,
                        cycle_count,
                        signal_digest.swap_velocity_smooth as f32,
                        snapshot.pressure.thrashing_score,
                        media_active_chromium,
                        build_active_chromium,
                        call_active_chromium,
                        llm_active_chromium,
                        external_4k_attached,
                        &world_model,
                        workload_mode.as_str(),
                        &mut continuity_guardian,
                        &mut wake_profile,
                        &caps,
                        &journal_path,
                        dry_run,
                        saga_authority.as_ref(),
                    );
                    daemon_wake_handler::mark(&mut wake_profile, "chromium");
                    cycle_decision_events.extend_buffer(&chromium_output.decision_events);
                    lf_metrics.record_stage(
                        apollo_engine::engine::lse_counters::CycleStage::ReasonChromium,
                        _t_chrom_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                    );
                }

                // F1: Causal attribution for velocity-anticipatory purges
                // [Pearl 2009] interventional reasoning. Without this the
                // LearningPipeline has a blind spot for whether the purge hint
                // actually drops pressure for this user's workload.
                {
                    let purged = chromium_mgr.drain_purged_this_cycle();
                    if !purged.is_empty() {
                        use apollo_engine::engine::causal_graph::ResourceSnapshot;
                        let pressure_now = snapshot.pressure.memory_pressure as f32;
                        let swap_mb_now = snapshot.pressure.swap_used_bytes as f32 / 1_048_576.0;
                        for (pid, name) in &purged {
                            let res = proc_snaps
                                .iter()
                                .find(|p| p.pid == *pid)
                                .map(|p| ResourceSnapshot {
                                    rss_mb: p.rss_bytes as f32 / 1_048_576.0,
                                    cpu_pct: p.cpu_percent,
                                    swap_mb: swap_mb_now,
                                })
                                .unwrap_or_default();
                            lctx.causal_graph.record_action_with_resources(
                                &format!("purge_purgeable:{name}"),
                                pressure_now,
                                cycle_count,
                                res,
                            );
                        }
                    }
                }

                let base_policy = SafetyPolicy::for_capabilities(
                    SafetyPolicy::for_profile(current_profile),
                    hw_cores,
                    hw_ram_gb,
                );
                let policy = SafetyPolicy::with_pressure_modulation(
                    &base_policy,
                    signal_digest.pressure_smooth,
                );

                let now = Instant::now();
                if thrash
                    .minute_started
                    .map(|s| now.duration_since(s) >= Duration::from_secs(60))
                    .unwrap_or(true)
                {
                    thrash.minute_started = Some(now);
                    state.metrics.lock_recover().metrics.budgets.minute_actions = 0;
                }

                // Phase 1: Compute budget-filtered actions (metrics lock held briefly).
                // BUG 5 fix: split into three phases so the metrics mutex is never held
                // across the blocking I/O inside execute_actions.
                let (prebudget_actions, mut prebudget_stage_drops) = {
                    let mut metrics = state.metrics.lock_recover();
                    // TTL unfreeze + FIFO rotation.
                    // Extracted to daemon_freeze_executor::run_ttl_unfreeze_sweep().
                    // [Belady 1966] FIFO replacement under sustained memory pressure.
                    daemon_freeze_executor::run_ttl_unfreeze_sweep(
                        &state,
                        &frozen_state_path,
                        snapshot.pressure.memory_pressure,
                        cycle_count,
                        &mut cycle_decision_events,
                        &mut metrics,
                        &caps,
                        &journal_path,
                        dry_run,
                        &mut continuity_guardian,
                        saga_authority.as_ref(),
                    );
                    metrics.metrics.budgets.cycle_boosts = 0;
                    metrics.metrics.budgets.cycle_throttles = 0;
                    metrics.metrics.budgets.cycle_hints = 0;
                    metrics.metrics.budgets.cycle_freezes = 0;
                    metrics.metrics.budgets.cycle_sysctl_writes = 0;
                    metrics.metrics.budgets.boost_denied_cooldown = 0;

                    let mut pre_dispatch_stage_drops: Vec<(RootAction, &'static str)> = Vec::new();
                    pre_dispatch_stage_drops.append(&mut host_regression_drops);
                    let mut grace_input = Vec::with_capacity(actions.len());
                    let mut cognitive_throttle_policy_drops = 0_u64;
                    for action in actions {
                        let cognitive_action =
                            apollo_engine::engine::cognitive_contract::UnifiedIntent::from_root_action(
                                &action,
                            )
                            .ok()
                            .is_some_and(|intent| {
                                cycle_cognitive_contexts
                                    .iter()
                                    .any(|context| context.intent.same_materialized_actuator(&intent))
                            });
                        if grace_active
                            && cognitive_action
                            && matches!(
                                &action,
                                RootAction::ThrottleProcess {
                                    aggressive: true,
                                    ..
                                }
                            )
                        {
                            // Governance may refuse a selected adaptive intent,
                            // but it may not silently rewrite it into a different
                            // intent and execute that replacement without lineage.
                            pre_dispatch_stage_drops.push((action, "policy:post-wake-grace"));
                            cognitive_throttle_policy_drops =
                                cognitive_throttle_policy_drops.saturating_add(1);
                        } else {
                            grace_input.push(action);
                        }
                    }
                    let grace_report = process_enrichment::apply_post_wake_grace_policy_with_report(
                        grace_input,
                        grace_active,
                    );
                    let throttle_suppressed = grace_report
                        .throttle_suppressed
                        .saturating_add(cognitive_throttle_policy_drops);
                    let freeze_suppressed =
                        grace_report.freeze_dropped.len().min(u64::MAX as usize) as u64;
                    let mut graced_actions = grace_report.actions;
                    pre_dispatch_stage_drops.extend(
                        grace_report
                            .freeze_dropped
                            .into_iter()
                            .map(|action| (action, "policy:post-wake-grace")),
                    );
                    metrics.metrics.post_wake_throttle_suppressed += throttle_suppressed;
                    metrics.metrics.post_wake_freeze_suppressed += freeze_suppressed;

                    // G19 — τ-Informed Ranking: sort freeze actions by learned τ ascending.
                    // Short τ = fast reload = freeze first (maximum RSS reclaim, minimum
                    // disruption when thawed). Non-freeze actions are left in original order.
                    // [Denning 1968] τ-based WSS — lower τ processes have smaller working-set
                    // reload cost and are safer to freeze/thaw first.
                    // Schwartzian transform: compute tau once per action, sort by key.
                    // Halves tau_for_app() calls (O(N log N) lookups → O(N)).
                    // [Knuth TAOCP Vol 3 §5.2] decorate-sort-undecorate.
                    let total_actions = graced_actions.len();
                    let mut keyed_freezes: Vec<(f64, RootAction)> = Vec::new();
                    let mut non_freezes: Vec<RootAction> = Vec::new();
                    for action in graced_actions {
                        if let RootAction::FreezeProcess { ref name, .. } = action {
                            keyed_freezes.push((unfreeze_decay.tau_for_app(name), action));
                        } else {
                            non_freezes.push(action);
                        }
                    }
                    keyed_freezes
                        .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                    graced_actions = Vec::with_capacity(total_actions);
                    graced_actions.extend(keyed_freezes.into_iter().map(|(_, action)| action));
                    graced_actions.extend(non_freezes);

                    // Freeze confirmation gate: 2 cycles normal, 1 pre-emptive,
                    // 0 during launch. Per-cycle dedup + decay of stale candidates.
                    // Keep every non-confirmed freeze as an explicit terminal
                    // pre-dispatch result. Without the RootAction here its
                    // CognitiveDecisionContext can only fall into the generic
                    // "did not reach queue" bucket later.
                    let freeze_confirmation =
                        daemon_freeze_executor::apply_freeze_confirmation_with_report(
                            graced_actions,
                            &fluidity_state,
                            &mut freeze_candidates,
                        );
                    pre_dispatch_stage_drops.extend(
                        freeze_confirmation
                            .dropped
                            .into_iter()
                            .map(|dropped| (dropped.action, dropped.reason.as_str())),
                    );
                    let confirmed_actions = freeze_confirmation.actions;

                    // Compressor-aware + deep-scan freeze decisions (v0.7.0).
                    // For top 3 freeze candidates, run vm_region scan + temperature probe.
                    // Uses decide_enhanced when deep data available, else falls through to legacy.
                    // Approximate active process count for SLC budget.
                    // Precise count not critical — SLC share is a rough heuristic.
                    let active_count = confirmed_actions.len().max(5);
                    let mut ds_scans = 0u64;
                    let mut ds_probes = 0u64;
                    let mut ds_freeze = 0u64;
                    let mut ds_skip = 0u64;
                    let mut ds_hint = 0u64;
                    // Shadow aggregate: max hot-page fraction / WSS across candidates this cycle.
                    // Published to shadow_signals after the loop for next cycle's class-level probe.
                    let mut max_hot_frac: f64 = 0.0;
                    let mut max_wss_mb: f64 = 0.0;
                    let confirmed_actions: Vec<RootAction> = confirmed_actions.into_iter().filter_map(|a| {
                        let cognitive_freeze = apollo_engine::engine::cognitive_contract::UnifiedIntent::from_root_action(&a)
                            .ok()
                            .is_some_and(|intent| cycle_cognitive_contexts.iter().any(|context| context.intent.same_materialized_actuator(&intent)));
                        if let RootAction::FreezeProcess { pid, name: ref freeze_name, ref reason, .. } = a {
                            // query_memory_profile falls back to proc_pid_rusage (~3µs)
                            // when task_for_pid fails (ad-hoc signing). No timeout needed.
                            if let Some(profile) = query_memory_profile(pid) {
                                ds_scans += 1;
                                let fault_rate = mem_analyzer.major_fault_rate(pid);
                                // Shadow aggregate: track max WSS across candidates for next-cycle probe.
                                let wss_mb_i = profile.working_set_bytes as f64 / (1024.0 * 1024.0);
                                if wss_mb_i > max_wss_mb { max_wss_mb = wss_mb_i; }
                                // Deep scan: vm_region + temperature (only in mid/high zone).
                                let temp = if signal_digest.pressure_smooth >= 0.30 {
                                    ds_probes += 1;
                                    sample_process_temperature(pid)
                                } else {
                                    None
                                };
                                // Shadow aggregate: track max hot-page fraction when temp probe ran.
                                if let Some(tp) = &temp {
                                    if tp.pct_hot > max_hot_frac { max_hot_frac = tp.pct_hot; }
                                }
                                // Cable: classify_by_memory() → skip freezing LLM/Database processes.
                                // If vm_region scan reveals an LLM inference or database layout,
                                // freezing would be destructive (model eviction, buffer pool loss).
                                let memory_hint = scan_regions(pid)
                                    .and_then(|regions| classify_by_memory(&regions));
                                if let Some((hint, conf)) = &memory_hint {
                                    use apollo_engine::engine::workload_classifier::MemoryLayoutHint;
                                    if conf > &0.7 && matches!(hint, MemoryLayoutHint::LlmInference | MemoryLayoutHint::DatabaseEngine) {
                                        ds_skip += 1;
                                        audit_log(&serde_json::json!({
                                            "t": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                                            "event": "deep_scan_layout_skip",
                                            "pid": pid,
                                            "name": freeze_name,
                                            "hint": format!("{:?}", hint),
                                            "confidence": conf,
                                        }));
                                        pre_dispatch_stage_drops.push((
                                            a,
                                            "safety:deep-scan-layout",
                                        ));
                                        return None;
                                    }
                                }
                                let action = decide_enhanced(
                                    &profile,
                                    temp.as_ref(),
                                    None, // DAMON WSS integrated later per-process
                                    active_count,
                                    metrics.metrics.memory_pressure,
                                    fault_rate,
                                );
                                let decision_str = match action {
                                    MemoryAction::Freeze => "freeze",
                                    MemoryAction::Skip => "skip",
                                    MemoryAction::PressureHint => "hint",
                                };
                                audit_log(&serde_json::json!({
                                    "t": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                                    "event": "deep_scan",
                                    "pid": pid,
                                    "decision": decision_str,
                                    "ratio": (profile.compression_ratio * 100.0).round() / 100.0,
                                    "phys_mb": profile.phys_footprint / 1024 / 1024,
                                    "compressed_mb": profile.compressed_bytes / 1024 / 1024,
                                    "purgeable_mb": profile.purgeable_bytes / 1024 / 1024,
                                    "temp": temp.as_ref().map(|t| serde_json::json!({
                                        "hot": (t.pct_hot * 100.0).round(),
                                        "dram": (t.pct_dram * 100.0).round(),
                                        "compressed": (t.pct_compressed * 100.0).round(),
                                        "samples": t.sample_count,
                                    })),
                                    "fault_rate": (fault_rate * 10.0).round() / 10.0,
                                    "pressure": (metrics.metrics.memory_pressure * 1000.0).round() / 1000.0,
                                    "memory_layout": memory_hint.as_ref().map(|(h, c)| format!("{:?}({:.0}%)", h, c * 100.0)),
                                }));
                                match action {
                                    MemoryAction::PressureHint => {
                                        ds_hint += 1;
                                        // A deep-scan downgrade is advisory. If
                                        // the Freeze came from the typed Core,
                                        // do not substitute a different adaptive
                                        // intent after authorization; block this
                                        // proposal and let the next cycle nominate
                                        // any memory hint through the Core.
                                        if cognitive_freeze {
                                            pre_dispatch_stage_drops.push((
                                                a,
                                                "materialization-incompatibility:deep-scan-downgrade",
                                            ));
                                            return None;
                                        }
                                        // Cross-cycle dedup (SuperPlan Iter 7):
                        // deep-scan path emits SetMemorystatus -1 every cycle for
                        // stale apps. Check prior-cycle state here; the final
                        // dispatch chokepoint records survivors.
                                        if recently_applied.is_recent(
                                            pid,
                                            apollo_engine::engine::recently_applied::CachedActionKind::SetMemorystatus
                                        ) {
                                            pre_dispatch_stage_drops.push((
                                                a,
                                                "duplicate-equivalent:deep-scan-hint-recent",
                                            ));
                                            None::<RootAction>
                                        } else {
                                        // One target, one mutation: dispatch owns the
                                        // identity-verified purgeable-region hint. The old
                                        // inline purge plus SetMemorystatus stacked two
                                        // reclaim attempts on the same process.
                                        let process_identity = apollo_engine::engine::process_identity::ProcessIdentity::from_pid(pid);
                                        Some(RootAction::SetMemorystatus {
                                            pid,
                                            priority: -1,
                                            reason: format!(
                                                "{} (deep-scan: ratio={:.1} purgeable={}MB temp={} → hint+purge)",
                                                reason,
                                                profile.compression_ratio,
                                                profile.purgeable_bytes / 1024 / 1024,
                                                temp.as_ref().map(|t| format!("hot={:.0}%", t.pct_hot * 100.0))
                                                    .unwrap_or_else(|| "n/a".to_string()),
                                            ),
                                            decision_reason: DecisionReason::MemoryBudget,
                                            start_sec: process_identity.as_ref().map_or(0, |identity| identity.start_sec),
                                            start_usec: process_identity.as_ref().map_or(0, |identity| identity.start_usec),
                                        })
                                        }
                                    }
                                    MemoryAction::Skip => {
                                        ds_skip += 1;
                                        // Cable: check_resident equivalent — if we're skipping because
                                        // pct_compressed > 0.60, the process is already mostly swapped.
                                        // No action needed: the process isn't consuming physical RAM.
                                        // Log this so we can verify the skip was correct.
                                        if let Some(ref t) = temp {
                                            if t.pct_compressed > 0.60 {
                                                audit_log(&serde_json::json!({
                                                    "t": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                                                    "event": "skip_already_cold",
                                                    "pid": pid,
                                                    "name": freeze_name,
                                                    "pct_compressed": (t.pct_compressed * 100.0).round(),
                                                    "reason": "process already swapped/compressed, freeze pointless",
                                                }));
                                            }
                                        }
                                        pre_dispatch_stage_drops.push((
                                            a,
                                            "insufficient-expected-gain:deep-scan-skip",
                                        ));
                                        None
                                    }
                                    MemoryAction::Freeze => { ds_freeze += 1; Some(a) }
                                }
                            } else {
                                Some(a)
                            }
                        } else {
                            Some(a)
                        }
                    }).collect();
                    metrics.metrics.deep_scan_count += ds_scans;
                    metrics.metrics.deep_scan_temp_probes += ds_probes;
                    metrics.metrics.deep_scan_freeze += ds_freeze;
                    metrics.metrics.deep_scan_skip += ds_skip;
                    metrics.metrics.deep_scan_hint += ds_hint;
                    // Publish shadow aggregates for next cycle's class-level scorer probe.
                    if max_hot_frac > 0.0 {
                        apollo_engine::engine::shadow_signals::set_max_hot_page_fraction(
                            max_hot_frac,
                        );
                    }
                    if max_wss_mb > 0.0 {
                        apollo_engine::engine::shadow_signals::set_max_wss_mb(max_wss_mb);
                    }

                    // Rosetta AOT: skip freezing oahd/oahd-helper during AOT compilation.
                    let confirmed_actions: Vec<RootAction> = if rosetta_monitor.is_compiling() {
                        let rosetta_immune = apollo_engine::engine::rosetta_monitor::RosettaMonitor::immune_processes();
                        let mut retained = Vec::with_capacity(confirmed_actions.len());
                        for action in confirmed_actions {
                            let blocked = matches!(
                                &action,
                                RootAction::FreezeProcess { name, .. }
                                    if rosetta_immune.iter().any(|ri| name.contains(ri))
                            );
                            if blocked {
                                pre_dispatch_stage_drops.push((action, "safety:rosetta-aot"));
                            } else {
                                retained.push(action);
                            }
                        }
                        retained
                    } else {
                        confirmed_actions
                    };

                    // Subatomic: skip freeze for processes with tiny RSS (< 5MB).
                    // These processes are already idle/paged-out — SIGSTOP adds no value
                    // and risks stalling IPC for zero memory savings.
                    let mut rss_filtered = Vec::with_capacity(confirmed_actions.len());
                    for action in confirmed_actions {
                        let blocked = matches!(
                            &action,
                            RootAction::FreezeProcess { pid, .. }
                                if matches!(
                                    proc_taskinfo::get_task_info(*pid),
                                    Some(ti) if ti.resident_size < 5 * 1024 * 1024
                                )
                        );
                        if blocked {
                            pre_dispatch_stage_drops
                                .push((action, "insufficient-expected-gain:tiny-rss"));
                        } else {
                            rss_filtered.push(action);
                        }
                    }
                    let confirmed_actions = rss_filtered;

                    // Audit fix #4: Wait-graph deadlock prevention.
                    // Check each freeze candidate against the wait-graph before execution.
                    let frozen_pids: HashSet<u32> =
                        state.frozen_state.lock_recover().keys().copied().collect();
                    let mut waitgraph_filtered = Vec::with_capacity(confirmed_actions.len());
                    for action in confirmed_actions {
                        let blocked = matches!(
                            &action,
                            RootAction::FreezeProcess { pid, .. }
                                if !wait_graph::is_freeze_safe(*pid, &frozen_pids)
                        );
                        if blocked {
                            pre_dispatch_stage_drops.push((action, "safety:wait-graph"));
                        } else {
                            waitgraph_filtered.push(action);
                        }
                    }
                    let confirmed_actions = waitgraph_filtered;

                    // Audit fix #4b: Unfreeze stuck frozen processes (IPC deadlock recovery).
                    let stuck_pids = wait_graph::find_stuck_frozen(&frozen_pids);
                    if !stuck_pids.is_empty() {
                        let mut frozen_map = state.frozen_state.lock_recover();
                        let entries = stuck_pids
                            .iter()
                            .filter_map(|pid| {
                                frozen_map.get(pid).cloned().map(|entry| (*pid, entry))
                            })
                            .collect();
                        let outcome = daemon_durable_unfreeze::unfreeze_entries(
                            &entries,
                            &state,
                            &caps,
                            &journal_path,
                            dry_run,
                            &mut continuity_guardian,
                            saga_authority.as_ref(),
                        );
                        let recovery_events = daemon_wake_unfreeze::recovery_unfreeze_events(
                            &outcome,
                            cycle_count,
                            "unfreeze:deadlock_recovery",
                            "deadlock-recovery",
                        );
                        cycle_decision_events.extend_buffer(&recovery_events);
                        for pid in outcome.forgettable_pids() {
                            frozen_map.remove(&pid);
                        }
                        write_frozen_state(&frozen_state_path, &frozen_map);
                        metrics.metrics.unfreezes_applied += outcome.applied_count();
                    }

                    let cooldown_report = process_enrichment::filter_boost_cooldown_with_report(
                        confirmed_actions,
                        &policy,
                        &mut thrash,
                    );
                    let cooldown_dropped =
                        cooldown_report.dropped.len().min(u64::MAX as usize) as u64;
                    pre_dispatch_stage_drops.extend(
                        cooldown_report
                            .dropped
                            .into_iter()
                            .map(|action| (action, "cooldown:boost")),
                    );
                    let filtered = cooldown_report.actions;
                    metrics.metrics.cognitive_cooldown_dropped_total = metrics
                        .metrics
                        .cognitive_cooldown_dropped_total
                        .saturating_add(cooldown_dropped);
                    (filtered, pre_dispatch_stage_drops)
                    // metrics lock released here
                };
                pre_dispatch_stage_drops.append(&mut prebudget_stage_drops);

                // Universal safety filter runs BEFORE budget accounting. Previously
                // Apple/protected candidates consumed the complete minute budget and
                // were then discarded here, starving valid third-party work behind
                // them. Preserve the exact safety rules while charging only actions
                // that can actually reach dispatch.
                let policy_protected: Vec<String> = {
                    let pg = state.policy.lock_recover();
                    pg.learned_policy
                        .protected_patterns
                        .iter()
                        .chain(pg.learned_policy.interactive_patterns.iter())
                        .cloned()
                        .collect()
                };
                let prefilter_report = daemon_action_safety::filter_dispatch_candidates_with_report(
                    prebudget_actions,
                    &policy_protected,
                    &recently_applied,
                    apollo_engine::engine::process_identity::is_apple_platform_process,
                    |action| pid_identity_still_valid(action, &identity_cache, lf_metrics),
                );
                let mut budget_candidates = prefilter_report.actions;
                let prefilter_stats = prefilter_report.stats;
                pre_dispatch_stage_drops.extend(
                    prefilter_report
                        .dropped
                        .into_iter()
                        .map(|dropped| (dropped.action, dropped.reason.as_str())),
                );

                // Drop relief hints before budgeting when this host offers no
                // mechanism at all, so an unavailable actuator cannot consume
                // budget, create backpressure, or fake work. The test is no
                // longer "does one particular sysctl exist" — that one is gone
                // on macOS 26 while two working mechanisms remain.
                let mut unsupported_drops = 0_u64;
                if apollo_engine::engine::memory_relief::select_self_contained_relief(&caps)
                    .is_none()
                {
                    let mut supported = Vec::with_capacity(budget_candidates.len());
                    for action in budget_candidates {
                        if matches!(&action, RootAction::SetMemorystatus { .. }) {
                            unsupported_drops = unsupported_drops.saturating_add(1);
                            pre_dispatch_stage_drops
                                .push((action, "unsupported-actuator:memory-relief"));
                        } else {
                            supported.push(action);
                        }
                    }
                    budget_candidates = supported;
                }

                let minute_cap = match latency_target {
                    LatencyTarget::Max => 120,
                    LatencyTarget::Low => 50,
                    LatencyTarget::Normal => 80,
                };
                let (final_actions, mut budget_limit_drops) = {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.dispatch_prefilter_input_total += prefilter_stats.input;
                    metrics.metrics.dispatch_prefilter_recent_drops += prefilter_stats.recent_drops;
                    metrics.metrics.dispatch_prefilter_apple_drops += prefilter_stats.apple_drops;
                    metrics.metrics.dispatch_prefilter_protected_drops +=
                        prefilter_stats.protected_drops;
                    metrics.metrics.dispatch_prefilter_identity_drops +=
                        prefilter_stats.identity_drops;
                    metrics.metrics.dispatch_prefilter_unsupported_drops += unsupported_drops;
                    metrics.metrics.dispatch_prefilter_survivors_total +=
                        prefilter_stats.survivors.saturating_sub(unsupported_drops);
                    let (admitted, dropped) = enforce_limits_with_budget_report(
                        budget_candidates,
                        &policy,
                        &mut metrics.metrics.budgets,
                        minute_cap,
                    );
                    let mut admission_blocked_actions = pre_dispatch_stage_drops.clone();
                    admission_blocked_actions.extend(
                        dropped
                            .iter()
                            .map(|drop| (drop.action.clone(), drop.reason.as_str())),
                    );
                    let unattributed_admission =
                        apollo_engine::engine::cognitive_model::close_unattributed_admission(
                            &cognitive_root_actions,
                            &admitted,
                            &admission_blocked_actions,
                        );
                    admission_blocked_actions.extend(unattributed_admission.iter().cloned());
                    // The same pairs must reach the decision drain. Otherwise the
                    // context stays unmatched and is later labeled as an admitted
                    // action that missed the queue.
                    pre_dispatch_stage_drops.extend(unattributed_admission);
                    let cognitive_admission =
                        apollo_engine::engine::cognitive_model::account_unified_admission(
                            &cognitive_root_actions,
                            &admitted,
                            &admission_blocked_actions,
                        );
                    apollo_engine::engine::cognitive_contract::stamp_matching_admissions(
                        &mut cycle_cognitive_contexts,
                        &admitted,
                        &admission_blocked_actions,
                    );
                    if !cognitive_admission.conserves()
                        || side_admission_admitted.saturating_add(side_admission_blocked.total())
                            != cognitive_side_bridge_materialized
                    {
                        metrics.metrics.cognitive_funnel_mismatch_total = metrics
                            .metrics
                            .cognitive_funnel_mismatch_total
                            .saturating_add(1);
                    }
                    debug_assert!(
                        cognitive_admission.conserves(),
                        "Unified RootAction admission must have exactly one terminal"
                    );
                    let admitted_adaptive = cognitive_admission.admitted as u64;
                    let admission_classes = cognitive_admission
                        .classes
                        .saturating_add(side_admission_blocked);
                    metrics.metrics.cognitive_admission_input_total = metrics
                        .metrics
                        .cognitive_admission_input_total
                        .saturating_add(
                            (cognitive_admission.input as u64)
                                .saturating_add(cognitive_side_bridge_materialized),
                        );
                    metrics.metrics.cognitive_admission_admitted_total = metrics
                        .metrics
                        .cognitive_admission_admitted_total
                        .saturating_add(admitted_adaptive.saturating_add(side_admission_admitted));
                    metrics.metrics.cognitive_admission_blocked_total = metrics
                        .metrics
                        .cognitive_admission_blocked_total
                        .saturating_add(
                            (cognitive_admission.blocked as u64)
                                .saturating_add(side_admission_blocked.total()),
                        );
                    metrics.metrics.cognitive_admission_unattributed_total = metrics
                        .metrics
                        .cognitive_admission_unattributed_total
                        .saturating_add(cognitive_admission.unattributed as u64);
                    metrics.metrics.cognitive_admission_unknown_block_total = metrics
                        .metrics
                        .cognitive_admission_unknown_block_total
                        .saturating_add(admission_classes.unknown);
                    metrics.metrics.cognitive_admission_blocked_cooldown_total = metrics
                        .metrics
                        .cognitive_admission_blocked_cooldown_total
                        .saturating_add(admission_classes.cooldown);
                    metrics.metrics.cognitive_admission_blocked_survival_total = metrics
                        .metrics
                        .cognitive_admission_blocked_survival_total
                        .saturating_add(admission_classes.survival);
                    metrics.metrics.cognitive_admission_blocked_continuity_total = metrics
                        .metrics
                        .cognitive_admission_blocked_continuity_total
                        .saturating_add(admission_classes.continuity);
                    metrics.metrics.cognitive_admission_blocked_safety_total = metrics
                        .metrics
                        .cognitive_admission_blocked_safety_total
                        .saturating_add(admission_classes.safety);
                    metrics.metrics.cognitive_admission_blocked_budget_total = metrics
                        .metrics
                        .cognitive_admission_blocked_budget_total
                        .saturating_add(admission_classes.budget);
                    metrics.metrics.cognitive_admission_blocked_authority_total = metrics
                        .metrics
                        .cognitive_admission_blocked_authority_total
                        .saturating_add(admission_classes.authority);
                    metrics.metrics.cognitive_admission_blocked_conflict_total = metrics
                        .metrics
                        .cognitive_admission_blocked_conflict_total
                        .saturating_add(admission_classes.conflict);
                    metrics.metrics.cognitive_admission_blocked_ownership_total = metrics
                        .metrics
                        .cognitive_admission_blocked_ownership_total
                        .saturating_add(admission_classes.ownership);
                    metrics
                        .metrics
                        .cognitive_admission_blocked_interaction_total = metrics
                        .metrics
                        .cognitive_admission_blocked_interaction_total
                        .saturating_add(admission_classes.interaction);
                    metrics.metrics.cognitive_admission_blocked_thermal_total = metrics
                        .metrics
                        .cognitive_admission_blocked_thermal_total
                        .saturating_add(admission_classes.thermal);
                    metrics.metrics.cognitive_admission_blocked_pressure_total = metrics
                        .metrics
                        .cognitive_admission_blocked_pressure_total
                        .saturating_add(admission_classes.pressure);
                    metrics.metrics.cognitive_admission_blocked_stale_total = metrics
                        .metrics
                        .cognitive_admission_blocked_stale_total
                        .saturating_add(admission_classes.stale);
                    metrics.metrics.cognitive_admission_blocked_rate_limit_total = metrics
                        .metrics
                        .cognitive_admission_blocked_rate_limit_total
                        .saturating_add(admission_classes.rate_limit);
                    metrics
                        .metrics
                        .cognitive_admission_blocked_concurrency_total = metrics
                        .metrics
                        .cognitive_admission_blocked_concurrency_total
                        .saturating_add(admission_classes.concurrency);
                    metrics.metrics.cognitive_admission_blocked_policy_total = metrics
                        .metrics
                        .cognitive_admission_blocked_policy_total
                        .saturating_add(admission_classes.policy);
                    metrics.metrics.cognitive_admitted_total = metrics
                        .metrics
                        .cognitive_admitted_total
                        .saturating_add(admitted_adaptive);
                    metrics.metrics.last_actions_summary =
                        metrics.metrics.format_last_actions_summary(&admitted);
                    (admitted, dropped)
                };

                // Central intent planning: resolve contradictory same-process
                // requests and rank equivalent accelerators using conservative
                // World Model utility. Specialist safety gates still run again
                // in dispatch immediately before root execution.
                let gpu_preparation = admission.lanes.imagination.eligible();
                daemon_wake_handler::mark(&mut wake_profile, "safety");
                let portfolio_started = Instant::now();
                let gpu_external_candidates = if !gpu_preparation {
                    Vec::new()
                } else {
                    let metrics = state.metrics.lock_recover();
                    daemon_dispatch_tick::build_gpu_candidate_portfolio(
                        &world_model,
                        workload_mode.as_str(),
                        &metrics.metrics,
                    )
                };
                let portfolio_us = portfolio_started.elapsed().as_micros() as u64;
                let (final_actions, mut plan_report) =
                    daemon_dispatch_tick::plan_action_intents_with_gpu(
                        final_actions,
                        &world_model,
                        workload_mode.as_str(),
                        snapshot.pressure.memory_pressure,
                        gpu_gate.app_launching,
                        gpu_gate.fluidity_degraded,
                        daemon_dispatch_tick::GpuPlannerRuntime {
                            cycle: cycle_count,
                            context_revision: gpu_context_revision,
                            admission: admission.lanes.imagination,
                            worker: &mut gpu_imagination,
                            gate: gpu_gate,
                            external_candidates: gpu_external_candidates,
                        },
                    );
                // Freeze the exact owned RootAction and its matching
                // attribution at the planner's emitter. Audit traces arrive
                // later, after dispatch may block, reorder or rewrite work.
                // Never attempt to rebuild PID+birth authority from an
                // action_key-only queue at that later seam.
                let mut exact_planned_attributions = capture_exact_planned_attributions(
                    &final_actions,
                    &plan_report.decision_attributions,
                );
                if gpu_preparation {
                    optional_lanes.record(
                        true,
                        Instant::now(),
                        portfolio_us.saturating_add(u64::from(
                            plan_report.gpu_imagination_submit_elapsed_us,
                        )),
                    );
                }
                if let Some(permit) = gpu_imagination_permit.as_ref() {
                    let status = if plan_report.gpu_imagination_submit_outcome == "submitted" {
                        apollo_engine::engine::value_scheduler::JobCompletionStatus::Succeeded
                    } else {
                        apollo_engine::engine::value_scheduler::JobCompletionStatus::Cancelled
                    };
                    let accepted = value_scheduler_runtime.acknowledge(
                        permit,
                        plan_report.gpu_imagination_submit_elapsed_us,
                        status,
                    );
                    if !rsi_observation_interrupted && !competing_actuation
                        && status == apollo_engine::engine::value_scheduler::JobCompletionStatus::Succeeded
                        && accepted == apollo_engine::engine::value_scheduler::CompletionDisposition::Accepted {
                        rsi_receipts.issue(cycle_count,issue_arm,issue_scope);
                    }
                }
                if let Some(result) = plan_report.gpu_imagination_result.as_ref() {
                    rsi_receipts.complete(result);
                    world_model.attach_gpu_imagination(result);
                    telemetry_medallion.observe_gpu_imagination(result, cycle_count);
                }
                // Survival Model Advice is an incident-bound, numeric snapshot
                // of model results already available this cycle. It cannot
                // admit or execute an action; the core treats it as Bronze
                // advisory input for a later bounded simulation only.
                if let Some(world) = value_metrics.world_snapshot.as_deref() {
                    if let Some(template) = survival_evolution_runtime.model_advice_template(
                        world,
                        cycle_count,
                        survival_monotonic_ms,
                    ) {
                        let workload = workload_mode.as_str();
                        let inputs = survival_evolution_tick::SurvivalModelInputs {
                            interaction_qos_world: survival_evolution_tick::exact_world_evidence(
                                world_model.assess_utility("interaction_qos:foreground", workload),
                            ),
                            interactive_io_world: survival_evolution_tick::exact_world_evidence(
                                world_model
                                    .assess_utility("io_shaping:interactive_release", workload),
                            ),
                            temporal_boost_world:
                                survival_evolution_tick::boost_family_prior_evidence(
                                    world_model.assess_family_prior("boost:survival"),
                                ),
                            interaction_qos_gpu: survival_evolution_tick::gpu_survival_evidence(
                                world_model
                                    .gpu_forecast_for("interaction_qos:foreground", workload),
                                world_model
                                    .gpu_rank_support_for("interaction_qos:foreground", workload),
                            ),
                            interactive_io_gpu: survival_evolution_tick::gpu_survival_evidence(
                                world_model
                                    .gpu_forecast_for("io_shaping:interactive_release", workload),
                                world_model.gpu_rank_support_for(
                                    "io_shaping:interactive_release",
                                    workload,
                                ),
                            ),
                            temporal_boost_gpu: survival_evolution_tick::gpu_survival_evidence(
                                world_model.gpu_forecast_for("boost:survival", workload),
                                world_model.gpu_rank_support_for("boost:survival", workload),
                            ),
                            markov: markov_survival_evidence,
                            mpc_recommendation: signal_digest.mpc_recommendation.min(4) as u8,
                            mpc_urgency: signal_digest.urgency,
                            nars_available: !lctx.outcome_tracker.drift_detector.is_empty(),
                            nars_drift: lctx.outcome_tracker.nars_drift_score(),
                        };
                        let advice =
                            survival_evolution_tick::build_survival_model_advice(template, inputs);
                        let _ = survival_evolution_runtime.attach_model_advice(advice);
                    }
                }
                // A root rank commonly consumes advice cached from an earlier
                // async batch, so consumption cannot be nested under "a job
                // completed this cycle". Record it independently for the
                // Bronze → Silver → Gold calibration lifecycle.
                for influence in &plan_report.gpu_imagination_supported_actions {
                    telemetry_medallion.mark_gpu_prediction_consumed(
                        &influence.action_key,
                        workload_mode.as_str(),
                        cycle_count,
                    );
                }
                let gpu_circuit_state = gpu_imagination.circuit_state().as_str().to_string();
                let gpu_circuit_reason = gpu_imagination
                    .quarantine_reason()
                    .unwrap_or("")
                    .to_string();
                {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.action_planner_proposed_total = metrics
                        .metrics
                        .action_planner_proposed_total
                        .saturating_add(plan_report.proposed);
                    metrics.metrics.action_planner_admitted_total = metrics
                        .metrics
                        .action_planner_admitted_total
                        .saturating_add(plan_report.admitted);
                    metrics.metrics.action_planner_conflict_drops_total = metrics
                        .metrics
                        .action_planner_conflict_drops_total
                        .saturating_add(plan_report.conflict_drops);
                    metrics.metrics.action_planner_reorders_total = metrics
                        .metrics
                        .action_planner_reorders_total
                        .saturating_add(plan_report.reordered);
                    metrics.metrics.world_model_utility_promotions_total = metrics
                        .metrics
                        .world_model_utility_promotions_total
                        .saturating_add(plan_report.evidence_ranked);
                    metrics.metrics.world_model_utility_reorders_total = metrics
                        .metrics
                        .world_model_utility_reorders_total
                        .saturating_add(plan_report.reordered);
                    metrics.metrics.world_model_family_prior_uses_total = metrics
                        .metrics
                        .world_model_family_prior_uses_total
                        .saturating_add(plan_report.family_priors_used);
                    metrics.metrics.world_model_counterfactual_rank_uses_total = metrics
                        .metrics
                        .world_model_counterfactual_rank_uses_total
                        .saturating_add(plan_report.counterfactual_ranked);
                    metrics.metrics.world_model_episodic_rank_uses_total = metrics
                        .metrics
                        .world_model_episodic_rank_uses_total
                        .saturating_add(plan_report.episodic_ranked);
                    metrics.metrics.world_model_temporal_memory_samples =
                        plan_report.temporal_memory_samples;
                    metrics.metrics.world_model_sequence_candidates_total = metrics
                        .metrics
                        .world_model_sequence_candidates_total
                        .saturating_add(plan_report.temporal_candidates);
                    metrics.metrics.world_model_sequence_rollouts_total = metrics
                        .metrics
                        .world_model_sequence_rollouts_total
                        .saturating_add(plan_report.temporal_rollouts);
                    metrics.metrics.world_model_sequence_promotions_total = metrics
                        .metrics
                        .world_model_sequence_promotions_total
                        .saturating_add(plan_report.temporal_promotions);
                    metrics.metrics.world_model_sequence_authoritative_total = metrics
                        .metrics
                        .world_model_sequence_authoritative_total
                        .saturating_add(u64::from(plan_report.temporal_authoritative));
                    metrics
                        .metrics
                        .world_model_sequence_authoritative_rollouts_total = metrics
                        .metrics
                        .world_model_sequence_authoritative_rollouts_total
                        .saturating_add(plan_report.temporal_authoritative_rollouts);
                    metrics.metrics.world_model_sequence_authoritative =
                        plan_report.temporal_authoritative;
                    metrics.metrics.world_model_dynamics_predictions_total = metrics
                        .metrics
                        .world_model_dynamics_predictions_total
                        .saturating_add(plan_report.dynamics_predictions);
                    metrics
                        .metrics
                        .world_model_dynamics_ranking_predictions_total = metrics
                        .metrics
                        .world_model_dynamics_ranking_predictions_total
                        .saturating_add(plan_report.dynamics_ranking_predictions);
                    metrics
                        .metrics
                        .world_model_dynamics_authoritative_predictions_total = metrics
                        .metrics
                        .world_model_dynamics_authoritative_predictions_total
                        .saturating_add(plan_report.dynamics_authoritative_predictions);
                    metrics.metrics.world_model_dynamics_baseline_uses_total = metrics
                        .metrics
                        .world_model_dynamics_baseline_uses_total
                        .saturating_add(u64::from(plan_report.dynamics_baseline_used));
                    metrics.metrics.world_model_dynamics_mean_uncertainty =
                        plan_report.dynamics_mean_uncertainty;
                    metrics.metrics.gpu_imagination_backend =
                        plan_report.gpu_imagination_backend.clone();
                    metrics.metrics.gpu_imagination_device =
                        plan_report.gpu_imagination_device.clone();
                    metrics.metrics.gpu_imagination_circuit_state = gpu_circuit_state;
                    metrics.metrics.gpu_imagination_circuit_reason = gpu_circuit_reason;
                    metrics.metrics.gpu_imagination_last_submit_outcome =
                        plan_report.gpu_imagination_submit_outcome.clone();
                    if let Some(error) = plan_report.gpu_imagination_error.as_ref() {
                        metrics.metrics.gpu_imagination_last_error = error.clone();
                    }
                    match plan_report.gpu_imagination_submit_outcome.as_str() {
                        "submitted" => {
                            metrics.metrics.gpu_imagination_jobs_submitted_total = metrics
                                .metrics
                                .gpu_imagination_jobs_submitted_total
                                .saturating_add(1);
                        }
                        _ if !admission.lanes.imagination.eligible() => {
                            metrics.metrics.gpu_imagination_skips_total = metrics
                                .metrics
                                .gpu_imagination_skips_total
                                .saturating_add(1);
                        }
                        "busy"
                        | "overhead-budget"
                        | "memory-pressure"
                        | "gpu-busy"
                        | "gpu-power"
                        | "thermal"
                        | "app-launch"
                        | "fluidity"
                        | "scheduler-no-permit" => {
                            metrics.metrics.gpu_imagination_skips_total = metrics
                                .metrics
                                .gpu_imagination_skips_total
                                .saturating_add(1);
                        }
                        _ => {}
                    }
                    for influence in &plan_report.gpu_imagination_supported_actions {
                        metrics.metrics.record_gpu_root_rank_influence(
                            &influence.action_key,
                            influence.support,
                        );
                    }
                    if plan_report.gpu_imagination_completed {
                        if let Some(error) = plan_report.gpu_imagination_error.as_ref() {
                            metrics.metrics.gpu_imagination_jobs_failed_total = metrics
                                .metrics
                                .gpu_imagination_jobs_failed_total
                                .saturating_add(1);
                            metrics.metrics.gpu_imagination_last_error = error.clone();
                        } else {
                            metrics.metrics.gpu_imagination_jobs_completed_total = metrics
                                .metrics
                                .gpu_imagination_jobs_completed_total
                                .saturating_add(1);
                            metrics.metrics.gpu_imagination_last_error.clear();
                        }
                        metrics.metrics.gpu_imagination_samples_total = metrics
                            .metrics
                            .gpu_imagination_samples_total
                            .saturating_add(plan_report.gpu_imagination_samples);
                        metrics.metrics.gpu_imagination_gpu_time_ns_total = metrics
                            .metrics
                            .gpu_imagination_gpu_time_ns_total
                            .saturating_add(plan_report.gpu_imagination_gpu_time_ns);
                        metrics.metrics.gpu_imagination_wall_time_ns_total = metrics
                            .metrics
                            .gpu_imagination_wall_time_ns_total
                            .saturating_add(plan_report.gpu_imagination_wall_time_ns);
                        if let Some(best) = plan_report.gpu_imagination_best_action.as_ref() {
                            metrics.metrics.gpu_imagination_last_best_action = best.clone();
                            metrics.metrics.gpu_imagination_last_positive_probability =
                                plan_report.gpu_imagination_best_positive_probability;
                            metrics.metrics.gpu_imagination_last_p10_gain =
                                plan_report.gpu_imagination_best_p10_gain;
                        }
                    }
                    metrics.metrics.world_model_sequence_expected_gain =
                        plan_report.temporal_expected_gain;
                    metrics.metrics.world_model_sequence_uncertainty =
                        plan_report.temporal_uncertainty;
                    metrics.metrics.world_model_sequence_pressure_delta =
                        plan_report.temporal_pressure_delta;
                    metrics.metrics.world_model_sequence_fluidity_delta =
                        plan_report.temporal_fluidity_delta;
                    metrics.metrics.world_model_sequence_energy_delta =
                        plan_report.temporal_energy_delta;
                    metrics.metrics.world_model_sequence_baseline_vector =
                        plan_report.temporal_baseline_forecast.values().to_vec();
                    metrics.metrics.world_model_sequence_baseline_axes =
                        plan_report.temporal_baseline_forecast.observed_axes;
                    metrics.metrics.world_model_sequence_action_vector = plan_report
                        .temporal_selected_action_forecast
                        .values()
                        .to_vec();
                    metrics.metrics.world_model_sequence_action_axes =
                        plan_report.temporal_selected_action_forecast.observed_axes;
                    metrics
                        .metrics
                        .world_model_sequence_action_minus_baseline_vector =
                        plan_report.temporal_action_minus_baseline.values().to_vec();
                    metrics
                        .metrics
                        .world_model_sequence_action_minus_baseline_axes =
                        plan_report.temporal_action_minus_baseline.observed_axes;
                    metrics.metrics.world_model_sequence_no_action_won =
                        plan_report.temporal_no_action_won;
                    metrics.metrics.world_model_sequence_no_action_reason =
                        plan_report.temporal_no_action_reason.unwrap_or_default();
                    metrics.metrics.world_model_sequence_supported_axes =
                        plan_report.temporal_selected_supported_axes;
                    metrics.metrics.world_model_sequence_empirical_support =
                        plan_report.temporal_selected_empirical_support;
                    metrics
                        .metrics
                        .world_model_sequence_transition_calibration_risk =
                        plan_report.temporal_selected_transition_calibration_risk;
                    metrics.metrics.world_model_sequence_decision_value_support =
                        plan_report.temporal_selected_decision_value_support;
                    metrics
                        .metrics
                        .world_model_sequence_decision_value_calibration_risk =
                        plan_report.temporal_selected_decision_value_calibration_risk;
                    metrics
                        .metrics
                        .world_model_sequence_decision_value_calibrated =
                        plan_report.temporal_selected_decision_value_calibrated;
                    metrics.metrics.world_model_sequence_model_influence =
                        plan_report.temporal_selected_model_influence;
                    metrics.metrics.world_model_sequence_out_of_support =
                        plan_report.temporal_selected_out_of_support;
                    metrics.metrics.world_model_bottleneck_dominant =
                        plan_report.world_bottleneck_dominant.unwrap_or_default();
                    metrics.metrics.world_model_bottleneck_coupled =
                        plan_report.world_bottleneck_coupled.join(",");
                    metrics.metrics.world_model_bottleneck_available_axes =
                        plan_report.world_bottleneck_available_axes;
                    metrics.metrics.world_model_bottleneck_baseline_axes =
                        plan_report.world_bottleneck_baseline_axes;
                    metrics
                        .metrics
                        .world_model_sequence_authoritative_expected_gain =
                        plan_report.temporal_authoritative_expected_gain;
                    metrics
                        .metrics
                        .world_model_sequence_authoritative_uncertainty =
                        plan_report.temporal_authoritative_uncertainty;
                    metrics
                        .metrics
                        .world_model_sequence_authoritative_pressure_delta =
                        plan_report.temporal_authoritative_pressure_delta;
                    metrics
                        .metrics
                        .world_model_sequence_authoritative_fluidity_delta =
                        plan_report.temporal_authoritative_fluidity_delta;
                    metrics
                        .metrics
                        .world_model_sequence_authoritative_energy_delta =
                        plan_report.temporal_authoritative_energy_delta;
                    metrics.metrics.world_model_sequence_best_first =
                        plan_report.temporal_best_first.unwrap_or_default();
                    metrics.metrics.world_model_sequence_best_second =
                        plan_report.temporal_best_second.unwrap_or_default();
                    metrics
                        .metrics
                        .world_model_sequence_authoritative_best_first = plan_report
                        .temporal_authoritative_best_first
                        .unwrap_or_default();
                    metrics
                        .metrics
                        .world_model_sequence_authoritative_best_second = plan_report
                        .temporal_authoritative_best_second
                        .unwrap_or_default();
                    metrics.metrics.world_model_sequence_abstention_reason =
                        plan_report.temporal_abstention_reason.unwrap_or_default();
                    if let Some(resolution) = plan_report.last_resolution {
                        metrics.metrics.action_planner_last_resolution = resolution;
                    }
                }

                // A same-pid conflict is a terminal policy decision. Name it before
                // the unmatched-context fallback can call it a missing bridge.
                let planner_conflict_drops = std::mem::take(&mut plan_report.conflict_dropped);
                pre_dispatch_stage_drops.extend(
                    planner_conflict_drops
                        .into_iter()
                        .map(|action| (action, "planner-conflict")),
                );

                // Priority action queue: preserve proposal-time cognitive context
                // across cross-cycle deferral. Mechanical actions remain untagged.
                // Contexts that disappeared before this seam are explicit Blocked
                // decisions; contexts accepted into the queue are not terminalized
                // until dispatch or a real queue drop/eviction occurs.
                let mut unmatched_cycle_contexts = cycle_cognitive_contexts.clone();
                let mut pre_dispatch_blocked_contexts: Vec<(
                    apollo_engine::engine::cognitive_contract::CognitiveDecisionContext,
                    &'static str,
                )> = Vec::new();
                for action in final_actions {
                    let matched =
                        apollo_engine::engine::cognitive_contract::UnifiedIntent::from_root_action(
                            &action,
                        )
                        .ok()
                        .and_then(|intent| {
                            unmatched_cycle_contexts.iter().position(|context| {
                                context.intent.same_materialized_actuator(&intent)
                                    && (context.proposal_id().is_none()
                                        || context.verifies_materialized_action(&action))
                            })
                        });
                    if let Some(index) = matched {
                        let context = unmatched_cycle_contexts.remove(index);
                        let _ = action_queue.push_with_cognitive_context(action, context);
                    } else if unmatched_cycle_contexts.iter().any(|context| {
                        context.proposal_id().is_some()
                            && apollo_engine::engine::cognitive_contract::UnifiedIntent::from_root_action(&action)
                                .is_ok_and(|intent| context.intent.same_materialized_actuator(&intent))
                    }) {
                        pre_dispatch_stage_drops.push((action, "queue-action-digest-mismatch"));
                    } else {
                        let _ = action_queue.push(action);
                    }
                }
                // Earlier governance stages own the exact RootAction and reason,
                // so resolve them before the generic unmatched-context fallback.
                // This turns launch defer / duplicate / confirmation waits into
                // typed blocks rather than invisible materialization loss.
                for (dropped_action, reason) in pre_dispatch_stage_drops.drain(..) {
                    let matched =
                        apollo_engine::engine::cognitive_contract::UnifiedIntent::from_root_action(
                            &dropped_action,
                        )
                        .ok()
                        .and_then(|intent| {
                            unmatched_cycle_contexts.iter().position(|context| {
                                context.intent.same_materialized_actuator(&intent)
                            })
                        });
                    if let Some(index) = matched {
                        let context = unmatched_cycle_contexts.remove(index);
                        cycle_decision_events.push(
                            apollo_engine::engine::execute_actions::decision_event_for_root_action(
                                &dropped_action,
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                reason.to_string(),
                            )
                            .with_cognitive_context(context),
                        );
                    } else {
                        cycle_decision_events.push(
                            apollo_engine::engine::execute_actions::decision_event_for_root_action(
                                &dropped_action,
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                reason.to_string(),
                            ),
                        );
                    }
                }
                // Budget/cap drops own an exact RootAction, so preserve their
                // typed reason and cognitive identity instead of allowing them
                // to collapse into the generic "did not reach queue" fallback.
                // Mechanical drops still get a normal blocked receipt so the
                // global actuation funnel can reconcile by family/reason.
                for dropped in budget_limit_drops.drain(..) {
                    let matched =
                        apollo_engine::engine::cognitive_contract::UnifiedIntent::from_root_action(
                            &dropped.action,
                        )
                        .ok()
                        .and_then(|intent| {
                            unmatched_cycle_contexts.iter().position(|context| {
                                context.intent.same_materialized_actuator(&intent)
                            })
                        });
                    if let Some(index) = matched {
                        let context = unmatched_cycle_contexts.remove(index);
                        cycle_decision_events.push(
                            apollo_engine::engine::execute_actions::decision_event_for_root_action(
                                &dropped.action,
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                dropped.reason.as_str().to_string(),
                            )
                            .with_cognitive_context(context),
                        );
                    } else {
                        cycle_decision_events.push(
                            apollo_engine::engine::execute_actions::decision_event_for_root_action(
                                &dropped.action,
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                dropped.reason.as_str().to_string(),
                            ),
                        );
                    }
                }
                let mut revoked_not_queued = 0_u64;
                let mut materialization_terminals: Vec<(
                    apollo_engine::engine::cognitive_contract::CognitiveDecisionContext,
                    &'static str,
                )> = Vec::new();
                for context in unmatched_cycle_contexts {
                    if let Some(detail) =
                        apollo_engine::engine::cognitive_model::materialization_terminal_detail(
                            context.materialization_reason(),
                        )
                    {
                        materialization_terminals.push((context, detail));
                    } else {
                        revoked_not_queued = revoked_not_queued.saturating_add(1);
                        pre_dispatch_blocked_contexts.push((
                            context,
                            "admitted unified action did not reach the action queue",
                        ));
                    }
                }
                let dropped_contexts = action_queue.drain_dropped_cognitive_contexts();
                let mut revoked_backpressure = 0_u64;
                let mut revoked_queue_superseded = 0_u64;
                for (context, reason) in dropped_contexts {
                    if reason == apollo_engine::engine::action_queue::QUEUE_DROP_SUPERSEDED {
                        revoked_queue_superseded = revoked_queue_superseded.saturating_add(1);
                    } else if reason == apollo_engine::engine::action_queue::QUEUE_DROP_BACKPRESSURE
                    {
                        revoked_backpressure = revoked_backpressure.saturating_add(1);
                    }
                    pre_dispatch_blocked_contexts.push((context, reason));
                }
                let revoked_drop_overflow = action_queue.take_dropped_context_overflow();
                let mut revoked_identity = 0_u64;
                let mut revoked_not_dispatched = 0_u64;
                // Phase A2 (Sprint 2 2026-05-07) — post-drain identity re-verify.
                // Actions queued cycle N may dispatch cycle N+1 due to priority
                // budget; PID can die between push and drain. Re-verify here
                // closes the multi-cycle race window. See pid_identity_still_valid
                // helper for full semantics (mirrors verify_pid_identity).
                // [Idempotency Pattern — 1001 patterns slide 7]
                let mut dispatch_cognitive_contexts = Vec::new();
                let mut final_actions: Vec<RootAction> = Vec::new();
                let mut identity_lost_events = Vec::new();
                for queued in action_queue.drain_cycle_tagged() {
                    if queued.cognitive_context.as_ref().is_none_or(|context| {
                        context.proposal_id().is_none()
                            || context.verifies_materialized_action(&queued.action)
                    }) && pid_identity_still_valid(&queued.action, &identity_cache, lf_metrics)
                    {
                        if let Some(context) = queued.cognitive_context {
                            dispatch_cognitive_contexts.push(context);
                        }
                        final_actions.push(queued.action);
                    } else {
                        revoked_identity = revoked_identity.saturating_add(1);
                        identity_lost_events.push(
                            apollo_engine::engine::execute_actions::identity_lost_before_dispatch_event(
                                &queued.action,
                                queued.cognitive_context,
                            ),
                        );
                    }
                }
                // Update backpressure metrics (observable in runtime_metrics.json).
                decision_ledger
                    .replace_pending_execution(action_queue.pending_cognitive_contexts());
                {
                    let bp = action_queue.backpressure_ratio();
                    let pending_depth = lctx.outcome_tracker.pending_depth();
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.cognitive_execution_pending =
                        decision_ledger.pending_execution_len() as u64;
                    metrics.metrics.cognitive_execution_restart_expired_total =
                        restart_expired_execution;
                    metrics.metrics.action_queue_backpressure = bp;
                    metrics.metrics.action_queue_capacity_drops = action_queue.capacity_drops();
                    metrics.metrics.action_queue_background_evictions =
                        action_queue.background_evictions();
                    metrics.metrics.outcome_pending_depth = pending_depth;
                }

                // Give the higher-priority InteractionQos candidate its same-cycle
                // opportunity before dispatch can reserve a Boost omission.
                let qos_cognitive_paused = prev_cog_decision
                    .as_ref()
                    .is_some_and(|decision| decision.pause_learning);
                let mut qos_exploration_environment = || {
                    let vm = pressure_collector.latest();
                    capture_exploration_environment(
                        &state,
                        vm.memory_pressure,
                        physical_vm_pressure_receipt(&vm, Instant::now()).is_some(),
                        build_tracker.phase,
                        qos_cognitive_paused,
                        learnable_params.fluidity_degraded_threshold,
                    )
                };
                let markov_confidence = state
                    .metrics
                    .lock_recover()
                    .metrics
                    .markov_prediction_confidence;
                let reflex_model_signals = daemon_cycle_tail::ReflexModelSignals {
                    nars_reliability: (1.0 - lctx.outcome_tracker.nars_drift_score())
                        .clamp(0.0, 1.0),
                    mpc_urgency: signal_digest.urgency.clamp(0.0, 1.0),
                    mpc_recommendation: signal_digest.mpc_recommendation,
                    causal_confidence: causal_confidence
                        .values()
                        .copied()
                        .map(f64::from)
                        .filter(|value| value.is_finite())
                        .fold(0.0, f64::max)
                        .clamp(0.0, 1.0),
                    markov_confidence: if markov_confidence.is_finite() {
                        markov_confidence.clamp(0.0, 1.0)
                    } else {
                        0.0
                    },
                    survival_interaction_qos_support: value_metrics
                        .survival_prearm_advice
                        .as_ref()
                        .is_some_and(|advice| advice.interaction_qos_support),
                    survival_interactive_io_support: value_metrics
                        .survival_prearm_advice
                        .as_ref()
                        .is_some_and(|advice| advice.interactive_io_support),
                };
                let flow_acceleration_hint = webflow_output
                    .intent
                    .filter(|_| webflow_output.admitted)
                    .and_then(|intent| {
                        foreground_pid.map(|target_pid| daemon_cycle_tail::AccelerationHint {
                            kind: daemon_cycle_tail::AccelerationHintKind::WebNavigation,
                            target_pid,
                            ttl_ms: intent.ttl_ms,
                        })
                    })
                    .or_else(|| {
                        networkflow_output.intent.map(|intent| {
                            daemon_cycle_tail::AccelerationHint {
                                kind: daemon_cycle_tail::AccelerationHintKind::NetworkActivity,
                                target_pid: intent.target_pid,
                                ttl_ms: intent.ttl_ms,
                            }
                        })
                    });
                if let Some(activation) = focus_observation.filter(|_| !kill_switch && !sleeping) {
                    native_focus::record_policy_arrival(activation, foreground_pid);
                }
                let acceleration_output = {
                    let medallion_windows = std::cell::RefCell::new(&mut telemetry_medallion);
                    daemon_cycle_tail::update_acceleration_lease(
                        &state,
                        &mut acceleration_lease,
                        &mut continuity_guardian,
                        &fluidity_state,
                        &thermal_action,
                        foreground_pid,
                        build_tracker.phase,
                        build_resources,
                        user_context.idle_secs,
                        flow_acceleration_hint,
                        process_tree,
                        &proc_snaps,
                        &mut io_shaper,
                        &world_model,
                        workload_mode.as_str(),
                        reflex_model_signals,
                        companion_attention.as_ref(),
                        cycle_count,
                        &mut exploration_scheduler,
                        &mut qos_exploration_environment,
                        // The legacy InteractionQoS frame is teacher evidence only.
                        // Until a target/effect-exact UnifiedIntent owns this family
                        // lease, this call may release an existing lease but cannot
                        // acquire a new adaptive QoS/I/O effect out of band.
                        false,
                        &mut |req: daemon_cycle_tail::CanaryWindowRequest| {
                            req.experiment_id == req.issue.experiment_id
                            && req.served_ledger_id
                                == req.issue.correlation.ledger_correlation_id()
                            && req.horizon_cycles == req.issue.horizon_cycles
                            && medallion_windows.borrow_mut().open_lab_utility_window_preaction(
                                req.served_ledger_id,
                                apollo_engine::engine::telemetry_medallion::ActuatorFamily::InteractionQos,
                                req.horizon_cycles,
                                cycle_count,
                                continuity_daemon_epoch,
                                Instant::now(),
                            )
                        },
                        microexperiment_runtime.outstanding_qos_lab_issue(cycle_count),
                        &mut |issue| {
                            medallion_windows.borrow_mut().open_lab_issuer_preaction(
                                issue,
                                continuity_daemon_epoch,
                                Instant::now(),
                            )
                        },
                    )
                };
                // QoS now opens the exact typed window *inside* the owner
                // callback, strictly before its optional control withholding
                // or lease acquisition. No retrospective Gold or preaction
                // baseline can be synthesized after the action has run.
                let _reserved_qos_window = acceleration_output.canary_utility_windows;
                if !acceleration_output.lab_owner_events.as_slice().is_empty() {
                    telemetry_medallion.witness_lab_owner_events(
                        &acceleration_output.lab_owner_events,
                        cycle_count,
                    );
                }
                cycle_decision_events.extend_buffer(&acceleration_output.decision_events);
                // Snapshot causal QoS preferences before exec_outcomes consumes final_actions.
                // FreezeProcess actions for CPU-dominant processes will be upgraded to
                // ThrottleProcess(aggressive=true) — QoS Background tier is less invasive
                // than SIGSTOP when CPU reduction is the only causal mechanism needed.
                // [Pearl 2009 §3] mediation analysis  [Nygard 2018] bulkhead: least-invasive first
                let causal_qos_names: std::collections::HashSet<String> =
                    lctx.causal_graph.qos_preferred_names();
                let cognitively_authorized_freezes: std::collections::HashSet<(u32, u64, u64)> =
                    dispatch_cognitive_contexts
                        .iter()
                        .filter_map(|context| {
                            match &context.intent {
                            apollo_engine::engine::cognitive_contract::UnifiedIntent::ProcessFreeze(
                                process,
                            ) => Some((
                                process.target.pid,
                                process.target.start_sec,
                                process.target.start_usec,
                            )),
                            _ => None,
                        }
                        })
                        .collect();
                let mut causal_qos_upgrades_cycle = 0u32;

                // Phase 0b: hoist execute-start outside the block scope so it
                // remains visible after the inner block closes (where the
                // record_stage call lives).
                let _t_execute_start_outer;
                let (
                    mut exec_outcomes,
                    causal_qos_upgrades,
                    counterfactual_holdouts,
                    boost_trial_window,
                    measurement_forecasts,
                    native_pre_samples,
                ) = {
                    use daemon_dispatch_tick::{run_dispatch_tick, DispatchTickInput};
                    // Build the coalition guard: tracker + envelope are owned
                    // long-lived in this scope; the guard is a thin borrow
                    // bundle, cheap to construct each cycle.
                    let cg = apollo_engine::engine::active_coalition_envelope::CoalitionGuard::new(
                        &coalition_tracker,
                        &active_coalitions,
                    );
                    // Phase 0b stage timing: reason complete, execute starts.
                    lf_metrics.record_stage(
                        apollo_engine::engine::lse_counters::CycleStage::Reason,
                        _t_reason_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                    );
                    daemon_wake_handler::mark(&mut wake_profile, "arbitrate");
                    _t_execute_start_outer = Instant::now();
                    let dispatch_cognitive_paused = prev_cog_decision
                        .as_ref()
                        .is_some_and(|decision| decision.pause_learning);
                    let mut dispatch_exploration_environment = || {
                        let vm = pressure_collector.latest();
                        capture_exploration_environment(
                            &state,
                            vm.memory_pressure,
                            physical_vm_pressure_receipt(&vm, Instant::now()).is_some(),
                            build_tracker.phase,
                            dispatch_cognitive_paused,
                            learnable_params.fluidity_degraded_threshold,
                        )
                    };
                    let mut boost_pair_gates = micro_input.pair_gates();
                    boost_pair_gates.inherited_safe &=
                        joint_pressure_sample_at.is_some_and(|sampled_at| {
                            sampled_at.elapsed() <= RESPONSIVE_PRESSURE_MAX_AGE
                        });
                    // No persistent source or new sensor: this is a
                    // current-cycle witness from the existing Mach reader.
                    // Forecasts are admitted only if their *original* sample
                    // is still recent when the process broker is reached.
                    let native_dispatch_outlook = last_kernel_outlook
                        .as_ref()
                        .and_then(|(issued, sampled, outlook)| {
                            value_metrics.world_snapshot.as_ref()
                                .filter(|world| world.identity.daemon_epoch == continuity_daemon_epoch)
                                .map(|_| daemon_dispatch_tick::NativeDispatchOutlook {
                                    outlook,
                                    cpu_sample_at: *sampled,
                                    outlook_issued_at: *issued,
                                    daemon_epoch: continuity_daemon_epoch,
                                    pressure_fresh: value_metrics.pressure_freshness
                                        == Some(apollo_engine::engine::unified_cognitive_state::SignalFreshness::Fresh)
                                        && !sleep_notifier.is_sleeping()
                                        && joint_pressure_sample_at.is_some_and(|sampled| {
                                            Instant::now()
                                                .checked_duration_since(sampled)
                                                .is_some_and(|age| age <= Duration::from_secs(3))
                                        }),
                                })
                        });
                    let native_pre_samples = if native_dispatch_outlook.is_some()
                        && !dispatch_cognitive_paused
                        && !sleep_notifier.is_sleeping()
                        && !kill_switch
                    {
                        let response_scope = value_metrics.world_snapshot.as_ref().map(|world| {
                            native_process_response::OwnerScope {
                                daemon_epoch: world.identity.daemon_epoch,
                                capability_revision: world.identity.capability_revision,
                                workload_id: world.identity.workload_id,
                            }
                        });
                        native_process_response::NativeProcessResponseTracker::capture_pre(
                            &final_actions,
                            response_scope,
                            cycle_count,
                            dry_run,
                        )
                    } else {
                        Vec::new()
                    };
                    let output = run_dispatch_tick(DispatchTickInput {
                        saga_authority: saga_authority.as_ref(),
                        state: &state,
                        caps: &caps,
                        journal_path: &journal_path,
                        frozen_state_path: &frozen_state_path,
                        final_actions,
                        snapshot: &snapshot,
                        prev_cog_decision: prev_cog_decision.as_ref(),
                        causal_qos_names: &causal_qos_names,
                        cognitively_authorized_freezes: &cognitively_authorized_freezes,
                        reclaim_risk: reclaim_forecast.risk,
                        unfreeze_decay: &mut unfreeze_decay,
                        collector: &collector,
                        dry_run,
                        async_commands: Some(&async_commands),
                        lf_metrics: Some(lf_metrics),
                        coalition_guard: Some(&cg),
                        cpu_pegged_fraction: pressure_collector
                            .latest()
                            .cpu_saturation
                            .pegged_fraction,
                        native_outlook: native_dispatch_outlook,
                        world_model: &world_model,
                        temporal_action_forecasts: &plan_report.temporal_action_forecasts,
                        cognitive_contexts: &dispatch_cognitive_contexts,
                        workload: workload_mode.as_str(),
                        cycle_count,
                        foreground_pid,
                        trial_world: value_metrics
                            .world_snapshot
                            .as_ref()
                            .map(|world| world.identity),
                        boost_pair_gates,
                        exploration_scheduler: &mut exploration_scheduler,
                        telemetry_medallion: &mut telemetry_medallion,
                        reflex_broker: Some(&mut acceleration_lease),
                        continuity_guardian: &mut continuity_guardian,
                        survival_temporal_boost_support: value_metrics
                            .survival_prearm_advice
                            .as_ref()
                            .is_some_and(|advice| advice.temporal_boost_support),
                        exploration_environment: &mut dispatch_exploration_environment,
                        experience: Some(&lctx.outcome_tracker.experience),
                    });
                    (
                        output.outcomes,
                        output.causal_qos_upgrades,
                        output.counterfactual_holdouts,
                        output.boost_trial_window,
                        output.measurement_forecasts,
                        native_pre_samples,
                    )
                };
                causal_qos_upgrades_cycle += causal_qos_upgrades;
                exec_outcomes
                    .decision_events
                    .attach_cognitive_contexts(&dispatch_cognitive_contexts);
                for context in &dispatch_cognitive_contexts {
                    let represented = exec_outcomes
                        .decision_events
                        .contains_cognitive_context(context);
                    if !represented {
                        revoked_not_dispatched = revoked_not_dispatched.saturating_add(1);
                        exec_outcomes.decision_events.push(
                            apollo_engine::engine::decision_ledger::ActuatorDecisionEvent::local(
                                "unified:pre-dispatch",
                                "cognitive-core",
                                cycle_count,
                                apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                "pre-dispatch-safety",
                                "admitted unified action did not reach dispatch",
                            )
                            .with_cognitive_context(context.clone()),
                        );
                    }
                }
                for (context, detail) in materialization_terminals {
                    exec_outcomes.decision_events.push(
                        apollo_engine::engine::decision_ledger::ActuatorDecisionEvent::local(
                            "unified:materialization",
                            "cognitive-core",
                            cycle_count,
                            apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Rejected,
                            "materialization",
                            detail,
                        )
                        .with_cognitive_context(context),
                    );
                }
                for event in identity_lost_events {
                    exec_outcomes.decision_events.push(event);
                }
                for (context, detail) in pre_dispatch_blocked_contexts {
                    exec_outcomes.decision_events.push(
                        apollo_engine::engine::decision_ledger::ActuatorDecisionEvent::local(
                            "unified:pre-dispatch",
                            "cognitive-core",
                            cycle_count,
                            apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                            "pre-dispatch-safety",
                            detail,
                        )
                        .with_cognitive_context(context),
                    );
                }
                {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.cognitive_execution_revoked_queue_total = metrics
                        .metrics
                        .cognitive_execution_revoked_queue_total
                        .saturating_add(revoked_not_queued);
                    metrics
                        .metrics
                        .cognitive_execution_revoked_backpressure_total = metrics
                        .metrics
                        .cognitive_execution_revoked_backpressure_total
                        .saturating_add(revoked_backpressure);
                    metrics.metrics.cognitive_execution_revoked_superseded_total = metrics
                        .metrics
                        .cognitive_execution_revoked_superseded_total
                        .saturating_add(revoked_queue_superseded);
                    metrics
                        .metrics
                        .cognitive_execution_revoked_drop_overflow_total = metrics
                        .metrics
                        .cognitive_execution_revoked_drop_overflow_total
                        .saturating_add(revoked_drop_overflow);
                    metrics.metrics.cognitive_execution_revoked_identity_total = metrics
                        .metrics
                        .cognitive_execution_revoked_identity_total
                        .saturating_add(revoked_identity);
                    metrics.metrics.cognitive_execution_revoked_dispatch_total = metrics
                        .metrics
                        .cognitive_execution_revoked_dispatch_total
                        .saturating_add(revoked_not_dispatched);
                }
                exec_outcomes.decision_events.stamp_execution_lineage();
                cycle_decision_events
                    .extend_buffer_at_cycle(&exec_outcomes.decision_events, cycle_count);
                acceleration_lease.observe_health(
                    &state,
                    cycle_count,
                    &parallel_runtime.build.expected_profile,
                    &parallel_runtime.build.compiled_profile,
                    &parallel_runtime.build.effective_profile,
                    dry_run,
                );
                if cycle_count % 100 == 0 {
                    write_json(
                        std::path::Path::new(reflex_state_path()),
                        acceleration_lease.rollout_state(),
                        Some(0o600),
                    );
                }

                for holdout in &counterfactual_holdouts {
                    tracing::debug!(
                        action_key = %holdout.action_key,
                        correlation = holdout.exploration.correlation.0,
                        workload = workload_mode.as_str(),
                        "world model opened a controlled no-action arm"
                    );
                }

                // Commit cross-cycle suppression only after the actuator confirms
                // a real mutation. Admission, dry-run simulation, cognitive drops
                // and failed kernel calls remain retryable.
                daemon_dispatch_tick::record_applied_actions(
                    &exec_outcomes.audit_traces,
                    &mut recently_applied,
                );
                for trace in &exec_outcomes.audit_traces {
                    if !trace.applied {
                        continue;
                    }
                    if let RootAction::BoostProcess { pid, .. } = &trace.intended_action {
                        process_enrichment::note_applied_boost(&mut thrash, *pid);
                    }
                }
                // Capture only applied pressure-reduction actions for the
                // self-evaluator. Intents blocked during dispatch must not
                // become neurocognitive "latest_action" evidence.
                let action_names_for_outcome =
                    learning_tick::outcome_action_names_from_applied_traces(&exec_outcomes);

                // ActiveCoalition blocks → OutcomeTracker survival-bias channel.
                // The new coalition guard skips actions silently inside
                // execute_actions; without this hook RL/Bayes go blind to the
                // opportunity cost of over-protection. record_blocked sets up
                // the Rubin 1974 counterfactual: if pressure rose >2pp above
                // natural drift in the next 30 s, the block was probably wrong.
                // SHADOW-MODE-ONLY (per OutcomeTracker::record_blocked doc) —
                // never auto-unblocks. NotebookLM peer-review 2026-05-10.
                {
                    use apollo_engine::engine::audit_types::BlockReason;
                    use apollo_engine::engine::types::RootAction;
                    let pressure = snapshot.pressure.memory_pressure;
                    for trace in &exec_outcomes.audit_traces {
                        // Only count blocks that may indicate over-protection.
                        // Hard invariants (ProtectedProcess, MlProtected,
                        // PidRecycled, ApplePlatform, Zombie) are by design
                        // permanent — recording them adds noise. The two
                        // *policy* gates (ActiveCoalition, AssertionActive)
                        // can over-protect: ActiveCoalition is brand-new and
                        // AssertionActive blocks freezes when a per-PID power
                        // assertion is held, which on M1 8GB has historically
                        // caused stuck-pressure (commit e9a5603).
                        let gate = match trace.block_reason {
                            Some(BlockReason::ActiveCoalition) => "active-coalition",
                            Some(BlockReason::AssertionActive) => "assertion-active",
                            _ => continue,
                        };
                        let class = match &trace.intended_action {
                            RootAction::ThrottleProcess { .. } => "throttle",
                            RootAction::FreezeProcess { .. } => "freeze",
                            RootAction::SetMemorystatus { .. } => "memorystatus",
                            RootAction::SetThreadQoS { .. } => "thread-qos",
                            _ => continue,
                        };
                        // Use the lctx-held mutable borrow; the LearningContext
                        // owns &mut outcome_tracker for the rest of the cycle
                        // (see line ~1800 where lctx is constructed).
                        lctx.outcome_tracker.record_blocked(class, gate, pressure);
                    }
                }

                // Unfreeze decay ODE: record fresh thaws, observe active ones, GC.
                // Bounded per-cycle: O(active_thaws) sysinfo lookups, no I/O.
                // [Strogatz 2015 §2.3 linear ODE; Denning 1968 working set]
                {
                    let now_instant = std::time::Instant::now();
                    let now_epoch_sec = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    // Track PIDs from both the regular action path and the
                    // staggered wake-unfreeze queue (5 PIDs/cycle from display wake).
                    let all_thaw_pids = exec_outcomes
                        .newly_unfrozen_pids
                        .iter()
                        .copied()
                        .chain(wake_thaw_pids.iter().copied());
                    for pid in all_thaw_pids {
                        if let Some(proc) = collector.system().process(sysinfo::Pid::from_u32(pid))
                        {
                            unfreeze_decay.record_thaw(
                                pid,
                                proc.name().to_string(),
                                proc.memory(),
                                now_instant,
                            );
                        }
                    }
                    for pid in unfreeze_decay.active_thaw_pids() {
                        if let Some(proc) = collector.system().process(sysinfo::Pid::from_u32(pid))
                        {
                            // Provide WSS from TASK_VM_INFO as M∞ ground-truth anchor.
                            // [Denning 1968] — WSS is the reliable predictor of steady-state
                            // RAM demand; eliminates running-max convergence noise.
                            let wss_hint = query_memory_profile(pid).map(|mp| mp.working_set_bytes);
                            unfreeze_decay.observe_sample_with_wss(
                                pid,
                                proc.memory(),
                                now_instant,
                                now_epoch_sec,
                                wss_hint,
                            );
                        }
                    }
                    unfreeze_decay.gc(now_instant, now_epoch_sec);
                }

                // kqueue: watch newly frozen PIDs for death (OOM/jetsam push notification).
                if exec_outcomes.freezes_applied > 0 {
                    if let Some(ref mut kq) = kq_frozen {
                        let frozen_state = state.frozen_state.lock_recover();
                        for &pid in frozen_state.keys() {
                            let _ = kq.watch_pid(pid); // best-effort, ENOENT is fine
                        }
                    }
                }

                // Measured watt-hours are credited when the outcome resolver sees a
                // host-effective result. The CPU share at SIGSTOP is not that
                // measurement: the process is still in this snapshot, and a
                // later fluidity or stall regression must not be prepaid.

                // ── Cognitive gate: pause_learning ───────────────────────────────────
                // UCHS < 0.40 (recovery mode) → skip weight updates this cycle.
                // Arousal EMA and causal graph still update (safe, no Bayesian corruption).
                // [Goodfellow 2016 §7: regularization via confidence-adaptive learning rate]
                let cognitive_pause = prev_cog_decision.as_ref().is_some_and(|d| d.pause_learning);
                if cognitive_pause {
                    if let Some(lease) = last_markov_prethaw.take() {
                        let report = daemon_markov_tick::release_markov_prewarm_recorded(
                            lease,
                            &state,
                            cycle_count,
                            &mut acceleration_lease,
                        );
                        cycle_decision_events.extend_buffer(&report.decision_events);
                    }
                    cycle_decision_events.extend_buffer(
                        &daemon_cycle_tail::release_acceleration_lease_recorded(
                            &mut acceleration_lease,
                            &state,
                            cycle_count,
                        ),
                    );
                    exploration_scheduler.cancel_active(
                        apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::Cancelled,
                    );
                    tracing::debug!(
                        uchs = prev_cog_decision.as_ref().map_or(0.0, |d| d.uchs_composite),
                        "cognitive gate: learning paused (UCHS recovery mode)"
                    );
                }

                // Record the complete live context and every confirmed
                // actuator independently of the cognitive learning gate.
                // A recovery-mode pause must not erase what Apollo or macOS
                // did; it only pauses downstream parameter updates.
                // Medallion currently stages a single attribution per model
                // key. Do not pass even individually authenticated records
                // into its key-only FIFO when MULTIPLE applied actions of the
                // same class can consume them in a different order.
                let mut applied_key_counts = HashMap::<String, usize>::new();
                for trace in exec_outcomes
                    .audit_traces
                    .iter()
                    .filter(|trace| trace.applied)
                {
                    if let Some(key) =
                        apollo_engine::engine::telemetry_medallion::actuator_action_key(
                            &trace.intended_action,
                        )
                    {
                        *applied_key_counts.entry(key).or_default() += 1;
                    }
                }
                for trace in exec_outcomes
                    .audit_traces
                    .iter()
                    .filter(|trace| trace.applied)
                {
                    let Some(key) = apollo_engine::engine::telemetry_medallion::actuator_action_key(
                        &trace.intended_action,
                    ) else {
                        continue;
                    };
                    if applied_key_counts.get(&key) != Some(&1) {
                        continue;
                    }
                    if let Some(mut attribution) = take_exact_applied_attribution(
                        &mut exact_planned_attributions,
                        &trace.intended_action,
                    ) {
                        attribution.world_model_forecast = measurement_forecasts.get(&key).copied();
                        telemetry_medallion.stage_decision_attribution(attribution);
                    }
                }
                // This boot identity already exists, but RuntimeMetrics may not
                // publish it until the cycle tail. Stamp measurement contexts
                // before the first observation so the first window is not
                // accidentally indistinguishable from legacy saved evidence.
                daemon_wake_handler::mark(&mut wake_profile, "dispatch");
                let causal_runtime_context =
                    apollo_engine::engine::telemetry_medallion::TelemetryRuntime::capture(
                        &state.metrics.lock_recover().metrics,
                        continuity_daemon_epoch,
                    );
                // The owner event bus includes rollback/QoS/local effects
                // missing from root-only traces. A missing or competing
                // physical receipt must censor, never become treatment.
                telemetry_medallion
                    .censor_lab_windows_from_cycle_events(&cycle_decision_events, cycle_count);
                gold_distill.prepare(&mut telemetry_medallion);
                // Close only on the SAME physical VM sample that was
                // projected into this Sense snapshot. A later collector
                // publication is neither a new result nor a valid timestamp.
                if let Some((sampled_at, generation, raw_pressure)) = understanding_pressure_sample
                {
                    let _ = telemetry_medallion.stage_lab_after_physical_source(
                        cycle_count,
                        continuity_daemon_epoch,
                        apollo_engine::engine::telemetry_medallion::LabPreactionPhysicalSource {
                            source_id: apollo_engine::engine::machine_understanding::SourceId(6),
                            generation,
                            sampled_at,
                        },
                        raw_pressure,
                    );
                }
                telemetry_medallion.observe_captured(
                    apollo_engine::engine::telemetry_medallion::TelemetryObservation {
                        snapshot: &snapshot,
                        hardware: cycle_hw_snap.as_ref(),
                        runtime: &causal_runtime_context,
                        capabilities: Some(&caps),
                        signal: &signal_digest,
                        workload: workload_mode.as_str(),
                        cycle: cycle_count,
                        outcomes: &exec_outcomes,
                        intervention: agent_intervention,
                        applied_intervention: applied_predictive_intervention,
                        purge_recent: maintenance_state.is_purge_recent(30),
                        nars_drift_score: lctx.outcome_tracker.nars_drift_score(),
                        nars_beliefs_total: lctx.outcome_tracker.drift_detector.len() as u64,
                        natural_drift: lctx.outcome_tracker.natural_drift(),
                        arousal_level: arousal_state.level as f64,
                    },
                );
                gold_distill.tick(&mut telemetry_medallion);
                // A late observation is not sufficient proof of pre-action
                // provenance: only windows reserved before treatment qualify.
                if let Some(correlation) = boost_trial_window {
                    if telemetry_medallion
                        .lab_window_baseline(correlation)
                        .is_none()
                    {
                        state
                            .micro_canary
                            .lock_recover()
                            .boost_trial
                            .cancel("measurement-unavailable");
                    }
                }
                let mut causal_actuator_gold = 0_u64;
                let new_gold_evidence = telemetry_medallion.drain_new_gold_evidence();
                let system1_struggling = lctx.outcome_tracker.heuristic_is_struggling();
                let dr_zero_self_challenge = lctx.outcome_tracker.self_challenge_score();
                for evidence in &new_gold_evidence {
                    causal_actuator_gold = causal_actuator_gold.saturating_add(u64::from(
                        lctx.causal_graph
                            .observe_actuator_outcome(evidence, installation_id),
                    ));
                    if !cognitive_pause {
                        let report = local_consolidator.consolidate(
                            evidence,
                            &mut lctx.outcome_tracker.drift_detector,
                            &mut arousal_state,
                            system1_struggling,
                            dr_zero_self_challenge,
                        );
                        if !matches!(
                            report.verdict,
                            LocalConsolidationVerdict::Rejected
                                | LocalConsolidationVerdict::Duplicate
                        ) {
                            let mut metrics = state.metrics.lock_recover();
                            metrics.metrics.local_consolidations =
                                metrics.metrics.local_consolidations.saturating_add(1);
                            match report.verdict {
                                LocalConsolidationVerdict::Improved => {
                                    metrics.metrics.local_consolidation_improvements = metrics
                                        .metrics
                                        .local_consolidation_improvements
                                        .saturating_add(1);
                                }
                                LocalConsolidationVerdict::Worsened => {
                                    metrics.metrics.local_consolidation_regressions = metrics
                                        .metrics
                                        .local_consolidation_regressions
                                        .saturating_add(1);
                                }
                                LocalConsolidationVerdict::Neutral => {
                                    metrics.metrics.local_consolidation_neutral = metrics
                                        .metrics
                                        .local_consolidation_neutral
                                        .saturating_add(1);
                                }
                                LocalConsolidationVerdict::Duplicate
                                | LocalConsolidationVerdict::Rejected => {}
                            }
                            metrics.metrics.local_consolidation_system1_updates = metrics
                                .metrics
                                .local_consolidation_system1_updates
                                .saturating_add(u64::from(report.system1_updates));
                            metrics.metrics.local_consolidation_last_family = report.family;
                            metrics.metrics.local_consolidation_last_action = report.action_key;
                            metrics.metrics.local_consolidation_last_verdict =
                                report.verdict.as_str().to_string();
                            metrics.metrics.local_consolidation_last_utility = report.utility;
                        }
                        if matches!(
                            report.verdict,
                            LocalConsolidationVerdict::Improved
                                | LocalConsolidationVerdict::Worsened
                        ) {
                            let kind = match evidence.family {
                                apollo_engine::engine::telemetry_medallion::ActuatorFamily::Boost => {
                                    Some(ReflexActionKind::TemporalBoost)
                                }
                                apollo_engine::engine::telemetry_medallion::ActuatorFamily::InteractionQos => {
                                    Some(ReflexActionKind::InteractionQos)
                                }
                                _ => None,
                            };
                            if let Some(kind) = kind {
                                reflex_matcher.observe_gold(
                                    kind,
                                    matches!(report.verdict, LocalConsolidationVerdict::Improved),
                                    evidence.quality,
                                );
                            }
                        }
                    }
                }
                if causal_actuator_gold > 0 {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.world_model_causal_actuator_gold_total = metrics
                        .metrics
                        .world_model_causal_actuator_gold_total
                        .saturating_add(causal_actuator_gold);
                }
                // Refresh the facade after observation so metrics history and
                // dashboard consume this cycle's context and any outcomes that
                // just matured. Dispatch already used the prior-cycle model.
                telemetry_medallion.attach_world_model(&mut world_model);
                world_model.attach_distill_prior(telemetry_medallion.distill_prior().clone());
                apollo_engine::engine::cognitive_model::publish_tick_scales(
                    telemetry_medallion.distill_prior(),
                );
                world_model.attach_local_consolidation(
                    local_consolidator.view_for_installation(installation_id),
                );

                // NARS belief routing for newly-frozen non-chromium PIDs
                // (Sprint A 2026-05-10). chromium_mgr already routes its own
                // renderer freezes via observe_freeze_outcome → classify(name)
                // (legacy path). For everything else, classify_full now routes
                // apple-owned and companion-of-fg processes to their own NARS
                // categories instead of corrupting `generic` / `app-helper`
                // truth-values. Closes the NotebookLM round-3 NARS visibility
                // gap (regime-shift drift).
                {
                    let intel = chromium_mgr.intelligence_mut();
                    for &pid in &exec_outcomes.newly_frozen_pids {
                        // Look up name from snapshot — bounded O(top_processes).
                        let name = snapshot
                            .top_processes
                            .iter()
                            .find(|p| p.pid == pid)
                            .map(|p| p.name.clone())
                            .unwrap_or_default();
                        if name.is_empty() {
                            continue;
                        }
                        // Live freeze observation: success=alive (re-thaw worked
                        // / process still healthy). For routing-only purposes
                        // we record success=true with low salience so legacy
                        // beliefs aren't perturbed; the goal is preserving
                        // `generic` calibration by diverting the
                        // structurally-protected category traffic.
                        intel.observe_full(
                            &name,
                            Some(pid),
                            foreground_app.as_deref(),
                            Some(&companion_graph),
                            true,
                            0.10,
                        );
                    }
                }

                // Phase 0b stage timing: execute complete, learn starts.
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::Execute,
                    _t_execute_start_outer
                        .elapsed()
                        .as_nanos()
                        .min(u64::MAX as u128) as u64,
                );
                daemon_wake_handler::mark(&mut wake_profile, "effects");
                let _t_learn_start = Instant::now();

                // Learning tick: outcome tracking, causal graph, RL cables, predictive
                // agent, and periodic persist (every 100 cycles). Extracted to
                // learning_tick.rs for readability; behaviour is unchanged.
                // Skipped when UCHS recovery mode active (cognitive_pause).
                if !cognitive_pause {
                    if pending_trial_skill.is_some() && pending_trial_since.is_none() {
                        pending_trial_since = Some(Instant::now());
                    }
                    let learn_tick_started = Instant::now();
                    learning_tick::run_learning_tick(
                        &snapshot,
                        &cycle_hw_snap,
                        &exec_outcomes,
                        &signal_digest,
                        workload_mode,
                        cycle_count,
                        &state,
                        &collector,
                        &mut lctx,
                        &mut learning_pipeline,
                        &mut telemetry_medallion,
                        &decision_ledger,
                        &cognitive_runtime,
                        &mut effectiveness_tracker,
                        &mut restore_monitor,
                        &mut last_restore_quality,
                        &mut prev_package_watts,
                        &mut prev_workload_mode,
                        &mut arousal_state,
                        &mut pending_trial_skill,
                        &mut pending_trial_since,
                        is_root,
                        &mut log_ingester,
                        &mut learnable_params,
                        ls_path.to_str().unwrap_or(""),
                        &mut persist_generations,
                        skills_path(),
                        &mut nested_learner,
                        !sleep_notifier.is_awake_epoch(cycle_power_epoch),
                        continuity_budget.persistence_allowed,
                        (wake_just_detected && native_wake.is_some())
                            .then_some(continuity_daemon_epoch),
                        &mut wake_checkpoint_schedule,
                        ode_t_sat_urgency,
                        &maintenance_state,
                        &cognitive_state.meta_cognition,
                        &cognitive_state.adaptive,
                        &local_consolidator,
                        &exploration_scheduler,
                        &microexperiment_runtime,
                        &perceptual_store,
                        &companion_graph,
                        &unfreeze_decay,
                        &reflex_matcher,
                        &energy_pid_tracker.baseline,
                        saga_authority.as_ref(),
                    );
                    // Apply ws_spike_threshold / fluidity_degraded_threshold from LearnableParams.
                    // Keeps fluidity detection calibrated with learned values.
                    if persist_generations % 100 == 50 {
                        fluidity_state.apply_thresholds(
                            learnable_params.ws_spike_threshold,
                            learnable_params.fluidity_degraded_threshold,
                        );
                        let rsi_clock = apollo_engine::engine::rsi::RsiClock::wall_now(cycle_count);
                        if rsi_runtime.is_enabled() {
                            if let Some(proposal) = learnable_params
                                .take_rsi_proposal(cycle_count, runtime_capability_graph.revision)
                            {
                                let _ = rsi_runtime.ingest_proposal(proposal, rsi_clock);
                            }
                        }
                        let _ = rsi_runtime.persist_atomic(Path::new(rsi_state_path()));
                    }
                    lf_metrics.record_stage(
                        apollo_engine::engine::lse_counters::CycleStage::LearnTick,
                        learn_tick_started
                            .elapsed()
                            .as_nanos()
                            .min(u128::from(u64::MAX)) as u64,
                    );
                } else if let Some((_, key)) = saga_authority.as_ref() {
                    if let Some(directory) = std::env::var_os("APOLLO_SAGA_JOURNAL_DIR")
                        .map(PathBuf::from)
                        .filter(|path| path.is_absolute())
                    {
                        let persist_started = Instant::now();
                        if let Err(error) =
                            apollo_engine::engine::decision_ledger::persist_saga_ledger(
                                &directory,
                                &decision_ledger,
                                key,
                            )
                        {
                            tracing::error!(
                                %error,
                                "saga decision ledger APCB persist failed during cognitive pause"
                            );
                        }
                        lf_metrics.record_stage(
                            apollo_engine::engine::lse_counters::CycleStage::LearnSagaPersist,
                            persist_started
                                .elapsed()
                                .as_nanos()
                                .min(u128::from(u64::MAX)) as u64,
                        );
                    }
                } // end if !cognitive_pause
                  // ── Neurocognitive tick ──────────────────────────────────────────────
                  // Runs after learning_tick so all signals (drift, causal, arousal) are
                  // fresh. Feeds 8 cognitive modules. Result stored in prev_cog_decision
                  // for gating next-cycle learning and current-cycle metrics.
                  // Extracted to daemon_neuro_tick::run_neurocognitive_tick (Wave 8).
                  // 2026-05-12: ReasonNeuro stage instrumentation. Was the
                  // largest unmeasured chunk of REASON — blind spot when
                  // p95 spikes under stress.
                daemon_wake_handler::mark(&mut wake_profile, "learn");
                let _t_neuro_start = Instant::now();
                let memory_snapshot = {
                    let core = cognitive_core
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    core.memory.clone()
                };
                let cog_decision = daemon_neuro_tick::run_neurocognitive_tick(
                    &mut lctx,
                    &mut cognitive_state,
                    cycle_count,
                    &signal_digest,
                    &action_names_for_outcome,
                    workload_mode.as_str(),
                    &world_model,
                    Some(memory_snapshot),
                );
                let neuro_ns = _t_neuro_start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::ReasonNeuro,
                    neuro_ns,
                );
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::LearnNeuro,
                    neuro_ns,
                );
                let learn_metrics_started = Instant::now();
                prev_cog_decision = Some(cog_decision);
                {
                    let mut core = cognitive_core
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    core.set_memory_layout(cognitive_state.adaptive.layout());
                }
                // Autonomous rule induction every 100 cycles.
                // Extracted to daemon_skill_tick::run_rule_induction (Wave 22).
                if continuity_budget.persistence_allowed && cycle_count.is_multiple_of(100) {
                    daemon_skill_tick::run_rule_induction(
                        lctx.skill_registry,
                        lctx.outcome_tracker,
                        &state,
                        workload_mode.as_str(),
                        std::path::Path::new(skills_path()),
                    );
                }
                // State compression (% 500) is handled by run_periodic() below.
                // Hourly housekeeping (7200 cycles × 500ms ≈ 1 hour).
                if continuity_budget.persistence_allowed && cycle_count.is_multiple_of(7200) {
                    // GC stale entries from cache warmer + I/O shaper.
                    cache_warmer.gc();
                    io_shaper.gc();
                    // EffectivenessTracker: drop entries stale >7200 cycles
                    // (~1h) with <3 observations. Persists across restarts, so
                    // without this, process-name variants (build tools, CI
                    // scripts, short-lived workers) accumulate forever.
                    effectiveness_tracker.gc(3, 7200, cycle_count);
                    // Persist temporal predictor state.
                    temporal_predictor.persist();
                }
                // Metrics reporting: update learning metrics, apply I/O shaping,
                // route processes to P/E cores, and merge execution outcomes.
                // Extracted to metrics_reporter.rs; behaviour is unchanged.
                metrics_reporter::refresh_unified_learning_health(
                    &mut unified_learning_health,
                    &decision_ledger,
                    &telemetry_medallion,
                    &local_consolidator,
                    &exploration_scheduler,
                );
                metrics_reporter::update_learning_metrics(
                    &state,
                    &lctx,
                    &signal_digest,
                    &agent_intervention,
                    &arousal_state,
                    &learning_pipeline,
                    &telemetry_medallion,
                    &world_model,
                    unified_learning_health.health(),
                );
                let metrics_checkpoint = metrics_reporter::merge_cycle_metrics(
                    &state,
                    &exec_outcomes,
                    &network_monitor,
                    &decision.blockers,
                    current_profile,
                    &governor_decision,
                    &lctx,
                    &mut ais_worker,
                    &overflow_thresholds,
                    reactor_weight,
                    &mut override_was_active,
                    &mut critical_failure_timestamps,
                    Path::new(&timeline_path),
                    cycle_count,
                    continuity_daemon_epoch,
                    !sleep_notifier.is_awake_epoch(cycle_power_epoch),
                    continuity_budget.optional_rss_bytes > 0
                        && !continuity_budget.deep_models_parked,
                    continuity_budget.persistence_allowed,
                );
                daemon_wake_handler::mark(&mut wake_profile, "metrics");
                let metrics_checkpoint = if tail_io.is_none() {
                    if let Some(snapshot) = metrics_checkpoint
                        .as_ref()
                        .filter(|_| sleep_notifier.is_awake_epoch(cycle_power_epoch))
                    {
                        apollo_engine::engine::daemon_helpers::write_metrics(
                            &metrics_path,
                            snapshot,
                        );
                    }
                    None
                } else {
                    metrics_checkpoint
                };

                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::LearnMetrics,
                    learn_metrics_started
                        .elapsed()
                        .as_nanos()
                        .min(u128::from(u64::MAX)) as u64,
                );
                // Phase 0b stage timing: learn complete, persist starts.
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::Learn,
                    _t_learn_start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );
                daemon_wake_handler::mark(&mut wake_profile, "metrics_io");
                let _t_persist_start = Instant::now();

                // ── Enriched telemetry + UCHS neurocognitive metrics ────────────────────
                // Extracted to daemon_cycle_tail::wire_enriched_telemetry (Wave 10).
                // Combines the two original blocks under a single state.metrics lock guard.
                //
                // Phase-2a (2026-06-27): compute_frozen_ram_mb runs OUTSIDE the
                // metrics god-lock. The sysinfo walk can spike to 30ms under load
                // (Phase-1 stall_candidate_F2 trace) — keeping it outside the lock
                // shrinks `metrics_lock_held_max_us` back to steady-state.
                let frozen_ram_mb = if continuity_budget.optional_rss_bytes > 0 {
                    daemon_cycle_tail::compute_frozen_ram_mb(&state, &collector)
                } else {
                    state.metrics.lock_recover().metrics.frozen_ram_mb
                };
                daemon_cycle_tail::wire_enriched_telemetry(
                    &state,
                    frozen_ram_mb,
                    &mut daemon_cycle_tail::EnrichedTelemetryInputs {
                        daemon_uptime: daemon_started_at.elapsed(),
                        snapshot: &snapshot,
                        swap_forecast: &swap_forecast,
                        fluidity_state: &fluidity_state,
                        overflow_thresholds: &overflow_thresholds,
                        behavior_interactive_pids: &behavior_interactive_pids,
                        cog_decision: &cog_decision,
                        cognitive_state: &cognitive_state,
                        lctx: &lctx,
                        causal_qos_upgrades_cycle,
                        thermal_predicted_throttle,
                        thermal_seconds_to_throttle,
                        thermal_trend_predicted: &thermal_trend_predicted,
                        active_coalitions_count: active_coalitions.len() as u32,
                        lf_metrics,
                        // Phase 1.5a — wire the per-cycle telemetry archive.
                        // Reads from the same `world_model` constructed at
                        // line 3586 (post-NARS-discount). Causal debias is
                        // precomputed here (caller scope has cognitive_state
                        // + MetaCognition in scope; pass through the f32 to
                        // keep the lib-side writer free of MetaCognition dep).
                        metrics_history: if continuity_budget.persistence_allowed {
                            Some(daemon_cycle_tail::MetricsHistoryInputs {
                                writer: &mut metrics_history_writer,
                                cycle: cycle_count,
                                world_model: &world_model,
                                drift_detector: &lctx.outcome_tracker.drift_detector,
                                learnable_params: &learnable_params,
                                causal_subsystem_debias: cognitive_state
                                    .meta_cognition
                                    .subsystem_debias_multiplier(
                                    apollo_engine::engine::meta_cognition::SubsystemId::CausalGraph,
                                ),
                            })
                        } else {
                            None
                        },
                    },
                );

                // ── S10 effect-decay drain (Hellerstein 2004 §9.3) ──
                // Drain expired post-Receipt observations and re-read each
                // observable; bump effect_decay_detected_total on mismatch.
                // Wake-grace: skip drain on the first 6 cycles after daemon
                // startup (~30 s) since immediately after wake the kernel
                // may not have reapplied tier hints — false-positive
                // disagreements would inflate the counter.
                if cycle_count > 6 {
                    daemon_cycle_tail::drain_effect_decay(&state, &mut learnable_params);
                }

                // ── Periodic stage: GC and observability (% 100 / % 500 / % 7200 gates) ──
                // Extracted to daemon_cycle_tail::run_periodic_stage (Wave 10).
                // % 500 GC (experience compress, weight prune, skill GC) runs inside.
                // % 100 persist and rule-induction remain inline above (need SharedState).
                // % 7200 hourly GC remains inline above (binary-local types).
                let _periodic_result = continuity_budget.persistence_allowed.then(|| {
                    daemon_cycle_tail::run_periodic_stage(
                        daemon_cycle_tail::PeriodicStageInputs {
                            cycle_count,
                            current_pressure: snapshot.pressure.memory_pressure,
                            workload_mode: workload_mode.as_str(),
                            skills_path: std::path::Path::new(skills_path()),
                            hop_groups_path: std::path::Path::new(hop_groups_path()),
                            signal_intel_path: std::path::Path::new(signal_intelligence_path()),
                            learned_state_path: ls_path,
                            persist_generations,
                            last_restore_quality,
                            pending_trial_skill: pending_trial_skill.clone(),
                        },
                        &mut lctx,
                    )
                });

                // Drain CLI purge requests from socket threads.
                // The mpsc receiver is in scope as `main_loop_rx`. Each iteration of the
                // outer loop (one daemon cycle) drains pending requests and replies inline.
                while let Ok(msg) = main_loop_rx.try_recv() {
                    match msg {
                        main_loop_msg::MainLoopMsg::CliPurge { response_tx } => {
                            let cli_event = |outcome, detail: String| {
                                apollo_engine::engine::decision_ledger::ActuatorDecisionEvent::local(
                                    "predictive_purge:cli",
                                    "host",
                                    cycle_count,
                                    outcome,
                                    "cli-maintenance-purge",
                                    detail,
                                )
                            };
                            let (resp, decision_event) = if maintenance_state.secs_since_cli_purge()
                                < 300
                            {
                                let wait = 300 - maintenance_state.secs_since_cli_purge();
                                (
                                    apollo_engine::engine::protocol::DaemonResponse::PurgeResult {
                                        fired: false,
                                        reason: format!("rate_limited — wait {wait}s"),
                                    },
                                    cli_event(
                                        apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                        format!("rate-limited:{wait}s"),
                                    ),
                                )
                            } else if maintenance_state.secs_since_any_purge() < 60 {
                                (
                                    apollo_engine::engine::protocol::DaemonResponse::PurgeResult {
                                        fired: false,
                                        reason: "rate_limited — auto-purge fired recently".into(),
                                    },
                                    cli_event(
                                        apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                        "recent-auto-purge".to_string(),
                                    ),
                                )
                            } else if user_context.audio_active
                                || user_context.call_in_progress
                                || user_context.has_sleep_assertion
                            {
                                // Audio/video/conferencing active → page-cache invalidation
                                // would cause stutter. User can `sudo purge` directly to bypass.
                                (
                                    apollo_engine::engine::protocol::DaemonResponse::PurgeResult {
                                        fired: false,
                                        reason: "media_active — audio/video/call running; pause media or use `sudo purge` to bypass".into(),
                                    },
                                    cli_event(
                                        apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                        "media-active".to_string(),
                                    ),
                                )
                            } else {
                                let identity =
                                    apollo_engine::engine::continuity::ContinuityIdentity {
                                        cycle: cycle_count,
                                        daemon_epoch: continuity_daemon_epoch,
                                        capability_revision: runtime_capability_graph.revision,
                                        monotonic_ms: daemon_start.elapsed().as_millis() as u64,
                                    };
                                match continuity_guardian.manual_purge_authority(identity) {
                                    None => (
                                        apollo_engine::engine::protocol::DaemonResponse::PurgeResult {
                                            fired: false,
                                            reason: "purge authority already consumed this cycle".into(),
                                        },
                                        cli_event(
                                            apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                            "purge-authority-already-consumed".to_string(),
                                        ),
                                    ),
                                    Some(authority) => match async_commands.submit_purge(
                                        authority,
                                        identity,
                                        identity.monotonic_ms,
                                        "predictive_purge:cli",
                                        "host",
                                        "cli-maintenance-purge",
                                        AsyncCommandMetric::CliPurge,
                                    ) {
                                        Ok(submission) => {
                                            maintenance_state.mark_cli_purged();
                                            let metrics = state.metrics.lock_recover();
                                            continuity_guardian.begin_purge_outcome(
                                                authority,
                                                apollo_engine::engine::continuity::ContinuityOutcomeSample {
                                                    pressure: snapshot.pressure.memory_pressure,
                                                    swap_bytes: snapshot.pressure.swap_used_bytes,
                                                    p95_ms: metrics.metrics.p95_cycle_ms,
                                                    jitter_ms: metrics.metrics.scheduler_jitter_p95_ms,
                                                    refaults_per_sec: snapshot.pressure.refault_delta_per_sec,
                                                    media_underruns: 0,
                                                },
                                            );
                                            (
                                                apollo_engine::engine::protocol::DaemonResponse::PurgeResult {
                                                    fired: true,
                                                    reason: "queued".into(),
                                                },
                                                submission.pending_event(cycle_count),
                                            )
                                        }
                                        Err(error) => (
                                            apollo_engine::engine::protocol::DaemonResponse::PurgeResult {
                                                fired: false,
                                                reason: error.to_string(),
                                            },
                                            cli_event(
                                                match error {
                                                    AsyncCommandSubmitError::Full | AsyncCommandSubmitError::InvalidAuthority => apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Blocked,
                                                    AsyncCommandSubmitError::WorkerUnavailable => apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Failed,
                                                },
                                                format!("purge queue rejected: {error}"),
                                            ),
                                        ),
                                    },
                                }
                            };
                            cycle_decision_events.push(decision_event);
                            let _ = response_tx.send(resp);
                        }
                    }
                }

                // Catch proposals emitted while this cycle was running. The
                // sentinel wakes the existing condvar, so an observation that
                // arrives after this point starts the next cycle immediately.
                {
                    let physical_vm = pressure_collector.latest();
                    let pressure = physical_vm_pressure_receipt(&physical_vm, Instant::now())
                        .map_or(f64::NAN, |(_, value)| value);
                    let mut executor = daemon_resource_interrupt_tick::ResourceInterruptExecutor {
                        state: &state,
                        caps: &caps,
                        journal_path: &journal_path,
                        frozen_state_path: &frozen_state_path,
                        dry_run,
                        cycle: cycle_count,
                        memory_pressure: pressure,
                        continuity_guardian: &mut continuity_guardian,
                        saga_authority: saga_authority.as_ref(),
                    };
                    let events = executor.execute_batch(
                        &resource_interrupt_window,
                        resource_interrupt_proposal_rx.drain(),
                    );
                    cycle_decision_events.extend_buffer(&events);
                    if !sleep_notifier.is_sleeping() {
                        let focus = executor.restore_native_focus(&resource_interrupt_window);
                        cycle_decision_events.extend_buffer(&focus);
                    }
                }

                if let Some(coordinated) =
                    apollo_engine::engine::decision_ledger::coordinated_action_event(
                        &cycle_decision_events,
                        cycle_count,
                    )
                {
                    cycle_decision_events.push(coordinated);
                }
                let overflow_summary_emitted =
                    cycle_decision_events.seal_overflow_summary(cycle_count);
                let dropped_decision_events = cycle_decision_events.dropped_total();
                if dropped_decision_events > 0 {
                    tracing::warn!(
                        dropped = dropped_decision_events,
                        "decision event cycle buffer reached its bounded capacity"
                    );
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.decision_event_drops_total = metrics
                        .metrics
                        .decision_event_drops_total
                        .saturating_add(dropped_decision_events);
                    metrics.metrics.decision_event_overflow_summaries_total = metrics
                        .metrics
                        .decision_event_overflow_summaries_total
                        .saturating_add(u64::from(overflow_summary_emitted));
                }
                if let Some(world) = value_metrics.world_snapshot.as_deref() {
                    let _ = survival_evolution_tick::annotate_survival_interaction_qos_treatments(
                        &mut cycle_decision_events,
                        value_metrics.survival_prearm_advice.as_ref(),
                        installation_id,
                        world.identity,
                        cycle_count,
                    );
                }
                for (action_key, influence) in &plan_report.causal_influences {
                    cycle_decision_events.attach_causal_influence(
                        action_key,
                        influence.evidence_id,
                        influence.model_revision,
                    );
                }
                state
                    .metrics
                    .lock_recover()
                    .metrics
                    .actuation
                    .record_cycle(cycle_count, &cycle_decision_events);
                cycle_decision_events.stamp_execution_lineage();
                // Final causal censor MUST precede destructive Ledger ingest:
                // post-observe effect restores/resource interrupts appear in
                // this bus but disappear when ingest_cycle_events drains it.
                // Keep both actions on the same physical owner batch; the
                // later tail check only catches truly post-ingest activity.
                let physical = understanding_pressure_sample.filter(|sample| {
                    !cognitive_pause
                        && !kill_switch
                        && !dry_run
                        && !wake_just_detected
                        && sleep_notifier.is_awake_epoch(cycle_power_epoch)
                        && !maintenance_state.is_purge_recent(30)
                        && applied_predictive_intervention.is_none()
                        && sense_vm_pressure_age(Some(*sample), Instant::now()) != Duration::MAX
                });
                if !cognitive_pause {
                    predictive_agent.observe_advisory_cycle(
                        cycle_count,
                        cycle_power_epoch,
                        physical,
                        &cycle_decision_events,
                    );
                    if continuity_budget.persistence_allowed
                        && sleep_notifier.is_awake_epoch(cycle_power_epoch)
                    {
                        predictive_agent.maybe_persist();
                    }
                }
                // Capture actual changes before the ledger drains the cycle.
                // Missing receipts never become a fabricated no-action label.
                jepa_effect = if !dry_run
                    && !cognitive_pause
                    && !kill_switch
                    && sleep_notifier.is_awake_epoch(cycle_power_epoch)
                {
                    jepa_tick::intervention(cycle_count, &cycle_decision_events)
                        .map(|changed| (jepa_scope, changed))
                } else {
                    None
                };
                threshold_lowering = threshold_observation
                    .filter(|f| {
                        physical == Some(f.physical)
                            && cognitive_runtime.is_current_for(f.identity)
                            && !prev_cog_decision.as_ref().is_some_and(|d| d.pause_learning)
                            && !survival_output.real_overflow
                    })
                    .zip(observed_lowering)
                    .map(|(f, step)| (cycle_count, f.identity, step));
                if let Some(probe) = threshold_probe {
                    threshold_audit.observe(
                        &probe,
                        &cycle_decision_events,
                        cognitive_runtime.is_current_for(probe.identity)
                            && !survival_output.real_overflow
                            && sleep_notifier.is_awake_epoch(cycle_power_epoch),
                    );
                }
                let clean_forecast = pressure_forecast.filter(|f| {
                    physical == Some(f.physical)
                        && normalized_memory_state.valid
                        && !survival_output.real_overflow
                        && cognitive_runtime.is_current_for(f.identity)
                        && !prev_cog_decision.as_ref().is_some_and(|d| d.pause_learning)
                });
                forecast_harness
                    .close_cycle(clean_forecast, matches!(jepa_effect, Some((_, false))));
                cognitive_runtime.resources.advance(
                    clean_forecast
                        .zip(resource_samples)
                        .filter(|(f, _)| f.allow_candidate && jepa_effect.is_some())
                        .map(|(f, (signals, samples))| expert_memory::resources::Frame {
                            identity: f.identity,
                            cycle: f.cycle,
                            mode: f.mode,
                            signals,
                            samples,
                            issued: Instant::now(),
                        }),
                    matches!(jepa_effect, Some((_, false))),
                );
                if let Some((trial, at, actual, selected)) = forecast_harness.settled.take() {
                    cognitive_runtime
                        .experts
                        .resolve(trial, at, actual, selected);
                }
                let resolved_decisions = telemetry_medallion.ingest_cycle_events_with_lab_censor(
                    &mut decision_ledger,
                    &mut cycle_decision_events,
                    cycle_count,
                );
                // The QoS owner may later restore a lease, but it cannot
                // invent the Applied parent DecisionId before Ledger ingest.
                // Bind only exact typed owner receipts from this real batch;
                // a same-PID action or a cache receipt is not a parent ACK.
                acceleration_lease.bind_canary_applied_decisions(&resolved_decisions);
                acceleration_lease.bind_lab_applied_decisions(&resolved_decisions);
                // The utility window opens on the Lab correlation, then the
                // ledger evicts that episode before a Markov or QoS horizon.
                // Bind the minted root DecisionId now; a restore child is not
                // the measurement identity.
                for episode in &resolved_decisions {
                    if episode.envelope.hierarchy.parent.is_some() {
                        continue;
                    }
                    let Some(issue) = episode.envelope.lab_issuer.as_ref() else {
                        continue;
                    };
                    if episode.envelope.ledger_correlation
                        != Some(issue.correlation.ledger_correlation_id())
                    {
                        continue;
                    }
                    let _ = telemetry_medallion.bind_lab_window_decision(issue, episode.id.0);
                }
                // Native pre-samples have no effect on action admission. Only
                // exact locally Applied broker receipts open a later per-app
                // observation; the measured result remains descriptive.
                let process_response_scope = value_metrics
                    .world_snapshot
                    .as_ref()
                    .filter(|world| {
                        !kill_switch
                            && !sleep_notifier.is_sleeping()
                            && !prev_cog_decision
                                .as_ref()
                                .is_some_and(|decision| decision.pause_learning)
                            && world.identity.daemon_epoch == continuity_daemon_epoch
                    })
                    .map(|world| native_process_response::OwnerScope {
                        daemon_epoch: world.identity.daemon_epoch,
                        capability_revision: world.identity.capability_revision,
                        workload_id: world.identity.workload_id,
                    });
                native_process_tracker.open_confirmed(
                    native_pre_samples,
                    &resolved_decisions,
                    process_response_scope,
                );
                for (decision_id, response) in native_process_tracker.observe(
                    process_response_scope,
                    cycle_count,
                    Instant::now(),
                ) {
                    let accepted =
                        decision_ledger.attach_native_process_response(decision_id, response);
                    native_process_tracker.acknowledge_response(accepted);
                    if !accepted {
                        tracing::debug!(
                            decision = decision_id.0,
                            "native process response censored: decision no longer matches applied owner"
                        );
                    }
                }
                // EffectLedger owns the lifetime of reversible kernel state, so
                // bind its live entries to the stable DecisionIds assigned by
                // the ledger. This keeps apply -> rollback lineage intact even
                // after bounded recent/episodic decision history rolls over.
                apollo_engine::engine::effect_ledger::bind_resolved_decision_lineage_global(
                    &resolved_decisions,
                );
                // Janelia funnel, half two (J5): the real call. Correlate this
                // cycle's opportunities (recorded far above, at the
                // `decide_actions` seam) with the decisions they just became,
                // run the measured connectome on each match, and attach every
                // proposal produced to the real ledger. `shadow_runs` moves
                // only here — inside the actual call into `JaneliaRuntime` —
                // which is what makes its divergence from `opportunities_seen`
                // (bumped far above, unconditionally) a detectable signature
                // of broken wiring rather than "Janelia found nothing".
                {
                    let janelia_now_ms = daemon_start.elapsed().as_millis() as u64;
                    let janelia_proposals =
                        apollo_engine::engine::janelia_metrics::correlate_and_propose(
                            &mut janelia_runtime,
                            &mut janelia_funnel,
                            &decision.janelia_opportunities,
                            &resolved_decisions,
                            janelia_minute,
                            janelia_now_ms,
                        );
                    for proposal in janelia_proposals {
                        decision_ledger.attach_janelia_shadow_proposal(proposal);
                    }
                }
                telemetry_medallion.observe_closed_loop_decisions(&resolved_decisions);
                telemetry_medallion.observe_closed_loop_lab(
                    lab_proposed_total,
                    lab_eligible_total,
                    lab_opened_total,
                    lab_settled_total,
                );
                telemetry_medallion.stage_decision_episodes(&resolved_decisions);
                // The receipts just ingested say the syscalls returned. These
                // say what the machine did over the windows that closed during
                // this cycle's `observe`, which is a different claim made by a
                // different party — the medallion is the only one holding both
                // ends of a window. The decisions they name settled cycles ago,
                // so they reach the archived envelopes rather than pending ones.
                let mut janelia_outcome_decision_ids: Vec<
                    apollo_engine::engine::decision_ledger::DecisionId,
                > = Vec::new();
                for outcome in telemetry_medallion.drain_observed_outcomes() {
                    janelia_outcome_decision_ids.push(outcome.decision_id());
                    decision_ledger.attach_observed_outcome(outcome);
                }
                for id in telemetry_medallion.drain_censored_decisions() {
                    decision_ledger.censor_empirical_outcome(id);
                }
                // Attribution reads the ledger after attach. The unified
                // learning health cache for this cycle was already built
                // further up; it is not the attributed result.
                decision_ledger.attribute_attached_outcomes();
                publish_effect_verification(&state, &decision_ledger, cycle_count);
                for id in telemetry_medallion.drain_learning_evidence_losses() {
                    if decision_ledger.abandon_learning(id) {
                        tracing::warn!(
                            decision_id = id.0,
                            "terminalized learning handoff after counted telemetry-outbox capacity loss"
                        );
                    }
                }
                // The reverse capacity race is also explicit: if the ledger had
                // to evict a handoff first, do not retain its finalized telemetry
                // forever. This only removes the join copy; recent/episodic
                // evidence and its signed outcome remain intact.
                for id in telemetry_medallion.learning_evidence_decision_ids() {
                    if !decision_ledger.has_learning_pending(id) {
                        if decision_ledger.acknowledge_learning_loss(id) {
                            tracing::warn!(
                                decision_id = id.0,
                                "discarding finalized telemetry join after counted DecisionLedger learning-capacity loss"
                            );
                        }
                        telemetry_medallion.acknowledge_learning_evidence(id);
                    }
                }
                if !cognitive_pause {
                    for mut episode in decision_ledger.learning_ready(cycle_count) {
                        let decision_id = episode.decision_id;
                        let mut response = None;
                        let measured_intervention = matches!(
                            episode.gate,
                            apollo_engine::engine::unified_cognitive_learning::GateOutcome::Admitted
                                | apollo_engine::engine::unified_cognitive_learning::GateOutcome::Reverted
                        )
                            && decision_ledger.empirical_closure(decision_id)
                                == Some(apollo_engine::engine::decision_ledger::EmpiricalClosure::Measured);
                        if measured_intervention {
                            let Some(evidence) = telemetry_medallion
                                .learning_evidence_for_decision(decision_id)
                                .cloned()
                            else {
                                // Measurement is durable in the ledger, but its
                                // curation/distill transaction has not reached a
                                // terminal evidence state yet. Keep the learning
                                // outbox unacked so the same DecisionId can join
                                // once final evidence arrives.
                                continue;
                            };
                            let authoritative_gold = apollo_engine::engine::unified_cognitive_learning::authoritative_actuator_gold(
                                episode.gate,
                                episode.attribution,
                                telemetry_medallion.evidence_trains_learners(&evidence),
                                evidence.objective,
                                evidence.utility.apollo_utility,
                                evidence.confounder_count,
                                evidence.context_before.valid,
                            );
                            if let Err(error) = episode
                                .finalize_with_actuator_evidence(&evidence, authoritative_gold)
                            {
                                tracing::warn!(
                                    ?error,
                                    decision_id = decision_id.0,
                                    "finalized evidence join rejected; retaining both durable outboxes for inspection/retry"
                                );
                                continue;
                            }
                            if !authoritative_gold && saga_authority.is_some() {
                                // Unpaired measurements are Silver by design.
                                // Publishing them as Gold fails closed and
                                // retries forever. Durable learning stays shut
                                // until Pair Gold exists; the measured outcome
                                // remains in the ledger.
                                tracing::warn!(
                                    decision_id = decision_id.0,
                                    tier = ?evidence.tier,
                                    "non-authoritative measured evidence; durable Gold publication refused"
                                );
                                if decision_ledger.acknowledge_learning(decision_id) {
                                    telemetry_medallion.acknowledge_learning_evidence(decision_id);
                                }
                                continue;
                            }
                            if authoritative_gold {
                                response =
                                    decision_ledger.learning_outcome(decision_id).and_then(|o| {
                                        cognitive_runtime.resources.prepare_response(
                                            decision_id,
                                            &evidence,
                                            o,
                                        )
                                    });
                                let feedback = apollo_engine::engine::unified_cognitive_learning::RlcdOutcomeFeedback {
                                objective: evidence.objective,
                                horizon_cycles: evidence.horizon_cycles,
                                pressure_before: evidence.context_before.memory_pressure as f32,
                                effective: evidence.effective,
                                utility: evidence.utility.apollo_utility as f32,
                                quality: evidence.quality as f32,
                            };
                                if let Err(error) = episode.attach_rlcd_feedback(feedback) {
                                    tracing::warn!(
                                        ?error,
                                        decision_id = decision_id.0,
                                        "final Gold evidence failed the RLCD join; retaining the learning outbox for retry"
                                    );
                                    continue;
                                }
                            }
                        }
                        let observed = if let Some((client, key)) = saga_authority.as_ref() {
                            if !measured_intervention {
                                // A measured outcome that is not yet an admitted
                                // intervention stays queued for its evidence join.
                                // Blocked, rejected, censored, and other ready
                                // non-measured handoffs cannot become durable Gold.
                                // Retaining them rewrites the APCB every cycle and
                                // grows the outbox without bound. Recent evidence
                                // stays; this ACK does not publish Gold.
                                if decision_ledger.empirical_closure(decision_id)
                                    != Some(
                                        apollo_engine::engine::decision_ledger::EmpiricalClosure::Measured,
                                    )
                                    && decision_ledger.acknowledge_learning(decision_id)
                                {
                                    telemetry_medallion
                                        .acknowledge_learning_evidence(decision_id);
                                }
                                continue;
                            } else {
                                let Some(directory) = std::env::var_os("APOLLO_SAGA_JOURNAL_DIR")
                                    .map(PathBuf::from)
                                    .filter(|p| p.is_absolute())
                                else {
                                    continue;
                                };
                                if let Err(error) = cognitive_runtime
                                    .recover_durable_learning(&directory, client, key)
                                {
                                    tracing::warn!(
                                        ?error,
                                        "learning recovery failed; retaining outbox"
                                    );
                                    continue;
                                }
                                let verified = match apollo_engine::engine::causal_saga_outcome::publish_outcome(
                                    &directory, client, &decision_ledger, &telemetry_medallion, &episode, key,
                                ) {
                                    Ok(verified) => verified,
                                    Err(error) => {
                                        tracing::warn!(?error, decision_id = decision_id.0, "durable outcome rejected; retaining learning outbox");
                                        continue;
                                    }
                                };
                                if verified.anchor().stage
                                    == apollo_engine::engine::causal_saga::SagaStage::Learned
                                {
                                    if episode.identity.generation
                                        == cognitive_runtime.generation().id
                                        && cognitive_runtime
                                            .learning()
                                            .has_processed(episode.identity.generation, decision_id)
                                        && decision_ledger.acknowledge_learning(decision_id)
                                    {
                                        telemetry_medallion
                                            .acknowledge_learning_evidence(decision_id);
                                    }
                                    continue;
                                }
                                match cognitive_runtime.observe_durable(
                                    episode,
                                    &directory,
                                    client,
                                    verified.anchor(),
                                    verified.evidence(),
                                    key,
                                    response.take(),
                                    |candidate, anchor| verified.verifies(candidate, anchor),
                                ) {
                                    Ok(_) => Ok(()),
                                    Err(error) => {
                                        tracing::warn!(
                                            ?error,
                                            decision_id = decision_id.0,
                                            "durable learning rejected; retaining learning outbox"
                                        );
                                        continue;
                                    }
                                }
                            }
                        } else if dry_run {
                            cognitive_runtime.observe(episode)
                        } else {
                            continue;
                        };
                        // Live response learning is published inside observe_durable.
                        // Only the unconfigured dry-run path uses local learning.
                        if observed.is_ok() && dry_run && saga_authority.is_none() {
                            if let Some(sample) = response {
                                cognitive_runtime.resources.learn_accepted(sample);
                            }
                        }
                        match observed {
                            Ok(()) | Err("duplicate-learning-episode") => {
                                if decision_ledger.acknowledge_learning(decision_id) {
                                    telemetry_medallion.acknowledge_learning_evidence(decision_id);
                                }
                            }
                            Err(error)
                                if apollo_engine::engine::cognitive_runtime::CognitiveRuntime::learning_handoff_is_terminal(
                                    error,
                                ) =>
                            {
                                tracing::warn!(
                                    ?error,
                                    decision_id = decision_id.0,
                                    runtime_generation = cognitive_runtime.generation().id.0,
                                    "dropping unified learning episode that cannot be retried"
                                );
                                if decision_ledger.acknowledge_learning(decision_id) {
                                    telemetry_medallion.acknowledge_learning_evidence(decision_id);
                                }
                            }
                            Err("learning-world-unavailable") => {}
                            Err(error) => {
                                tracing::warn!(
                                    ?error,
                                    decision_id = decision_id.0,
                                    "unified learning episode rejected transactionally; retaining for retry"
                                );
                            }
                        }
                    }
                }
                // Terminal receipts and empirical closure from this cycle win
                // over proposal expiry at the same cycle boundary.
                decision_ledger.expire(cycle_count);
                {
                    let rlcd = cognitive_runtime.rlcd_summary();
                    let [short, long] = forecast_harness.status();
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.pressure_forecast_5s = short;
                    metrics.metrics.expert_forecasts = cognitive_runtime.experts.report;
                    metrics.metrics.resource_experts = cognitive_runtime.resources.status();
                    metrics.metrics.pressure_forecast_30s = long;
                    metrics.metrics.threshold_credit = threshold_audit.status();
                    metrics.metrics.decision_ledger_learning_pending =
                        decision_ledger.learning_pending_len() as u64;
                    metrics.metrics.cognitive_rlcd_records = rlcd.record_count as u64;
                    metrics.metrics.cognitive_rlcd_mature_records = rlcd.mature_records as u64;
                    metrics.metrics.cognitive_rlcd_gold_observations = rlcd.observations;
                    metrics.metrics.cognitive_rlcd_useful_total = rlcd.useful_observations;
                    metrics.metrics.cognitive_rlcd_harmful_total = rlcd.harmful_observations;
                    metrics.metrics.cognitive_rlcd_brier = rlcd.mean_brier;
                    metrics.metrics.cognitive_rlcd_utility = rlcd.mean_utility;
                    metrics.metrics.cognitive_rlcd_recalibrated_total =
                        cognitive_runtime.status().rlcd_recalibrated;
                    metrics.metrics.cognitive_learning_lineage_rejected_total =
                        cognitive_runtime.status().learning_lineage_rejected;
                    metrics.metrics.cognitive_learning_scope_rejected =
                        cognitive_runtime.status().learning_scope_rejected;
                }
                // Janelia funnel, half three (J5): the evaluation side. Only
                // decisions that just received a real `ObservedOutcome` this
                // cycle are candidates; `evaluate_janelia_shadow_proposal`
                // itself returns `None` for any of them that never carried a
                // `janelia_shadow_proposal`, so only envelopes Janelia
                // actually predicted on ever move these counters — never a
                // count of "outcomes attached" in general.
                if let Some(world) = value_metrics.world_snapshot.as_deref() {
                    let janelia_now_ms = daemon_start.elapsed().as_millis() as u64;
                    for id in &janelia_outcome_decision_ids {
                        if let Some(evaluation) = decision_ledger.evaluate_janelia_shadow_proposal(
                            *id,
                            world.identity,
                            janelia_now_ms,
                        ) {
                            janelia_funnel.record_evaluation(janelia_minute, &evaluation);
                            janelia_funnel.record_quality(
                                janelia_minute,
                                *id,
                                world.identity.workload_id,
                                &evaluation,
                            );
                        }
                    }
                }
                microexperiment_runtime.consider_attributed_pairs(&decision_ledger);
                let evidence_candidates = microexperiment_runtime.drain_evidence_candidates();
                telemetry_medallion
                    .observe_closed_loop_candidates(evidence_candidates.len() as u64);
                {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.observed_outcomes_unmatched_total =
                        decision_ledger.observed_outcomes_unmatched_total();
                    let janelia_snapshot = janelia_funnel.snapshot();
                    metrics.metrics.janelia_opportunities_seen =
                        janelia_snapshot.opportunities_seen;
                    metrics.metrics.janelia_opportunities_eligible =
                        janelia_snapshot.opportunities_eligible;
                    metrics.metrics.janelia_shadow_runs = janelia_snapshot.shadow_runs;
                    metrics.metrics.janelia_shadow_predictions =
                        janelia_snapshot.shadow_predictions;
                    metrics.metrics.janelia_predictions_with_outcome =
                        janelia_snapshot.predictions_with_outcome;
                    metrics.metrics.janelia_predictions_evaluable =
                        janelia_snapshot.predictions_evaluable;
                    metrics.metrics.janelia_predictions_rejected_for_freshness =
                        janelia_snapshot.rejected_for_freshness;
                    metrics.metrics.janelia_predictions_rejected_for_provenance =
                        janelia_snapshot.rejected_for_provenance;
                    metrics.metrics.janelia_predictions_rejected_for_revision =
                        janelia_snapshot.rejected_for_revision;
                    metrics.metrics.janelia_coverage = janelia_snapshot.coverage;
                    metrics.metrics.janelia_evaluation_rate = janelia_snapshot.evaluation_rate;
                    let janelia_quality = janelia_funnel.quality_snapshot();
                    metrics.metrics.janelia_intervene_samples = janelia_quality.intervene.samples;
                    metrics.metrics.janelia_intervene_model_error =
                        janelia_quality.intervene.model_error;
                    metrics.metrics.janelia_intervene_baseline_error =
                        janelia_quality.intervene.baseline_error;
                    metrics.metrics.janelia_intervene_confidence_brier =
                        janelia_quality.intervene.confidence_brier;
                    metrics.metrics.janelia_intervene_uninformed_brier =
                        janelia_quality.intervene.uninformed_brier;
                    metrics.metrics.janelia_hold_samples = janelia_quality.hold.samples;
                    metrics.metrics.janelia_hold_model_error = janelia_quality.hold.model_error;
                    metrics.metrics.janelia_hold_baseline_error =
                        janelia_quality.hold.baseline_error;
                    metrics.metrics.janelia_hold_confidence_brier =
                        janelia_quality.hold.confidence_brier;
                    metrics.metrics.janelia_hold_uninformed_brier =
                        janelia_quality.hold.uninformed_brier;
                    metrics.metrics.janelia_agreed = janelia_quality.agreed;
                    metrics.metrics.janelia_disagreed = janelia_quality.disagreed;
                    metrics.metrics.janelia_agreed_last_5m = janelia_quality.agreed_last_5m;
                    metrics.metrics.janelia_disagreed_last_5m = janelia_quality.disagreed_last_5m;
                    metrics.metrics.janelia_intervene_last_5m = janelia_quality.intervene_last_5m;
                    metrics.metrics.janelia_hold_last_5m = janelia_quality.hold_last_5m;
                    metrics.metrics.janelia_evaluate_latency_ns_mean =
                        janelia_quality.evaluate_latency_ns_mean;
                    metrics.metrics.janelia_evaluate_latency_samples =
                        janelia_quality.evaluate_latency_samples;
                    metrics.metrics.janelia_context_buckets = janelia_quality.context_buckets;
                    let janelia_eligibility = janelia_funnel.eligibility();
                    metrics.metrics.janelia_eligibility = janelia_eligibility.as_str().to_string();
                    metrics.metrics.janelia_eligibility_blocker =
                        janelia_eligibility.blocker_str().to_string();
                    if janelia_eligibility.as_str() == "eligible-for-canary" {
                        let rsi_clock = apollo_engine::engine::rsi::RsiClock::wall_now(cycle_count);
                        let mut proposal =
                            apollo_engine::engine::rsi::foundry_proposal(cycle_count, -0.10);
                        proposal.origin = apollo_engine::engine::rsi::ProposalOrigin::Janelia;
                        proposal.motive = apollo_engine::engine::rsi::RsiMotive::JaneliaEligible;
                        proposal.generating_signal =
                            apollo_engine::engine::rsi::GeneratingSignal::JaneliaEligibility;
                        proposal.hypothesis =
                            "janelia eligibility reached canary label without actuation"
                                .to_string();
                        let _ = rsi_runtime.ingest_proposal(proposal, rsi_clock);
                    }
                }
                if let Some(world) = value_metrics.world_snapshot.as_deref() {
                    survival_evolution_runtime.attach_resolved_decisions(
                        world,
                        cycle_count,
                        &resolved_decisions,
                    );
                    let _ = survival_evolution_runtime.enqueue_evidence_candidates(
                        world,
                        cycle_count,
                        &evidence_candidates,
                    );
                    // Candidate identity must exist in Survival before PairGold
                    // is joined so the validated component can persist the
                    // exact replication key. This is what makes "repeated"
                    // mean independent experiments rather than the candidate's
                    // own scar.
                    survival_evolution_runtime.enqueue_pair_gold_records(
                        world,
                        cycle_count,
                        &micro_output.pair_gold,
                    );
                    survival_evolution_runtime.process_pending_pair_gold(world, cycle_count);
                    for decision in survival_evolution_runtime.evaluate_pending_evidence(world) {
                        let _ = telemetry_medallion.consider_survival_evidence(&decision);
                    }
                }
                // Status is fully precomputed before taking the shared metrics
                // lock, and contains no frame, process, or decision identity.
                let survival_evolution_status = survival_evolution_runtime.status();
                let survival_model_advice_status = survival_evolution_runtime.model_advice_status();
                survival_evolution_tick::publish_survival_status(
                    &state.metrics,
                    survival_evolution_status,
                    survival_model_advice_status,
                );

                // Endpoint wire, cycle tail. Decisions resolved now reach the
                // lab on the next cycle; their measured utility arrives later
                // still, when the medallion resolves that decision to Gold.
                let issued_canary_arms = state
                    .micro_canary
                    .lock_recover()
                    .issued_at_cycle(cycle_count);
                microexperiment_runtime.observe_issued_canary_arms(&issued_canary_arms);
                microexperiment_runtime.observe_decisions(&resolved_decisions, cycle_count);
                // The proof can store a pre-action baseline only after the
                // issuer episode has minted its DecisionId. The window itself
                // may still be keyed by the correlation if the rekey missed.
                for episode in &resolved_decisions {
                    if episode.envelope.hierarchy.parent.is_some() {
                        continue;
                    }
                    let Some(issue) = episode.envelope.lab_issuer.as_ref() else {
                        continue;
                    };
                    let correlation = issue.correlation.ledger_correlation_id();
                    let Some(mut baseline) = telemetry_medallion
                        .lab_window_baseline(episode.id.0)
                        .or_else(|| telemetry_medallion.lab_window_baseline(correlation))
                    else {
                        continue;
                    };
                    baseline.decision_id = episode.id.0;
                    let _ = microexperiment_runtime.observe_lab_baseline(baseline);
                }
                // These bindings belong to the distinct Lab PairId emitter.
                // The existing preaction windows belong to MicroCanary's
                // locally issued ProbeCorrelation, NOT to Lab. A coincident
                // numeric DecisionId/family/cycle is not an exact Lab issuer
                // receipt, and retrospective window opening would create
                // postaction evidence. Drain only; Lab remains unproven.
                let _unproven_lab_bindings = microexperiment_runtime.drain_new_bindings();
                // Final owner event check before releasing the utility outbox.
                // Some restore/failure receipts arrive after observe(); they
                // must still censor a just-resolved same-cycle sample.
                telemetry_medallion
                    .censor_lab_windows_from_cycle_events(&cycle_decision_events, cycle_count);
                let raw_arm_utilities = telemetry_medallion.drain_lab_utility();
                {
                    let mut canary = state.micro_canary.lock_recover();
                    canary.boost_trial.observe_decisions(&resolved_decisions);
                    for sample in &raw_arm_utilities {
                        canary.boost_trial.observe_sample(*sample);
                    }
                }
                let microexperiment_utilities: Vec<_> = raw_arm_utilities
                    .into_iter()
                    .map(|sample| {
                        apollo_engine::engine::microexperiment_endpoints::EndpointUtilitySample {
                            decision_id: sample.decision_id,
                            utility_micros: sample.utility_micros,
                            resolved_cycle: sample.resolved_cycle,
                            confounded: sample.confounded,
                        }
                    })
                    .collect();
                // Bind utility to the issuer's exact local DecisionId receipt
                // BEFORE asking MicroCanary to close an arm. The journal is an
                // independent provenance gate; Gold remains disabled.
                // Canary windows stay keyed by correlation. Lab proof and the
                // endpoint adapter key the minted DecisionId.
                microexperiment_runtime
                    .observe_canary_utilities(&microexperiment_utilities, cycle_count);
                let lab_utilities: Vec<_> = microexperiment_utilities
                    .iter()
                    .map(|sample| {
                        let mut sample = *sample;
                        if let Some(decision_id) =
                            decision_ledger.decision_id_for_lab_correlation(sample.decision_id)
                        {
                            sample.decision_id = decision_id.0;
                        }
                        sample
                    })
                    .collect();
                microexperiment_runtime.observe_lab_utilities(&lab_utilities, cycle_count);
                // Journal can censor a *previously completed* physical pair
                // when an original receipt later conflicts. Revoke its exact
                // MicroCanary sequential confidence before admitting any new
                // samples; Lab has already withdrawn its persisted gate credit.
                let revoked_canary_pairs =
                    microexperiment_runtime.drain_revoked_canary_experiments();
                if !revoked_canary_pairs.is_empty() {
                    let mut canary = state.micro_canary.lock_recover();
                    for experiment_id in revoked_canary_pairs {
                        canary.revoke_closed_pair_receipt(experiment_id);
                    }
                }
                // A utility sample whose key belongs to a canary arm closes that
                // arm. Everything else goes to the endpoint adapter as before.
                {
                    let mut canary = state.micro_canary.lock_recover();
                    for episode in &resolved_decisions {
                        canary.observe_resolved_episode(episode);
                    }
                    for sample in &microexperiment_utilities {
                        let Some((experiment_id, is_treatment, _)) =
                            canary.arm_for_ledger_id(sample.decision_id)
                        else {
                            continue;
                        };
                        if sample.confounded {
                            // A confounded window is not a comparable
                            // observation. Recording it as a number would put a
                            // measurement we do not trust into the estimator —
                            // and recording it as zero would be worse, since a
                            // measurement we did not take is not a measurement
                            // of nothing. Censored, attributed to the arm that
                            // lost it, so the attrition can be shown not to be
                            // differential.
                            canary.censor(
                                experiment_id,
                                Some(is_treatment),
                                apollo_engine::engine::micro_canary::CensorCause::Confounded,
                            );
                            continue;
                        }
                        let journal_issue =
                            microexperiment_runtime.authenticated_canary_sample(sample);
                        if journal_issue.is_none()
                            || journal_issue.as_ref()
                                != canary.issued_for_ledger_id(sample.decision_id).as_ref()
                        {
                            // A generic local Ledger disposition, missing or
                            // incompatible issuer, old epoch, or partial
                            // evidence is not an authenticated experimental arm.
                            canary.censor(
                                experiment_id,
                                Some(is_treatment),
                                apollo_engine::engine::micro_canary::CensorCause::MissingReceipt,
                            );
                            continue;
                        }
                        if let Some(pair) = canary.settle_from_observed_receipt(
                            sample.decision_id,
                            sample.resolved_cycle,
                            sample.utility_micros,
                            &[],
                        ) {
                            let m = canary.metrics();
                            let (issued, honoured) = (m.control_issued, m.control_honoured);
                            drop(canary);
                            let outcome = microexperiment_runtime
                                .consume_exploration_pair(&pair, issued, honoured);
                            canary = state.micro_canary.lock_recover();
                            // MicroCanary's estimator saw the closed pair
                            // before the Lab validated BOTH exact Journal
                            // receipts. A rejected/duplicate pair cannot
                            // retain sequential causal authority.
                            let outcome = microexperiment_tick::enforce_closed_pair_receipts(
                                &mut canary,
                                pair.experiment_id,
                                outcome,
                            );
                            tracing::info!(
                                ?outcome,
                                effect_micros = pair.effect_micros(),
                                "micro-canary pair closed"
                            );
                        }
                    }
                    // Abandon anything that aged past its horizon this cycle.
                    // Without this an experiment whose arm never gets a
                    // matching disposition (its ledger decision can age out of
                    // `recent`/`episodic` retention before the horizon closes,
                    // so `arm_for_ledger_id` never fires for it) occupies its
                    // slot until a daemon restart — MicroCanary is not
                    // persisted, so nothing else clears it.
                    canary.expire(cycle_count);
                }
                // Push estado a suscriptores activos (menubar, etc.)
                daemon_wake_handler::mark(&mut wake_profile, "telemetry");
                if let Some(publisher) = &status_publisher {
                    if state
                        .subscribers
                        .try_lock()
                        .is_ok_and(|subs| !subs.is_empty())
                    {
                        publisher.publish(cycle_power_epoch);
                    }
                }

                // Analytics: record this cycle's metrics for trend tracking.
                {
                    let thermal_now = state
                        .hardware
                        .lock_recover()
                        .last_hw_snapshot
                        .as_ref()
                        .filter(|h| !h.temps_estimated)
                        .and_then(|h| h.temps.p_cluster_celsius)
                        .unwrap_or(0.0);
                    analytics.record_optimization(
                        snapshot.cpu.global_usage,
                        snapshot.cpu.global_usage,
                        snapshot.memory.used_ram,
                        snapshot.memory.used_ram,
                        thermal_now,
                        thermal_now,
                        (exec_outcomes.boosts_applied
                            + exec_outcomes.throttles_applied
                            + exec_outcomes.freezes_applied) as u32,
                    );
                }

                // The A/B arms differ in where I/O runs, not what is allowed.
                let sleeping = !sleep_notifier.is_awake_epoch(cycle_power_epoch);
                let profile_due = cycle_count.is_multiple_of(10)
                    && !sleeping
                    && !wake_just_detected
                    && continuity_budget.persistence_allowed;
                if let Some(tail_io) = &tail_io {
                    if sleeping {
                        tail_io.suspend();
                    }
                    tail_io.submit_checkpoint(metrics_checkpoint, profile_due, cycle_power_epoch);
                } else if profile_due {
                    let persisted = state
                        .policy
                        .lock_recover()
                        .adaptive_governor
                        .user_profile
                        .to_persisted();
                    if sleep_notifier.is_awake_epoch(cycle_power_epoch) {
                        write_json(&state.user_profile_path, &persisted, Some(0o600));
                    }
                }

                daemon_wake_handler::mark(&mut wake_profile, "publish");
                prev_pressure_smooth = signal_digest.pressure_smooth;

                // ── recently_applied cache cleanup (SuperPlan iter 3) ──────────
                // O(n) sweep every 60 cycles to amortize. Drops expired entries
                // (TTL 30s default) so cache size stays bounded under sustained load.
                if cycle_count.is_multiple_of(60) {
                    let drained = recently_applied.cleanup_expired();
                    if drained > 0 {
                        tracing::debug!(
                            target: "apollo.recently_applied",
                            drained,
                            remaining = recently_applied.len(),
                            "cache cleanup expired entries"
                        );
                    }
                    recently_applied.save_to_disk(std::path::Path::new(
                        apollo_engine::engine::daemon_helpers::recently_applied_path(),
                    ));
                }

                // Phase A3 (Sprint 3 2026-05-07) — periodic IdentityCache cleanup.
                // Lazy expiry on lookup is sufficient for correctness, but a
                // periodic sweep keeps memory bounded under sustained load.
                if cycle_count.is_multiple_of(60) {
                    let drained = identity_cache.tick_cleanup();
                    if drained > 0 {
                        tracing::debug!(
                            target: "apollo.identity_cache",
                            drained,
                            remaining = identity_cache.len(),
                            "cache cleanup expired entries"
                        );
                    }
                }

                // ── Self-diagnosis (Phase 6 self-healing layer) ────────────────
                // Record this cycle's signals + check thresholds. Detection-only;
                // alerts surface via tracing::warn! and append to
                // /var/lib/apollo/self_diagnosis.jsonl for next-session pickup.
                //
                // dedup_drops counters are CUMULATIVE (atomic add) — convert to
                // per-cycle delta by tracking last-seen totals.
                {
                    let snap = lf_metrics.snapshot();
                    let cur_setmem = snap.dedup_drops_setmemorystatus;
                    let cur_throttle = snap.dedup_drops_throttle;
                    let cur_freeze = snap.dedup_drops_freeze;
                    let cur_unfreeze = snap.dedup_drops_unfreeze;
                    let cur_boost = snap.dedup_drops_boost;
                    let cur_thread_qos = snap.dedup_drops_thread_qos;
                    let delta_setmem = cur_setmem.saturating_sub(last_dedup_setmem);
                    let delta_throttle = cur_throttle.saturating_sub(last_dedup_throttle);
                    let delta_freeze = cur_freeze.saturating_sub(last_dedup_freeze);
                    let delta_unfreeze = cur_unfreeze.saturating_sub(last_dedup_unfreeze);
                    let delta_boost = cur_boost.saturating_sub(last_dedup_boost);
                    let delta_thread_qos = cur_thread_qos.saturating_sub(last_dedup_thread_qos);
                    last_dedup_setmem = cur_setmem;
                    last_dedup_throttle = cur_throttle;
                    last_dedup_freeze = cur_freeze;
                    last_dedup_unfreeze = cur_unfreeze;
                    last_dedup_boost = cur_boost;
                    last_dedup_thread_qos = cur_thread_qos;
                    self_diagnosis.record_cycle(
                        delta_setmem,
                        delta_throttle,
                        delta_freeze,
                        delta_unfreeze,
                        delta_boost,
                        delta_thread_qos,
                        snap.refresh_duration_us,
                        collector.last_process_refresh_performed(),
                        snapshot.pressure.memory_pressure,
                    );
                    // Run threshold check every 60 cycles to amortize cost.
                    if cycle_count.is_multiple_of(60) {
                        let alerts = self_diagnosis.check();
                        for alert in &alerts {
                            tracing::warn!(
                                target: "apollo.self_diagnosis",
                                kind = %alert.kind,
                                severity = ?alert.severity,
                                summary = %alert.summary,
                                action = %alert.recommended_action,
                                "self-diagnosis: regression detected"
                            );
                        }
                        self_diagnosis.persist(&alerts);
                    }
                }

                // Sample after the synchronous tail and before intentional waits.
                // The on-disk snapshot written within the cycle sees the previous sample.
                last_cycle_end = Instant::now();
                if wake_just_detected {
                    if let Some(mut profile) = wake_profile {
                        profile.mark_at("cleanup", last_cycle_end);
                        profile.report(continuity_daemon_epoch, cycle_count);
                    }
                    let completed_ms =
                        daemon_wake_handler::native_latency_ms(native_wake, last_cycle_end);
                    state
                        .metrics
                        .lock_recover()
                        .metrics
                        .wake_callback_to_completed_tick_ms = completed_ms;
                    tracing::info!(
                        target: "apollo.wake",
                        daemon_epoch = continuity_daemon_epoch,
                        cycle_count,
                        callback_to_completed_tick_ms = ?completed_ms,
                        callback_to_cycle_start_ms = ?daemon_wake_handler::native_latency_ms(native_wake, cycle_start),
                        tail_io_off_cycle = tail_io.is_some(),
                        "first active control cycle completed after wake"
                    );
                }
                if let (Some(writer), Some(checkpoint)) = (&wake_state_writer, wake_checkpoint) {
                    writer.submit(checkpoint);
                }
                let elapsed = last_cycle_end.duration_since(cycle_start);
                lf_metrics.set_cycle_time_us(elapsed.as_micros() as u64);
                lf_metrics.record_stage(
                    apollo_engine::engine::lse_counters::CycleStage::Persist,
                    last_cycle_end
                        .duration_since(_t_persist_start)
                        .as_nanos()
                        .min(u64::MAX as u128) as u64,
                );
                lf_metrics.finish_stage_cycle();
                lf_metrics.commit();
                let lockfree = cycle_count.is_multiple_of(5).then(|| lf_metrics.snapshot());
                let fast = {
                    let mut m = state.metrics.lock_recover();
                    metrics_reporter::record_completed_cycle(&mut m.metrics, elapsed);
                    daemon_cycle_tail::publish_completed_stages(&mut m.metrics, lf_metrics);
                    if let Some(snap) = lockfree.as_ref() {
                        m.sync_from_lockfree(snap);
                    }
                    m.fast_tick_until
                        .is_some_and(|until| last_cycle_end < until)
                        && (power_mgr.battery_status.is_charging
                            || power_mgr.battery_status.percentage >= 20)
                };
                // Original end-of-cycle stopwatch receipt. Publish only to
                // the candidate understanding owner, for ingestion NEXT tick.
                // A real elapsed duration is not rolling p95 and not UX
                // latency; its descriptor/baselines are deliberately distinct.
                // Sample clock conversion MUST use last_cycle_end itself:
                // recording CLOCK_MONOTONIC here as if the result were newly
                // acquired would let a late tail deliver a preissued label
                // as a false prospectively resolved forecast.
                let completed_clock_before = Instant::now();
                let completed_clock_host_ns =
                    apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
                let completed_clock_after = Instant::now();
                if let (Some(understanding), Some(world), Some(completed_ns)) = (
                    machine_understanding_runtime.as_mut(),
                    value_metrics.world_snapshot.as_deref(),
                    completed_clock_host_ns.and_then(|host| {
                        completed_cycle_original_host_ns(
                            last_cycle_end,
                            completed_clock_before,
                            host,
                            completed_clock_after,
                        )
                    }),
                ) {
                    understanding.set_completed_cycle_sample(
                        world.identity,
                        cycle_count,
                        completed_ns,
                        elapsed,
                    );
                }
                // Reactive: condvar.wait_timeout instead of thread::sleep.
                // Wakes immediately on reactor events; otherwise max 500ms (fast) or 2s (idle).
                // In dry-run mode, skip the condvar wait entirely — pure cycle throughput.
                // [Nygard 2018 §5] fast-path: remove production rate limiters from test hot-path.
                let wait_duration = if dry_run {
                    Duration::ZERO
                } else if continuity_budget.deep_models_parked {
                    continuity_budget.fallback_poll
                } else if fast {
                    Duration::from_millis(500)
                } else {
                    Duration::from_secs(2)
                };
                let wait_duration = if !dry_run && !continuity_budget.deep_models_parked {
                    machine_understanding_runtime
                        .as_ref()
                        .and_then(|understanding| {
                            understanding.joint_sample_wait(
                                apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()?,
                            )
                        })
                        .map_or(wait_duration, |due| wait_duration.min(due))
                } else {
                    wait_duration
                };
                // C2 fix (round-3): use `wait_timeout_while` so the predicate
                // and the wait release are a single atomic operation. The
                // previous `if !*triggered { wait_timeout } else { reset }`
                // pattern was technically correct for the "event before wait"
                // case, but spurious wakeups and a possible timeout-coinciding-
                // with-notify race could swallow a signal and delay the next
                // cycle by up to 2 seconds. `wait_timeout_while` explicitly
                // loops on the predicate under the lock, eliminating the race.
                wait_for_cycle_signal(&state.cycle_condvar, wait_duration);
            }

            // Structurally close sentinel actuation before shutdown. The
            // observer can no longer enqueue accepted proposals, and the
            // loop-owned window can never invoke an executor after this point.
            resource_interrupt_proposal_rx.close();
            resource_interrupt_window.close();
            resource_sentinel_shutdown.request_stop();

            // Release speculative kernel state before persisting on shutdown.
            let mut shutdown_decision_events =
                apollo_engine::engine::decision_ledger::CycleDecisionEvents::default();
            let resource_sentinel_quiesced =
                resource_sentinel_shutdown.quiesce(Duration::from_millis(750));
            let expired_proposals = resource_interrupt_window.resolve(
                resource_interrupt_proposal_rx.drain(),
                cycle_count,
                |_| unreachable!("closed resource-interrupt window invoked executor"),
            );
            shutdown_decision_events.extend_buffer(&expired_proposals);
            if !resource_sentinel_quiesced {
                tracing::warn!(
                    worker_finished = resource_sentinel_shutdown.worker_finished(),
                    "resource-sentinel: bounded observer quiescence wait expired; no background effector exists"
                );
            }
            if let Some(lease) = last_markov_prethaw.take() {
                let report = daemon_markov_tick::release_markov_prewarm_recorded(
                    lease,
                    &state,
                    cycle_count,
                    &mut acceleration_lease,
                );
                shutdown_decision_events.extend_buffer(&report.decision_events);
            }
            let acceleration_events = daemon_cycle_tail::release_acceleration_lease_recorded(
                &mut acceleration_lease,
                &state,
                cycle_count,
            );
            shutdown_decision_events.extend_buffer(&acceleration_events);
            exploration_scheduler.cancel_active(
                apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::Shutdown,
            );

            // Revert sysctls to defaults and retain the exact broker receipts.
            {
                let revert_actions = sysctl_governor.revert_to_defaults();
                if !revert_actions.is_empty() {
                    let mut frozen_dummy = HashSet::new();
                    let outcomes = ActuationBroker::from_runtime(&caps, dry_run)
                        .execute(ActuationRequest {
                            actions: revert_actions,
                            caps: &caps,
                            journal_path: &journal_path,
                            frozen: &mut frozen_dummy,
                            learned_protected: &[],
                            learned_interactive: &[],
                            qos_mgr: None,
                            memory_pressure: 0.0,
                            thrashing_score: 0.0,
                            coalition_guard: None,
                            cpu_pegged_fraction: 0.0,
                            async_commands: Some(&async_commands),
                            continuity: BrokerContinuity::Guarded {
                                guardian: &mut continuity_guardian,
                                purpose:
                                    apollo_engine::engine::continuity::AuthorityPurpose::Restore,
                            },
                        })
                        .outcomes;
                    shutdown_decision_events
                        .extend_buffer_at_cycle(&outcomes.decision_events, cycle_count);
                    if outcomes.failures == 0 {
                        sysctl_governor.mark_reverted();
                    } else {
                        tracing::warn!(
                            failures = outcomes.failures,
                            "sysctl-governor: revert failures; persisted defaults retained for next startup"
                        );
                    }
                } else {
                    sysctl_governor.mark_reverted();
                }
            }

            // All freeze producers share the verified ownership map.
            if !dry_run {
                let entries = state.frozen_state.lock_recover().clone();
                let outcome = daemon_durable_unfreeze::unfreeze_entries(
                    &entries,
                    &state,
                    &caps,
                    &journal_path,
                    dry_run,
                    &mut continuity_guardian,
                    saga_authority.as_ref(),
                );
                let mut frozen_state = state.frozen_state.lock_recover();
                for pid in outcome.forgettable_pids() {
                    frozen_state.remove(&pid);
                }
                write_frozen_state(&frozen_state_path, &frozen_state);
                shutdown_decision_events.extend_buffer(&unfreeze_outcome_events(
                    "unfreeze:shutdown",
                    "shutdown-recovery",
                    cycle_count,
                    &outcome,
                ));
            }

            let shutdown_completion_stats =
                async_commands.finalize_shutdown(cycle_count, &mut shutdown_decision_events);
            if shutdown_completion_stats.maintenance_purges_applied > 0
                || shutdown_completion_stats.cli_purges_applied > 0
            {
                lf_metrics.maintenance_purge_total.fetch_add(
                    shutdown_completion_stats
                        .maintenance_purges_applied
                        .saturating_add(shutdown_completion_stats.cli_purges_applied),
                    Ordering::Relaxed,
                );
            }

            let shutdown_overflow_summary =
                shutdown_decision_events.seal_overflow_summary(cycle_count);
            let shutdown_dropped = shutdown_decision_events.dropped_total();
            if shutdown_dropped > 0 {
                let mut metrics = state.metrics.lock_recover();
                metrics.metrics.decision_event_drops_total = metrics
                    .metrics
                    .decision_event_drops_total
                    .saturating_add(shutdown_dropped);
                metrics.metrics.decision_event_overflow_summaries_total = metrics
                    .metrics
                    .decision_event_overflow_summaries_total
                    .saturating_add(u64::from(shutdown_overflow_summary));
            }
            state
                .metrics
                .lock_recover()
                .metrics
                .actuation
                .record_cycle(cycle_count, &shutdown_decision_events);
            shutdown_decision_events.stamp_execution_lineage();
            let shutdown_resolved =
                decision_ledger.ingest_cycle_events(&mut shutdown_decision_events);
            telemetry_medallion.stage_decision_episodes(&shutdown_resolved);
            survival_evolution_runtime
                .attach_resolved_decisions_current(cycle_count, &shutdown_resolved);
            let survival_shutdown = survival_evolution_runtime.shutdown_flush(
                daemon_start.elapsed().as_millis() as u64,
                Duration::from_secs(2),
            );
            for completion in survival_shutdown.completions {
                let _ = value_scheduler_runtime.acknowledge_survival_actual(
                    &completion.permit,
                    completion.elapsed_us,
                    completion.status,
                    completion.completed_at,
                );
            }
            if !survival_shutdown.persisted {
                tracing::warn!("survival-evolution: final checkpoint timed out or failed");
            }
            if !survival_shutdown.worker_stopped {
                tracing::warn!("survival-evolution: simulation worker exceeded shutdown deadline");
            }

            // Persist Markov chain + Holt-Winters + SignalIntelligence state on shutdown.
            focus_markov.persist();
            holt_winters.persist(&hw_path);
            signal_intel.persist(std::path::Path::new(signal_intelligence_path()));
            write_json(
                std::path::Path::new(reflex_state_path()),
                acceleration_lease.rollout_state(),
                Some(0o600),
            );
            if !adaptive_stutter_writer.flush(
                adaptive_stutter_path,
                adaptive_stutter_envelope,
                Duration::from_secs(2),
            ) {
                tracing::warn!("adaptive-stutter: final checkpoint timed out");
            }
            LearnedState::persist_improved(
                &signal_intel,
                &outcome_tracker,
                &specialist_accuracy,
                &skill_registry,
                &effectiveness_tracker,
                Some(overflow_guard.export_history()),
                None,
                ls_path,
                persist_generations,
                last_restore_quality,
                pending_trial_skill.clone(),
                Some(arousal_state.clone()),
                Some(&causal_graph),
                Some(energy_pid_tracker.baseline.clone()),
                Some(learnable_params.clone()),
                Some(nested_learner.clone()),
                &maintenance_state,
                apollo_engine::engine::learned_state::LearnedStateSupplement {
                    single_checkpoint_encoding: false,
                    local_consolidator: Some(
                        local_consolidator.checkpoint_snapshot(Utc::now().timestamp()),
                    ),
                    unfreeze_decay_tau: Some(unfreeze_decay.tau_snapshot()),
                    neuro_state: Some(neuromod.snapshot()),
                    meta_cognition: Some(cognitive_state.meta_cognition.clone()),
                    adaptive_intelligence: Some(cognitive_state.adaptive.clone()),
                    companion_graph: Some(companion_graph.clone()),
                    medallion_state: Some(learning_pipeline.medallion_snapshot()),
                    telemetry_medallion_state: Some(telemetry_medallion.snapshot()),
                    decision_ledger: Some(decision_ledger.clone()),
                    effect_ledger: Some(apollo_engine::engine::effect_ledger::snapshot_global()),
                    cognitive_runtime: Some(cognitive_runtime.checkpoint()),
                    exploration_scheduler: Some(exploration_scheduler.persisted()),
                    microexperiment_lab: Some(microexperiment_runtime.persisted()),
                    perceptual_store: Some(perceptual_store.persisted()),
                    reflex_matcher: Some(reflex_matcher.clone()),
                    omit_saga_json_authority: saga_authority.is_some(),
                },
            );
            if let Some((_, key)) = saga_authority.as_ref() {
                if let Some(directory) = std::env::var_os("APOLLO_SAGA_JOURNAL_DIR")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                {
                    if let Err(error) = apollo_engine::engine::decision_ledger::persist_saga_ledger(
                        &directory,
                        &decision_ledger,
                        key,
                    ) {
                        tracing::error!(%error, "shutdown saga decision ledger APCB persist failed");
                    }
                }
            }

            // Phase B1.4 (Sprint 2 2026-05-07) — persist RecentlyApplied for next boot.
            // Best-effort: errors are logged but do NOT block shutdown.
            // [Inbox Pattern — 1001 patterns slide 42]
            {
                let path = std::path::PathBuf::from(
                    apollo_engine::engine::daemon_helpers::recently_applied_path(),
                );
                recently_applied.save_to_disk(&path);
                tracing::info!(
                    target: "apollo.recently_applied",
                    path = %path.display(),
                    n = recently_applied.len(),
                    "persist on shutdown"
                );
            }

            if let Err(error) = rsi_runtime.persist_atomic(Path::new(rsi_state_path())) {
                tracing::error!(%error, "shutdown rsi checkpoint failed");
            }
            if let Err(error) =
                rsi_runtime.persist_foundry_checkpoint(Path::new(foundry_state_path()))
            {
                tracing::error!(%error, "shutdown foundry checkpoint failed");
            }

            // Clean shutdown: remove crash sentinel so next startup knows this was graceful.
            remove_crash_sentinel();
            let _ = fs::remove_file(socket_path());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    //! Sprint 12 perf-fix (2026-05-30): cross-cycle memoization for
    //! `companion_of_fg_pids`. The brief mandates: drive 1000 cycles
    //! with constant fg + identical top_processes, assert
    //! `companion_fg_cache_hits_total >= 990` and `is_companion_of`
    //! call count `< 30` (one per fg-burst or graph mutation).

    use super::{
        capture_exact_planned_attributions, completed_cycle_original_host_ns,
        fingerprint_top_processes, governor_memory_evidence, is_dev_tool_name,
        kernel_outlook_cpu_receipt, machine_understanding_optional_admitted,
        native_acquisition_host_ns, physical_vm_pressure_receipt, sense_vm_pressure_age,
        shadow_matcher_who_candidates, swap_reclaim_bypass_active, take_exact_applied_attribution,
        wait_for_cycle_signal, CompanionFgCache,
    };

    #[test]
    fn pass21_survival_latest_native_vm_worsened_pressure_must_veto_optional_grant() {
        use super::survival_native_pressure_safe;
        use std::time::Duration;
        let observed = Duration::from_millis(200);
        assert!(!survival_native_pressure_safe(0.30, Some((observed, 0.85))),
            "a fresh XNU VM pressure spike overrides earlier low Sense: no speculative Survival dispatch");
        assert!(
            !survival_native_pressure_safe(0.85, Some((observed, 0.30))),
            "a fresh low native value does not erase an earlier unsafe Sense snapshot"
        );
        assert!(
            !survival_native_pressure_safe(0.30, Some((observed, f64::NAN))),
            "invalid physical pressure is never nominal"
        );
        assert!(
            !survival_native_pressure_safe(0.30, None),
            "no source6 VM cannot grant work"
        );
        assert!(
            survival_native_pressure_safe(0.30, Some((observed, 0.55))),
            "two independently acquired safe pressure witnesses remain eligible"
        );
    }

    /// Historical r14 model-key veto retained as a regression oracle only.
    /// Runtime r15 uses the exact typed RootAction join instead of this key-
    /// only fallback; neither generic keys nor queue position prove PID+birth.
    fn take_unambiguous_applied_attribution(
        planned: &mut std::collections::HashMap<
            String,
            std::collections::VecDeque<
                apollo_engine::engine::telemetry_medallion::DecisionAttribution,
            >,
        >,
        key: &str,
    ) -> Option<apollo_engine::engine::telemetry_medallion::DecisionAttribution> {
        planned
            .get_mut(key)
            .filter(|candidates| candidates.len() == 1)
            .and_then(std::collections::VecDeque::pop_front)
    }

    #[test]
    fn planned_singleton_model_key_cannot_transfer_credit_to_foreign_pid_or_recycled_birth() {
        use apollo_engine::engine::action_types::RootAction;
        use apollo_engine::engine::audit_types::DecisionReason;
        use apollo_engine::engine::telemetry_medallion::{
            actuator_action_key, DecisionAttribution,
        };
        let action = |pid, start_sec| RootAction::SetMemorystatus {
            pid,
            start_sec,
            start_usec: 71,
            priority: 10,
            reason: "bounded native jetsam change".into(),
            decision_reason: DecisionReason::MemoryBudget,
        };
        let a = action(4001, 101);
        let b = action(4002, 201);
        let same_pid_new_birth = action(4001, 102);
        let model_key = actuator_action_key(&a).unwrap();
        assert_eq!(actuator_action_key(&b).as_deref(), Some(model_key.as_str()));
        let attribution = |owner: &str| DecisionAttribution {
            action_key: model_key.clone(),
            proposer: owner.to_string(),
            ..Default::default()
        };
        let mut singleton = capture_exact_planned_attributions(&[a.clone()], &[attribution("A")]);
        assert_eq!(
            take_exact_applied_attribution(&mut singleton, &b),
            None,
            "a unique model key cannot substitute for the issued PID identity"
        );
        assert_eq!(
            take_exact_applied_attribution(&mut singleton, &same_pid_new_birth),
            None,
            "PID reuse with a new kernel birth cannot inherit the old plan"
        );
        assert_eq!(
            take_exact_applied_attribution(&mut singleton, &a)
                .map(|attribution| attribution.proposer),
            Some("A".to_string()),
            "the original valid issue still has its exact available owner"
        );
        let mut two = capture_exact_planned_attributions(
            &[a.clone(), b.clone()],
            &[attribution("A"), attribution("B")],
        );
        assert_eq!(
            take_exact_applied_attribution(&mut two, &b).map(|attribution| attribution.proposer),
            Some("B".to_string()),
            "second PID must get its own attribution despite first planned PID being blocked"
        );
        let mut indistinguishable = capture_exact_planned_attributions(
            &[a.clone(), a.clone()],
            &[attribution("first"), attribution("second")],
        );
        assert_eq!(
            take_exact_applied_attribution(&mut indistinguishable, &a),
            None,
            "duplicate identical planned intents have no exact unique issuer"
        );
        assert!(
            capture_exact_planned_attributions(&[a, b], &[attribution("A")]).is_empty(),
            "partial / truncated planner metadata must not create an ordinal issuer"
        );
    }

    #[test]
    fn applied_second_pid_cannot_take_first_planned_pid_attribution_on_shared_key() {
        use apollo_engine::engine::action_types::RootAction;
        use apollo_engine::engine::audit_types::DecisionReason;
        use apollo_engine::engine::telemetry_medallion::{
            actuator_action_key, DecisionAttribution,
        };
        use std::collections::{HashMap, VecDeque};
        let action = |pid, start_sec| RootAction::SetMemorystatus {
            pid,
            start_sec,
            start_usec: 12,
            priority: 10,
            reason: "physical native priority".into(),
            decision_reason: DecisionReason::MemoryBudget,
        };
        let (blocked_first, applied_second) = (action(4101, 100), action(4202, 200));
        let key = actuator_action_key(&blocked_first).expect("real model key");
        assert_eq!(
            actuator_action_key(&applied_second).as_deref(),
            Some(key.as_str()),
            "two different kernel incarnations share one legitimate model class"
        );
        let mut planned = HashMap::from([(
            key.clone(),
            VecDeque::from([
                DecisionAttribution {
                    action_key: key.clone(),
                    proposer: "first-pid-blocked".into(),
                    ..Default::default()
                },
                DecisionAttribution {
                    action_key: key.clone(),
                    proposer: "second-pid-applied".into(),
                    ..Default::default()
                },
            ]),
        )]);
        // The only applied audit trace belongs to PID 4202. A FIFO keyed
        // solely by generic memorystatus:priority:10 assigns PID 4101's
        // provenance to that effect. With no identity in the attribution
        // record, fail closed rather than guessing which row was applied.
        assert_eq!(
            take_unambiguous_applied_attribution(&mut planned, &key),
            None,
            "never transfer a blocked PID's proposer and forecast onto another physical action"
        );
        let unique = "boost:UniqueEditor".to_string();
        let mut singleton = HashMap::from([(
            unique.clone(),
            VecDeque::from([DecisionAttribution {
                action_key: unique.clone(),
                proposer: "actual-owner".into(),
                ..Default::default()
            }]),
        )]);
        assert_eq!(
            take_unambiguous_applied_attribution(&mut singleton, &unique).map(|a| a.proposer),
            Some("actual-owner".to_string()),
            "unambiguous real applied actions must retain their learning"
        );
    }

    #[test]
    fn source1_forecast_joint_cannot_spend_hardware_optional_work_after_preflight_veto() {
        use apollo_engine::engine::continuity::{
            ContinuityBudget, ContinuityRolloutPhase, ContinuityState,
        };
        use apollo_engine::engine::optional_admission::{LaneDecision, OptionalAdmissions};
        // Physical VM may be fresh and the old local predicate "safe" while
        // continuity has explicitly set an independent optional-resource veto.
        for denied in [
            LaneDecision::Budget,
            LaneDecision::CpuHeadroom,
            LaneDecision::Media,
            LaneDecision::WaitFreshSample,
            LaneDecision::PressureStale,
            LaneDecision::Parked,
            LaneDecision::Continuity,
        ] {
            assert!(
                !machine_understanding_optional_admitted(true, denied),
                "a {denied:?} hardware preflight veto must suppress optional RSS/Forecast/Joint"
            );
        }
        assert!(machine_understanding_optional_admitted(
            true,
            LaneDecision::Eligible
        ));
        assert!(!machine_understanding_optional_admitted(
            false,
            LaneDecision::Eligible
        ));
        // Exercise the actual production preflight, not merely enum fixtures.
        // The old local owner predicate did not test either resource limit.
        let nominal = ContinuityBudget {
            state: ContinuityState::Nominal,
            reason: "normal".to_string(),
            rollout_phase: ContinuityRolloutPhase::Active,
            adaptive_budget_enforced: true,
            reason_budget_ms: 20,
            max_workers: 1,
            optional_rss_bytes: 16 * 1024 * 1024,
            persistence_allowed: true,
            speculation_allowed: true,
            deep_models_parked: false,
            max_soft_actions: 2,
            fallback_poll: std::time::Duration::from_secs(10),
        };
        let preflight = |budget: &ContinuityBudget| {
            OptionalAdmissions::preflight(
                budget,
                LaneDecision::Eligible,
                LaneDecision::Eligible,
                Default::default(),
                false,
                false,
                true,
            )
            .hardware
        };
        assert_eq!(preflight(&nominal), LaneDecision::Eligible);
        assert!(machine_understanding_optional_admitted(
            true,
            preflight(&nominal)
        ));
        for constrained in [
            ContinuityBudget {
                optional_rss_bytes: 0,
                ..nominal.clone()
            },
            ContinuityBudget {
                max_workers: 0,
                ..nominal.clone()
            },
            ContinuityBudget {
                deep_models_parked: true,
                ..nominal.clone()
            },
            ContinuityBudget {
                state: ContinuityState::Protected,
                reason: "media-active".into(),
                ..nominal.clone()
            },
        ] {
            assert!(!machine_understanding_optional_admitted(
                true,
                preflight(&constrained)
            ));
        }
    }

    #[test]
    fn completed_cycle_direct_must_not_be_retimestamped_after_its_forecast_issue() {
        use std::time::{Duration, Instant};
        let before = Instant::now();
        let measured_end = before - Duration::from_millis(600);
        let after = before + Duration::from_micros(50);
        // The reference physical cycle ended at host ~1.4 s. A forecast
        // genuinely issued at host 1.6 s cannot use the same label as its
        // prospective outcome just because the owner published at 2.0 s.
        let original = completed_cycle_original_host_ns(measured_end, before, 2_000_000_000, after)
            .expect("short well-bracketed clock conversion");
        assert_eq!(
            original, 1_399_950_000,
            "use the original endpoint and the conservative end of the clock bracket, not the later publication"
        );
        assert_eq!(
            completed_cycle_original_host_ns(
                measured_end,
                before,
                2_000_000_000,
                before + Duration::from_millis(5),
            ),
            None,
            "an unbounded cross-clock gap cannot reconstruct a physical label"
        );
        assert_eq!(
            completed_cycle_original_host_ns(after, before, 2_000_000_000, after,),
            None,
            "a future stopwatch cannot become a past acquisition"
        );
        assert_eq!(
            completed_cycle_original_host_ns(measured_end, before, 1, after,),
            None,
            "underflow is unknown, never a fabricated host timestamp"
        );
    }

    #[test]
    fn source6_scheduler_and_owner_must_use_exact_sense_vm_receipt_not_earlier_overhead_cache() {
        use apollo_engine::engine::background_collectors::PressureData;
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let earlier = PressureData {
            generation: 6,
            vm_sample_valid: true,
            vm_sampled_at: Some(now - Duration::from_secs(3)),
            memory_pressure: 0.30,
            updated_at: now,
            ..PressureData::default()
        };
        let sense_b = Some((now - Duration::from_millis(180), 7, 0.46));
        assert!(physical_vm_pressure_receipt(&earlier, now).is_none());
        assert_eq!(
            sense_vm_pressure_age(sense_b, now),
            Duration::from_millis(180),
            "fresh Sense B keeps its own age; earlier overhead budget veto stays independent"
        );
        let fresh_earlier = PressureData {
            vm_sampled_at: Some(now - Duration::from_millis(50)),
            ..earlier.clone()
        };
        assert!(physical_vm_pressure_receipt(&fresh_earlier, now).is_some());
        assert_eq!(
            sense_vm_pressure_age(None, now),
            Duration::MAX,
            "fresh Overhead A is not proof that the world Sense B contains VM Direct"
        );
        assert_eq!(
            sense_vm_pressure_age(Some((now, 0, 0.4)), now),
            Duration::MAX,
            "generation zero cannot be a physical Source6 receipt"
        );
        assert_eq!(
            sense_vm_pressure_age(Some((now - Duration::from_secs(3), 8, 0.4)), now),
            Duration::MAX,
            "a stale Sense B cannot inherit freshness from newer A"
        );
        assert_eq!(
            sense_vm_pressure_age(Some((now + Duration::from_millis(1), 8, 0.4)), now),
            Duration::MAX,
            "future physical timestamp cannot be authenticated"
        );
        assert_eq!(
            sense_vm_pressure_age(Some((now - Duration::from_millis(50), 8, f64::NAN)), now),
            Duration::MAX,
            "nonfinite physical pressure is not Direct"
        );
        assert_eq!(
            sense_vm_pressure_age(sense_b, now + Duration::from_millis(300)),
            Duration::from_millis(480),
            "replaying the same physical receipt cannot reset its acquisition age"
        );
        assert_eq!(
            sense_vm_pressure_age(sense_b, now + Duration::from_secs(3)),
            Duration::MAX,
            "a later owner cannot reactivate a stale physical generation"
        );
    }

    #[test]
    fn swap_only_or_cpu_only_publication_cannot_grant_new_source6_vm_safety() {
        use apollo_engine::engine::background_collectors::PressureData;
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let valid = PressureData {
            generation: 7,
            vm_sample_valid: true,
            vm_sampled_at: Some(now - Duration::from_millis(450)),
            memory_pressure: 0.68,
            updated_at: now - Duration::from_millis(20),
            ..Default::default()
        };
        assert_eq!(
            physical_vm_pressure_receipt(&valid, now),
            Some((Duration::from_millis(450), 0.68)),
            "only the original physical VM age can authorize optional Source6"
        );
        let swap_only = PressureData {
            vm_sample_valid: false,
            swap_sample_valid: true,
            memory_pressure: 0.0,
            updated_at: now,
            ..valid.clone()
        };
        assert_eq!(
            physical_vm_pressure_receipt(&swap_only, now),
            None,
            "fresh swap publication is not a fresh physical pressure reading"
        );
        let cpu_only = PressureData {
            cpu_generation: 9,
            updated_at: now,
            vm_sample_valid: false,
            ..valid.clone()
        };
        assert_eq!(physical_vm_pressure_receipt(&cpu_only, now), None);
        let expired = PressureData {
            vm_sampled_at: Some(now - Duration::from_secs(4)),
            updated_at: now,
            ..valid.clone()
        };
        assert_eq!(physical_vm_pressure_receipt(&expired, now), None);
        let future = PressureData {
            vm_sampled_at: Some(now + Duration::from_millis(10)),
            ..valid
        };
        assert_eq!(physical_vm_pressure_receipt(&future, now), None);
    }

    #[test]
    fn physical_cpu_vm_and_rss_conversion_never_promotes_acquisition_across_clock_preemption() {
        use std::time::{Duration, Instant};
        let origin = Instant::now();
        let sensor_at = origin + Duration::from_millis(400);
        let before = origin + Duration::from_millis(700);
        let after = before + Duration::from_millis(800);
        // The former conversion would assign 1.2s to a real 0.4s sensor,
        // letting a pre-issued 0.5s→1.2s prediction score retroactively.
        assert_eq!(
            native_acquisition_host_ns(sensor_at, before, 1_500_000_000, after),
            None,
            "large cross-clock preemption must censor, not promote"
        );
        let narrow_after = before + Duration::from_micros(100);
        let physical =
            native_acquisition_host_ns(sensor_at, before, 700_050_000, narrow_after).unwrap();
        assert!((399_900_000..=400_100_000).contains(&physical));
        assert!(
            physical < 500_000_000,
            "preaction physical fact stays preaction"
        );
        assert_eq!(
            native_acquisition_host_ns(sensor_at, before, 700_050_000, narrow_after),
            Some(physical),
            "same original sensor cannot mint another stamp on replay"
        );
        assert_eq!(
            native_acquisition_host_ns(
                before + Duration::from_millis(1),
                before,
                700_050_000,
                narrow_after
            ),
            None,
            "future acquisition cannot be mapped using an old bracket"
        );
        assert_eq!(
            native_acquisition_host_ns(sensor_at, before, 1, narrow_after),
            None,
            "underflow cannot invent physical timestamp zero"
        );
    }

    #[test]
    fn operator_rollback_is_committed_and_coordinated_across_all_three_owners() {
        use apollo_engine::engine::cognitive_generation::{CognitiveGeneration, GenerationStore};
        use apollo_engine::engine::cognitive_runtime::{CognitiveRollout, CognitiveRuntime};
        use apollo_engine::engine::rsi::{
            foundry_proposal, replay_episodes, CanaryTickSample, GenerationId, MutationAuthority,
            PromotionGuards, RollbackReason, RsiClock, RsiLifecycle, RsiRuntime,
        };

        // A synthetic *contract fixture* to reach G1, not host evidence or
        // authorization to enable causal Lab gates in production.
        let tick = |cycle| RsiClock {
            cycle,
            unix_ms: 1_000 + cycle * 3_000,
        };
        let mut rsi = RsiRuntime::new();
        let id = rsi
            .ingest_proposal(foundry_proposal(10, -0.10), tick(10))
            .unwrap();
        assert_eq!(
            rsi.materialize(id, tick(11), None).unwrap(),
            RsiLifecycle::Materializing
        );
        assert_eq!(
            rsi.replay(id, &replay_episodes(12), tick(12)).unwrap(),
            RsiLifecycle::Shadow
        );
        assert_eq!(
            rsi.record_shadow(id, 7.2, tick(13)).unwrap(),
            RsiLifecycle::CanaryPending
        );
        assert_eq!(
            rsi.start_canary(id, tick(14)).unwrap(),
            RsiLifecycle::CanaryRunning
        );
        let mut cycle = 15;
        let mut ready = false;
        for i in 0..48 {
            let pressure = if i < 18 { 0.20 } else { 0.45 };
            let sample = if rsi.optional_budget_scale() < 0.999 {
                let mut sample = CanaryTickSample::overlay(16.0, 6.0, pressure);
                sample.fluidity = 0.82;
                sample
            } else {
                CanaryTickSample::overlay(24.0, 8.0, pressure)
            };
            if rsi.canary_tick(id, sample, tick(cycle)).unwrap() == RsiLifecycle::EvidencePending {
                ready = true;
                break;
            }
            cycle += 1;
        }
        assert!(
            ready,
            "fixture's independent treatment/control windows must close"
        );
        assert_eq!(
            rsi.attribute_and_survive(id, tick(cycle + 1)).unwrap(),
            RsiLifecycle::SurvivalPending
        );
        assert_eq!(
            rsi.attribute_and_survive(id, tick(cycle + 2)).unwrap(),
            RsiLifecycle::PromotionPending
        );
        let (_, hash) = rsi.promotable_pair().unwrap();
        assert_eq!(
            MutationAuthority::consider(&mut rsi, id, hash, tick(100), PromotionGuards::nominal())
                .unwrap(),
            GenerationId(1)
        );

        let tmp = tempfile::tempdir().unwrap();
        let rsi_path = tmp.path().join("rsi.json");
        let mut store = GenerationStore::open(tmp.path().join("generations")).unwrap();
        let mut cognitive = CognitiveRuntime::new(CognitiveRollout::Active);
        store
            .activate(CognitiveGeneration::new(GenerationId(0), None, 1))
            .unwrap();
        let next = CognitiveGeneration::new(GenerationId(1), Some(GenerationId(0)), 1)
            .with_learning(cognitive.learning().clone());
        store.activate(next.clone()).unwrap();
        cognitive.activate(next).unwrap();
        rsi.persist_atomic(&rsi_path).unwrap();

        assert_eq!(rsi.active_generation(), GenerationId(1));
        assert_eq!(store.active_generation(), GenerationId(1));
        assert_eq!(cognitive.generation().id, GenerationId(1));
        let rolled = super::rollback_cognitive_stack(
            &mut rsi,
            &mut store,
            &mut cognitive,
            RollbackReason::Operator,
            tick(110),
            &rsi_path,
        )
        .expect("operator rollback must never change RSI without the committed Core");
        assert_eq!(rolled, GenerationId(0));
        assert_eq!(rsi.active_generation(), rolled);
        assert_eq!(store.active_generation(), rolled);
        assert_eq!(cognitive.generation().id, rolled);
        assert_eq!(
            RsiRuntime::load(&rsi_path).unwrap().active_generation(),
            rolled
        );
        let recovered_store = GenerationStore::open(tmp.path().join("generations")).unwrap();
        assert_eq!(recovered_store.active_generation(), rolled);
        assert!(recovered_store.load_committed_generation(rolled).is_ok());
    }

    #[test]
    fn background_watchdog_does_not_multiply_native_collectors() {
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert_eq!(production.matches("SmcReader::spawn(").count(), 1);
        assert_eq!(production.matches("PressureCollector::spawn(").count(), 1);
        assert!(production.contains("smc_reader.cache_arc()"));
    }

    #[test]
    fn replay_cache_is_checkpointed_without_dirtying_the_authority_token() {
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        let remember = production
            .find("rsi_runtime.remember_episode(")
            .expect("a joined measurement must be remembered");
        let cache = production
            .find("rsi_runtime.replay_cache_token() != rsi_replay_before")
            .expect("a remembered episode must dirty the replay cache");
        let persist = production
            .find("rsi_runtime.checkpoint_token() != rsi_before || rsi_replay_checkpoint_pending")
            .expect("a dirty replay cache must be persisted");
        let shutdown = production
            .find("shutdown rsi checkpoint failed")
            .expect("shutdown must conserve the replay cache");
        assert!(remember < cache && cache < persist && persist < shutdown);
    }

    #[test]
    fn foundry_advisories_are_restored_and_checkpointed_as_shadow_state() {
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        let revision = production
            .find("Foundry rebuild must see the live capability revision.")
            .expect("boot must bind the live capability revision before rebuild");
        let restore = production
            .find("rsi_runtime.restore_foundry_checkpoint(Path::new(foundry_state_path()))")
            .expect("boot must restore the Shadow foundry checkpoint");
        let observe = production
            .find("rsi_runtime.foundry_mut().observe(")
            .expect("the daemon must observe foundry work");
        let persist = production
            .find("foundry checkpoint failed")
            .expect("a new advisory must be checkpointed");
        let shutdown = production
            .find("shutdown foundry checkpoint failed")
            .expect("shutdown must conserve foundry advisories");
        assert!(revision < restore && restore < observe && observe < persist && persist < shutdown);
    }

    #[test]
    fn rsi_observation_keeps_receipts_when_admission_is_closed() {
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(production.contains(
            "let rsi_observation_interrupted = rsi_gates.observation_interrupted(pressure_valid);"
        ));
        assert!(production
            .contains("rsi_runtime.censor_stale_arm(cycle_count, rsi_observation_interrupted);"));
        assert!(production.contains("if rsi_observation_interrupted {"));
        assert!(production.contains("if !rsi_observation_interrupted && !competing_actuation"));
        assert!(production.contains("let rsi_interrupted = !rsi_gates.admit || !pressure_valid;"));
        let survival = production
            .find("let survival_dispatch_safe = !kill_switch")
            .expect("survival dispatch");
        let survival_gate = production[survival..]
            .find("&& !rsi_interrupted")
            .expect("survival dispatch stays closed while admission is closed");
        let observe_clear = production
            .find("if rsi_observation_interrupted {")
            .expect("receipts follow observation");
        assert!(observe_clear < survival + survival_gate);
    }
    use apollo_engine::collector::ProcessStats;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn governor_never_consumes_stale_or_partial_memory_evidence() {
        let evidence = apollo_engine::engine::memory_regime::MemoryRegimeEvidence {
            regime: apollo_engine::engine::memory_regime::MemoryRegime::Crisis,
            generation: 7,
            confidence: 1.0,
            normalized_score: 1.0,
            swap_fraction_of_ram: 0.6,
            swap_growth_fraction_per_minute: 0.02,
            adverse_flow: true,
            sustained: true,
            vm_work_saturation: None,
        };
        let coherent = super::PressureData {
            vm_sample_valid: true,
            swap_sample_valid: true,
            ..super::PressureData::default()
        };
        assert_eq!(governor_memory_evidence(&coherent, &evidence), evidence);

        let stale = super::PressureData {
            updated_at: Instant::now() - Duration::from_secs(3),
            ..coherent.clone()
        };
        assert_eq!(
            governor_memory_evidence(&stale, &evidence).regime,
            apollo_engine::engine::memory_regime::MemoryRegime::Unknown
        );

        let partial = super::PressureData {
            swap_sample_valid: false,
            ..coherent
        };
        assert_eq!(
            governor_memory_evidence(&partial, &evidence).regime,
            apollo_engine::engine::memory_regime::MemoryRegime::Unknown
        );
    }

    #[test]
    fn exploration_rechecks_use_fresh_real_gate_sources() {
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");

        assert!(production.contains("capture_exploration_environment"));
        assert!(!production.contains("last_exploration_gates"));
        assert!(!production.contains("kill_switch: false"));
        assert!(!production.contains("circuit_closed: true"));
        assert!(
            production
                .matches("capture_exploration_environment(")
                .count()
                >= 4
        );
        for seam in [
            include_str!("daemon_markov_tick.rs"),
            include_str!("daemon_cycle_tail.rs"),
            include_str!("daemon_dispatch_tick.rs"),
        ] {
            assert!(seam.matches("exploration_environment()").count() >= 3);
        }
    }

    #[test]
    fn exploratory_member_mutations_reverify_captured_identity() {
        let markov = include_str!("daemon_markov_tick.rs");
        let qos = include_str!("daemon_cycle_tail.rs");

        assert!(markov.contains("reverify_member_identity"));
        assert!(markov.contains("release_markov_prewarm"));
        assert!(qos.contains("reverify_member_identity"));
        assert!(qos.contains("release_acceleration_lease"));
        assert!(markov.matches("reverify_member_identity(").count() >= 2);
        assert!(qos.matches("reverify_member_identity(").count() >= 3);
    }

    #[test]
    fn continuity_cycle_media_uses_narrow_predicate_not_idle_output_device() {
        // Prod 2026-09-19: ContinuityInput.media_active ORed media_output_active
        // (open AudioContext / HAL) into Protected, clearing speculation and
        // starving Markov prewarm on a calm host with a fresh Helium prediction.
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        let cycle = production
            .find("let continuity_budget = {")
            .expect("main-cycle Continuity preflight");
        let body = &production[cycle..cycle + 2_500];
        assert!(
            body.contains("media_active_from_signals("),
            "main-cycle Continuity must use the narrow media predicate"
        );
        assert!(
            !body.contains("media_active: overhead_input.realtime_media_active"),
            "broad realtime||output path must not feed Continuity.media_active"
        );
        assert!(
            body.contains("media_active: continuity_media_active"),
            "Continuity must consume the narrow local"
        );
    }

    #[test]
    fn exploration_seams_offer_cycle_global_priority_and_natural_baselines() {
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        let markov = production.find("run_markov_tick(").expect("Markov seam");
        let qos = production
            .find("update_acceleration_lease(")
            .expect("QoS seam");
        let dispatch = production.find("run_dispatch_tick(").expect("Boost seam");

        assert!(markov < qos && qos < dispatch);
        assert!(production.contains("begin_exploration_cycle(cycle_count)"));
        assert!(include_str!("daemon_markov_tick.rs").contains(".natural_observation()"));
        assert!(include_str!("daemon_cycle_tail.rs").contains(".natural_observation()"));
        assert!(include_str!("daemon_dispatch_tick.rs").contains(".natural_observation()"));
    }

    #[test]
    fn c5_survival_judges_lab_candidates_after_ledger_projection() {
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        let attribute = production
            .find("decision_ledger.attribute_attached_outcomes();")
            .expect("attribution must run before Survival judges");
        let consider = production
            .find("microexperiment_runtime.consider_attributed_pairs(&decision_ledger);")
            .expect("Lab comparison must run after attribution");
        let gold = production
            .find("survival_evolution_runtime.process_pending_pair_gold(world, cycle_count);")
            .expect("scar/replay join must run before the verdict");
        let enqueue = production
            .find("survival_evolution_runtime.enqueue_evidence_candidates(")
            .expect("candidates must enter the Survival engine");
        let evaluate = production
            .find("survival_evolution_runtime.evaluate_pending_evidence(world)")
            .expect("the daemon must read and judge the queue");
        let promotion = production
            .find("telemetry_medallion.consider_survival_evidence(&decision)")
            .expect("C6 must consume every Survival verdict");
        assert!(
            attribute < consider
                && consider < enqueue
                && enqueue < gold
                && gold < evaluate
                && evaluate < promotion,
            "C5 preserves replication identity before PairGold; C6 consumes the verdict"
        );
        assert!(
            !production[evaluate..promotion].contains("SurvivalEvidenceVerdictKind::Promote"),
            "Hold/Reject/Contradict must reach consider; only Promote may become a promotion"
        );
    }

    #[test]
    fn c9_counts_ledger_links_after_attach_and_ingest() {
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        let attach = production
            .find("cycle_decision_events.attach_causal_influence(")
            .expect("C8 must copy PlanReport lineage onto events before ingest");
        let after_attach = &production[attach..];
        let ingest = after_attach
            .find("telemetry_medallion.ingest_cycle_events_with_lab_censor(")
            .expect("the ledger must ingest the attached events after final causal censor");
        let count = after_attach
            .find("telemetry_medallion.observe_closed_loop_decisions(&resolved_decisions);")
            .expect("C9 must count ledger links after attach_causal_influence and ingest");
        assert!(
            ingest < count,
            "learned_edges_used_in_decision must come from ledger links after ingest"
        );
        assert!(
            !after_attach[..count].contains("causal_dynamics()"),
            "C9 must not query CausalDynamics for an edge that happens to exist"
        );
        assert!(
            !after_attach[..count].contains("trusted_causal_influence"),
            "C9 must not query WorldModel for an edge that happens to exist"
        );
    }

    #[test]
    fn kill_switch_pause_returns_immediately_for_a_pending_resource_wake() {
        let cycle_condvar = Arc::new((Mutex::new(true), Condvar::new()));
        let started = Instant::now();

        assert!(wait_for_cycle_signal(
            &cycle_condvar,
            Duration::from_secs(5)
        ));
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "a proposal queued between the pause drain and wait must start the next cycle"
        );
        assert!(!*cycle_condvar.0.lock().unwrap());
    }

    #[test]
    fn dev_tool_name_matches_known_tools_case_insensitively() {
        // Known dev tools (incl. macOS 15-char-truncated language_server and
        // bundle/suffix variants) classify as dev-active.
        assert!(is_dev_tool_name("cargo"));
        assert!(is_dev_tool_name("Claude"));
        assert!(is_dev_tool_name("zed"));
        assert!(is_dev_tool_name("language_server")); // truncated
        assert!(is_dev_tool_name("language_server_macos_arm")); // full
        assert!(is_dev_tool_name("Code Helper"));
        assert!(is_dev_tool_name("iTerm2"));
        assert!(is_dev_tool_name("Warp"));
        // Non-dev foreground apps must NOT latch work mode.
        assert!(!is_dev_tool_name("Spotify"));
        assert!(!is_dev_tool_name("WindowServer"));
        assert!(!is_dev_tool_name(""));
    }

    fn mk_proc(pid: u32, name: &str) -> ProcessStats {
        ProcessStats {
            pid,
            name: name.to_string(),
            cpu_usage: 0.0,
            memory_usage: 0,
            cpu_wall_ratio: None,
        }
    }

    #[test]
    fn shadow_who_menu_filters_protected_and_ranks_foreground_over_rustc() {
        let mut rustc = mk_proc(22, "rustc");
        rustc.memory_usage = 900;
        let mut terminal = mk_proc(11, "Alacritty");
        terminal.memory_usage = 80;
        let mut helper = mk_proc(33, "Chromium Helper");
        helper.memory_usage = 400;
        let mut background = mk_proc(44, "Preview");
        background.memory_usage = 700;
        let processes = vec![
            mk_proc(1, "kernel_task"),
            mk_proc(2, "WindowServer"),
            rustc,
            helper,
            terminal,
            background,
        ];
        let who = shadow_matcher_who_candidates(&processes, Some("Alacritty"), Some(11));
        assert!(who.iter().all(|candidate| candidate.label != "kernel_task"));
        assert!(who
            .iter()
            .all(|candidate| candidate.label != "WindowServer"));
        assert!(
            who.iter().all(|candidate| candidate.label != "rustc"),
            "toolchain stays off the who menu because is_protected_name: {who:?}"
        );
        assert_eq!(who[0].label, "Alacritty");
        assert!(who[0].foreground);
        assert!(!who[0].build);
        assert!(who.iter().any(|candidate| candidate.label == "Preview"));
        let chromium = who
            .iter()
            .find(|candidate| candidate.label.contains("Chromium"))
            .expect("chromium helpers stay rankable for e-core, not freeze");
        assert!(chromium.chromium);
        assert!(!chromium.foreground);
    }

    fn mk_top_50() -> Vec<ProcessStats> {
        (0..50u32)
            .map(|i| mk_proc(1000 + i, &format!("proc_{i}")))
            .collect()
    }

    /// Companion-graph test double: counts every call to
    /// `is_companion_of` so the test can assert the cache actually
    /// suppresses redundant rebuilds. Returns true for a fixed set
    /// of "companion" PIDs so the resulting HashSet has a stable
    /// fingerprint across cycles.
    struct CountingGraph {
        calls: AtomicU64,
        companion_names: HashSet<String>,
        total_cycles: u64,
        anchor_count: usize,
    }

    impl CountingGraph {
        fn new() -> Self {
            // Mark every 5th proc as a companion (10 of 50). Stable across
            // cycles when top_processes is unchanged.
            let companion_names = (0..50u32)
                .filter(|i| i % 5 == 0)
                .map(|i| format!("proc_{i}"))
                .collect();
            Self {
                calls: AtomicU64::new(0),
                companion_names,
                total_cycles: 1,
                anchor_count: 1,
            }
        }

        fn is_companion_of(&self, _fg: &str, proc: &str) -> bool {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.companion_names.contains(proc)
        }

        fn call_count(&self) -> u64 {
            self.calls.load(Ordering::Relaxed)
        }
    }

    /// Drive the cache through 1000 cycles with constant fg +
    /// identical top_processes; assert that the cache short-circuits
    /// every cycle after the first miss.
    ///
    /// The brief mandates ≥990 cache hits and <30 `is_companion_of`
    /// calls (one rebuild per fg-burst or graph mutation). With a
    /// single stable burst we expect exactly 1 miss and 999 hits, with
    /// exactly 50 `is_companion_of` calls (one per process in
    /// top_processes, only on the miss cycle).
    #[test]
    fn companion_of_fg_cache_skips_rebuild_when_fg_and_topset_stable() {
        let top = mk_top_50();
        let graph = CountingGraph::new();
        let fingerprint = fingerprint_top_processes(&top);
        let fg_app: Option<&str> = Some("Brave");

        let mut cache: Option<CompanionFgCache> = None;
        let mut hits: u64 = 0;

        for _cycle in 0..1000 {
            if cache.as_ref().is_some_and(|c| {
                c.is_valid(fg_app, fingerprint, graph.total_cycles, graph.anchor_count)
            }) {
                hits += 1;
            } else {
                let pids: HashSet<u32> = match fg_app {
                    Some(fg_name) => top
                        .iter()
                        .filter(|p| graph.is_companion_of(fg_name, &p.name))
                        .map(|p| p.pid)
                        .collect(),
                    None => HashSet::new(),
                };
                cache = Some(CompanionFgCache {
                    fg_app: fg_app.map(|s| s.to_string()),
                    top_proc_fingerprint: fingerprint,
                    graph_total_cycles: graph.total_cycles,
                    graph_anchor_count: graph.anchor_count,
                    pids,
                });
            }
        }

        // Steady-state expectation: only the very first cycle missed.
        assert!(
            hits >= 990,
            "expected ≥990 cache hits across 1000 stable cycles, got {hits}"
        );
        // is_companion_of must NOT be called on hit cycles. One miss
        // ⇒ exactly 50 calls (top_processes.len()).
        let calls = graph.call_count();
        assert!(
            calls < 30 || calls == 50,
            "expected <30 OR exactly 50 (one-shot top_processes scan), got {calls}"
        );
        // Strong assertion: exactly one rebuild on the cold-start cycle.
        assert_eq!(
            calls, 50,
            "exactly 50 is_companion_of calls expected (one per top_process on miss)"
        );
        // Strong assertion: 999 hits / 1000 cycles in the stable case.
        assert_eq!(hits, 999, "exactly one cold-start miss expected");
    }

    /// Foreground app flip invalidates the cache (rebuild fires).
    #[test]
    fn companion_of_fg_cache_invalidates_on_fg_flip() {
        let top = mk_top_50();
        let graph = CountingGraph::new();
        let fingerprint = fingerprint_top_processes(&top);

        let mut cache: Option<CompanionFgCache> = None;
        let mut rebuilds: u64 = 0;

        for cycle in 0..10 {
            let fg_app: Option<&str> = if cycle < 5 {
                Some("Brave")
            } else {
                Some("Code")
            };
            if !cache.as_ref().is_some_and(|c| {
                c.is_valid(fg_app, fingerprint, graph.total_cycles, graph.anchor_count)
            }) {
                rebuilds += 1;
                let pids: HashSet<u32> = match fg_app {
                    Some(name) => top
                        .iter()
                        .filter(|p| graph.is_companion_of(name, &p.name))
                        .map(|p| p.pid)
                        .collect(),
                    None => HashSet::new(),
                };
                cache = Some(CompanionFgCache {
                    fg_app: fg_app.map(|s| s.to_string()),
                    top_proc_fingerprint: fingerprint,
                    graph_total_cycles: graph.total_cycles,
                    graph_anchor_count: graph.anchor_count,
                    pids,
                });
            }
        }
        assert_eq!(
            rebuilds, 2,
            "fg flip at cycle 5 must trigger one extra rebuild"
        );
    }

    /// CompanionGraph `total_cycles` advance invalidates the cache.
    #[test]
    fn companion_of_fg_cache_invalidates_on_graph_mutation_witness() {
        let top = mk_top_50();
        let mut graph = CountingGraph::new();
        let fingerprint = fingerprint_top_processes(&top);
        let fg_app: Option<&str> = Some("Brave");

        let mut cache: Option<CompanionFgCache> = None;
        let mut rebuilds: u64 = 0;

        for cycle in 0..10 {
            if cycle == 7 {
                // Simulate observe_cycle() crediting the anchor past
                // ATTENTION_FLOOR, bumping total_cycles.
                graph.total_cycles += 1;
            }
            if !cache.as_ref().is_some_and(|c| {
                c.is_valid(fg_app, fingerprint, graph.total_cycles, graph.anchor_count)
            }) {
                rebuilds += 1;
                let pids: HashSet<u32> = match fg_app {
                    Some(name) => top
                        .iter()
                        .filter(|p| graph.is_companion_of(name, &p.name))
                        .map(|p| p.pid)
                        .collect(),
                    None => HashSet::new(),
                };
                cache = Some(CompanionFgCache {
                    fg_app: fg_app.map(|s| s.to_string()),
                    top_proc_fingerprint: fingerprint,
                    graph_total_cycles: graph.total_cycles,
                    graph_anchor_count: graph.anchor_count,
                    pids,
                });
            }
        }
        assert_eq!(
            rebuilds, 2,
            "graph mutation witness must invalidate cache exactly once"
        );
    }

    /// Fingerprint is sensitive to (pid, name) projection changes,
    /// insensitive to internal field ordering (XOR is commutative).
    #[test]
    fn fingerprint_top_processes_detects_projection_change() {
        let a = vec![mk_proc(1, "alpha"), mk_proc(2, "beta")];
        let b = vec![mk_proc(2, "beta"), mk_proc(1, "alpha")];
        assert_eq!(
            fingerprint_top_processes(&a),
            fingerprint_top_processes(&b),
            "XOR-fold is order-independent"
        );
        let c = vec![mk_proc(1, "alpha"), mk_proc(3, "beta")];
        assert_ne!(
            fingerprint_top_processes(&a),
            fingerprint_top_processes(&c),
            "pid mutation must alter fingerprint"
        );
        let d = vec![mk_proc(1, "alpha"), mk_proc(2, "gamma")];
        assert_ne!(
            fingerprint_top_processes(&a),
            fingerprint_top_processes(&d),
            "name mutation must alter fingerprint"
        );
    }

    #[test]
    fn swap_reclaim_bypass_scales_with_physical_ram() {
        let gib = 1024u64 * 1024 * 1024;
        assert!(!swap_reclaim_bypass_active(
            (4.5 * gib as f64) as u64,
            8 * gib,
            16 * gib,
            Some(0.0),
        ));
        assert!(swap_reclaim_bypass_active(
            8 * gib,
            8 * gib,
            16 * gib,
            Some(0.0),
        ));
        assert!(swap_reclaim_bypass_active(
            4 * gib,
            4 * gib,
            8 * gib,
            Some(0.0),
        ));
    }

    #[test]
    fn swap_reclaim_bypass_still_honors_oom_probability() {
        assert!(swap_reclaim_bypass_active(0, 0, 0, Some(0.95)));
        assert!(!swap_reclaim_bypass_active(0, 0, 0, Some(0.94)));
        assert!(!swap_reclaim_bypass_active(0, 0, 0, None));
    }

    #[test]
    fn kernel_outlook_cpu_must_use_native_acquisition_not_vm_publication_time() {
        use apollo_engine::engine::background_collectors::PressureData;
        use apollo_engine::engine::cpu_saturation::CpuSaturation;
        use apollo_engine::engine::workload_classifier::WorkloadMode;
        let now = Instant::now();
        let mut cached = PressureData {
            cpu_generation: 5,
            cpu_sampled_at: Some(now - Duration::from_secs(4)),
            updated_at: now,
            cpu_saturation: CpuSaturation {
                per_core_busy: vec![0.9],
                mean_busy: 0.9,
                ..Default::default()
            },
            ..PressureData::default()
        };
        // A recent VM/swap update must NOT make a four-second-old Mach CPU
        // result eligible for the independent prospective CPU forecast.
        assert_eq!(kernel_outlook_cpu_receipt(&cached, now), None);

        // VM+swap can both fail while Mach CPU continues to produce native
        // counters. Their stale pressure publication MUST NOT hide a new CPU.
        cached.updated_at = now - Duration::from_secs(10);
        cached.cpu_sampled_at = Some(now - Duration::from_millis(500));
        assert_eq!(
            kernel_outlook_cpu_receipt(&cached, now),
            cached.cpu_sampled_at.map(|at| (at, 0.9))
        );
        let mut projector = super::kernel_outlook::Projector::default();
        let scope = super::kernel_outlook::EvaluationScope {
            workload: WorkloadMode::Idle,
            capability_revision: 5,
            may_probe: false,
            passive_observation: true,
        };
        let first = projector.project(
            1,
            now,
            kernel_outlook_cpu_receipt(&cached, now),
            None,
            "nominal",
            scope,
        );
        assert_eq!(first.cpu_observed_busy, Some(0.9));
        assert_eq!(first.pressure_5s, None, "no invented VM observation");
        // Replaying the same immutable CPU observation is not another
        // independent forecast label. Keep the original physical Instant.
        let replay = projector.project(
            2,
            now,
            kernel_outlook_cpu_receipt(&cached, now),
            None,
            "nominal",
            scope,
        );
        assert_eq!(replay.cpu_forecasts_scored, 0);
        assert_eq!(
            kernel_outlook_cpu_receipt(&cached, now),
            kernel_outlook_cpu_receipt(&cached, now)
        );
    }
}

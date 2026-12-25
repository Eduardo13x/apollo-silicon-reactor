//! # Learning Tick
//!
//! Per-cycle learning pipeline work extracted from the daemon main loop.
//!
//! ## What this module does
//!
//! Every cycle, after actions are executed, the daemon needs to feed outcome
//! information back into the learning subsystems:
//!
//! 1. **Outcome tracking** — record throttles, observe pressure drift, tick resolved outcomes
//! 2. **Causal graph** — record throttle/freeze actions and evaluate pending cause-effect pairs
//! 3. **Bayesian weight sync** — propagate resolved pattern weights to LearnedPolicy
//! 4. **Restore quality monitoring** — track post-restore effectiveness
//! 5. **LearningPipeline fan-out** — push resolved observations to all three learners
//! 6. **Lifelong zone learning** — feed effectiveness signal to SignalIntelligence zones
//! 7. **Evidence separation** — historical outcomes and power observations are not RL credit
//! 8. **Offline evaluation** — unmeasured benchmark scores cannot train live policy
//! 9. **Prediction** — prospective evaluation belongs to the daemon receipt boundary
//! 10. **Periodic persist** — flush pipeline, persist signal/state/skills, causal edge learning.
//!     Continuity sets the cadence. The staleness ceiling still commits while
//!     persistence is withheld, and that commit carries the lab snapshot taken
//!     at admission.

use apollo_engine::collector::SystemCollector;
use apollo_engine::collector::SystemSnapshot;
use apollo_engine::engine::blocked_action_journal::emit_audit_async;
use apollo_engine::engine::cognitive_runtime::CognitiveRuntime;
use apollo_engine::engine::daemon_helpers::{hop_groups_path, signal_intelligence_path};
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decision_ledger::DecisionLedger;
use apollo_engine::engine::effectiveness_tracker::EffectivenessTracker;
use apollo_engine::engine::execute_actions::ExecuteOutcomes;
use apollo_engine::engine::exploration_scheduler::ExplorationScheduler;
use apollo_engine::engine::iokit_sensors::HardwareSnapshot;
use apollo_engine::engine::learned_state::{
    LearnableParams, LearnedState, LearnedStateSupplement, RestoreQualityMonitor,
};
use apollo_engine::engine::learning_pipeline::{ActionKind, LearningObservation, LearningPipeline};
use apollo_engine::engine::local_consolidation::LocalConsolidator;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::maintenance_state::MaintenanceState;
use apollo_engine::engine::meta_cognition::MetaCognition;
use apollo_engine::engine::microexperiment_lab::MicroexperimentLabPersisted;
use apollo_engine::engine::nars_belief::{ArousalState, Salience};
use apollo_engine::engine::nested_learner::NestedLearner;
use apollo_engine::engine::optimization_skills::{InducedTrialObservation, InducedTrialResolution};
use apollo_engine::engine::pipeline::learning_context::LearningContext;
use apollo_engine::engine::policy_store::{delete_file_best_effort, pending_trial_path};
use apollo_engine::engine::signal_intelligence::SignalDigest;
use apollo_engine::engine::staleness_ceiling::StalenessCeiling;
use apollo_engine::engine::system_log_ingester::{SystemEvent, SystemLogIngester};
use apollo_engine::engine::telemetry_medallion::TelemetryMedallion;
use apollo_engine::engine::types::RootAction;
use apollo_engine::engine::workload_classifier::WorkloadMode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutcomeAction {
    pub action_type: ActionKind,
    pub pid: u32,
    pub name: Option<String>,
}

impl OutcomeAction {
    fn process_name_from_snapshot(&self, snapshot: &SystemSnapshot) -> Option<String> {
        self.name
            .clone()
            .or_else(|| {
                snapshot
                    .top_processes
                    .iter()
                    .find(|p| p.pid == self.pid)
                    .map(|p| p.name.clone())
            })
            .or_else(|| apollo_engine::engine::process_identity::proc_name_for_pid(self.pid))
    }
}

fn outcome_action_from_root_action(action: &RootAction) -> Option<OutcomeAction> {
    match action {
        RootAction::ThrottleProcess { pid, name, .. } => Some(OutcomeAction {
            action_type: ActionKind::Throttle,
            pid: *pid,
            name: Some(name.clone()),
        }),
        RootAction::FreezeProcess { pid, name, .. } => Some(OutcomeAction {
            action_type: ActionKind::Freeze,
            pid: *pid,
            name: Some(name.clone()),
        }),
        RootAction::SetMemorystatus { pid, .. } => Some(OutcomeAction {
            action_type: ActionKind::Memorystatus,
            pid: *pid,
            name: None,
        }),
        RootAction::BoostProcess { pid, name, .. } => Some(OutcomeAction {
            action_type: ActionKind::Boost,
            pid: *pid,
            name: Some(name.clone()),
        }),
        _ => None,
    }
    // A cargo test binary is not a workload. Two of them were sitting in
    // production experience memory; see `is_ephemeral_build_artifact`.
    .filter(|outcome| {
        outcome.name.as_deref().is_none_or(|name| {
            !apollo_engine::engine::outcome_tracker::is_ephemeral_build_artifact(name)
        })
    })
}

#[cfg(test)]
pub(crate) fn outcome_actions_from_root_actions(actions: &[RootAction]) -> Vec<OutcomeAction> {
    actions
        .iter()
        .filter_map(outcome_action_from_root_action)
        .collect()
}

pub(crate) fn outcome_actions_from_applied_traces(
    exec_outcomes: &ExecuteOutcomes,
) -> Vec<OutcomeAction> {
    exec_outcomes
        .audit_traces
        .iter()
        .filter(|trace| trace.applied)
        .filter_map(|trace| outcome_action_from_root_action(&trace.intended_action))
        .collect()
}

pub(crate) fn outcome_action_names_from_applied_traces(
    exec_outcomes: &ExecuteOutcomes,
) -> Vec<String> {
    exec_outcomes
        .audit_traces
        .iter()
        .filter(|trace| trace.applied)
        .filter_map(|trace| {
            apollo_engine::engine::action_accumulator::outcome_name(&trace.intended_action)
        })
        .collect()
}

/// Run all per-cycle learning pipeline work.
///
/// See module-level documentation for the list of operations performed.
///
/// # Parameters
///
/// - `snapshot` — current system snapshot (pressure, processes, memory stats)
/// - `cycle_hw_snap` — hardware snapshot for this cycle (CPU/package watts)
/// - `exec_outcomes` — execution outcomes from this cycle's action dispatch
/// - pressure-reduction actions are derived from applied audit traces
/// - `signal_digest` — current signal digest (pressure_smooth, mpc_recommendation, …)
/// - `workload_mode` — current workload mode (idle, build, browser, …)
/// - `cycle_count` — monotonically increasing cycle counter
/// - `state` — shared daemon state (policy + frozen_state are accessed)
/// - `collector` — system collector used to resolve PID → process name
/// - `lctx` — all 9 learning subsystems
/// - `learning_pipeline` — fans out resolved observations to three learners
/// - `effectiveness_tracker` — tracks specialist effectiveness
/// - `restore_monitor` — tracks post-restore quality
/// - `last_restore_quality` — updated when restore monitor produces a verdict
/// - `prev_package_watts` — previous cycle's package watts (Cable D, updated by this call)
/// - `pending_trial_skill` — trial waiting for a Gold throttle of its own targets
/// - `prev_workload_mode` — previous cycle's workload mode (updated by this call for next cycle)
/// - `arousal_state` — global EMA arousal tracker; updated here, used to adjust recalibration threshold
/// - `ls_path` — filesystem path for unified learned state
/// - `persist_generations` — generation counter passed to `LearnedState::persist_improved`
/// - `skills_path` — filesystem path for optimization skills
/// - `nested_learner` — L0/L1/L2 hierarchy coordinator (context flow gating)
#[allow(clippy::too_many_arguments)]
pub fn run_learning_tick<'a>(
    snapshot: &SystemSnapshot,
    cycle_hw_snap: &Option<HardwareSnapshot>,
    exec_outcomes: &ExecuteOutcomes,
    signal_digest: &SignalDigest,
    workload_mode: WorkloadMode,
    cycle_count: u64,
    state: &SharedState,
    collector: &SystemCollector,
    lctx: &mut LearningContext<'a>,
    learning_pipeline: &mut LearningPipeline,
    telemetry_medallion: &mut TelemetryMedallion,
    decision_ledger: &DecisionLedger,
    cognitive_runtime: &CognitiveRuntime,
    effectiveness_tracker: &mut EffectivenessTracker,
    restore_monitor: &mut RestoreQualityMonitor,
    last_restore_quality: &mut Option<f64>,
    prev_package_watts: &mut Option<f64>,
    prev_workload_mode: &mut WorkloadMode,
    arousal_state: &mut ArousalState,
    pending_trial_skill: &mut Option<(String, f64)>,
    pending_trial_since: &mut Option<std::time::Instant>,
    is_root: bool,
    log_ingester: &mut SystemLogIngester,
    learnable_params: &mut LearnableParams,
    ls_path: &str,
    persist_generations: &mut u32,
    skills_path: &str,
    nested_learner: &mut NestedLearner,
    in_sleep: bool,
    persistence_allowed: bool,
    native_wake_epoch: Option<u64>,
    checkpoint_schedule: &mut WakeCheckpointSchedule,
    // ODE swap saturation urgency [0,1] for T_sat penalty (Cable E).
    _ode_t_sat_urgency: f64,
    maintenance_state: &MaintenanceState,
    meta_cognition: &MetaCognition,
    adaptive_intelligence: &apollo_engine::engine::adaptive_intelligence::AdaptiveIntelligence,
    local_consolidator: &LocalConsolidator,
    exploration_scheduler: &ExplorationScheduler,
    microexperiment_runtime: &crate::microexperiment_tick::MicroexperimentRuntime,
    perceptual_store: &apollo_engine::engine::perceptual::PerceptualObservationStore,
    companion_graph: &apollo_engine::engine::companion_graph::CompanionGraph,
    unfreeze_decay: &apollo_engine::engine::unfreeze_decay::UnfreezeDecayModel,
    reflex_matcher: &apollo_engine::engine::reflex_matcher::ReflexMatcher,
    process_baselines: &apollo_engine::engine::process_baseline::ProcessBaselineMap,
    saga_authority: Option<&crate::daemon_durable_unfreeze::SagaAuthority>,
) {
    let saga_configured = saga_authority.is_some();
    if saga_configured {
        if let (Some((_, key)), Some(directory)) = (
            saga_authority,
            std::env::var_os("APOLLO_SAGA_JOURNAL_DIR")
                .map(std::path::PathBuf::from)
                .filter(|path| path.is_absolute()),
        ) {
            let persist_started = std::time::Instant::now();
            if let Err(error) = apollo_engine::engine::decision_ledger::persist_saga_ledger(
                &directory,
                decision_ledger,
                key,
            ) {
                tracing::error!(%error, "saga decision ledger APCB persist failed");
            }
            apollo_engine::engine::lse_counters::LSE_COUNTERS.record_stage(
                apollo_engine::engine::lse_counters::CycleStage::LearnSagaPersist,
                persist_started
                    .elapsed()
                    .as_nanos()
                    .min(u128::from(u64::MAX)) as u64,
            );
        }
    }
    // Live context and universal actuator evidence are observed by the daemon
    // before this function so cognitive learning pauses cannot create holes in
    // the machine timeline. This reference remains the persistence owner.
    let pressure_actions_for_outcome = outcome_actions_from_applied_traces(exec_outcomes);

    // ── Arousal EMA: update every cycle from current pressure + swap ─────────
    // p_oom_est ∈ [0,1]: proxy for OOM risk derived from pressure above 0.70.
    // [Yerkes & Dodson 1908] arousal modulates learning rate.
    {
        let mem_pressure = snapshot.pressure.memory_pressure;
        let swap_gb = snapshot.pressure.swap_used_bytes as f64 / 1_073_741_824.0;
        let p_oom_est = ((mem_pressure - 0.70) / 0.30).clamp(0.0, 1.0);
        let cycle_salience = Salience::compute(mem_pressure, 0.0, p_oom_est, swap_gb);
        arousal_state.update(cycle_salience);
    }

    // ── NestedLearner L0: per-cycle signal quality tick ─────────────────────
    // [Google Nested Learning 2025] L0 updates every cycle; gates L1 updates.
    // Signal quality = fluidity_score × (1 - transformer_anomaly × 0.5).
    // High fluidity + low anomaly → signal is trustworthy → L1 gate opens.
    {
        let signal_quality = (signal_digest.fluidity_score as f64)
            * (1.0 - (signal_digest.transformer_anomaly * 0.5).clamp(0.0, 1.0));
        nested_learner.tick_l0(signal_quality);
    }

    // F4a: record fluidity/stall at action time and at outcome close.
    // Observational only — `effective` stays pressure-drop.
    {
        let stall_fraction = state.metrics.lock_recover().metrics.stall_fraction;
        lctx.outcome_tracker
            .observe_perceptual(signal_digest.fluidity_score as f64, stall_fraction);
    }

    // ── Outcome tracking: record pressure-reduction actions ──────────────────
    if exec_outcomes.throttles_applied > 0
        || exec_outcomes.freezes_applied > 0
        || exec_outcomes.paging_hints_applied > 0
    {
        let cpu_watts = cycle_hw_snap
            .as_ref()
            .and_then(|h| h.power.cpu_watts)
            .unwrap_or(0.0) as f64;
        let total_cpu_pct: f64 = snapshot
            .top_processes
            .iter()
            .map(|p| p.cpu_usage as f64)
            .sum::<f64>()
            .max(0.01);
        let mem_pressure_now = snapshot.pressure.memory_pressure;
        let swap_gb_now = snapshot.pressure.swap_used_bytes as f64 / 1_073_741_824.0;
        // (2026-05-16): inhibit recording new actions for outcome tracking during
        // the 30s post-purge window to avoid "success poisoning".
        if !maintenance_state.is_purge_recent(30) {
            for action in &pressure_actions_for_outcome {
                let Some(name) = action.process_name_from_snapshot(snapshot) else {
                    tracing::debug!(
                        pid = action.pid,
                        "outcome learning skipped: no stable process identity"
                    );
                    continue;
                };
                let proc_watts = snapshot
                    .top_processes
                    .iter()
                    .find(|p| p.pid == action.pid || p.name == name)
                    .map(|p| (p.cpu_usage as f64 / total_cpu_pct) * cpu_watts)
                    .unwrap_or(0.0);
                // Capture swap context for affective salience weighting.
                // High swap at throttle time → high arousal → stronger NARS belief.
                lctx.outcome_tracker.record_action_with_context(
                    &name,
                    mem_pressure_now,
                    proc_watts,
                    swap_gb_now,
                    action.action_type,
                    workload_mode.code(),
                );
            }
        }
    }

    // ── Causal graph (Pearl 2009 + Granger 1969) ──────────────────────────────
    // Record throttle/freeze actions for causal evaluation with resource snapshots
    // for mechanism attribution. Multi-horizon eval: 3 cycles (fast) + 15 cycles (slow).
    //
    // 2026-05-16: Predictor Poisoning Mitigation (Fase 2).
    // Inhibit causal learning for 30s after any purge to prevent the AI from
    // attributing the purge-driven memory drop to recent optimization actions.
    if !maintenance_state.is_purge_recent(30) {
        use apollo_engine::engine::causal_graph::ResourceSnapshot;
        let pressure_now = snapshot.pressure.memory_pressure as f32;
        let swap_mb_now = snapshot.pressure.swap_used_bytes as f32 / 1_048_576.0;
        for action in pressure_actions_for_outcome
            .iter()
            .filter(|a| a.action_type == ActionKind::Throttle)
        {
            let Some(name) = action.process_name_from_snapshot(snapshot) else {
                continue;
            };
            // Build per-process resource snapshot for mechanism attribution.
            let res = snapshot
                .top_processes
                .iter()
                .find(|p| p.pid == action.pid || p.name == name)
                .map(|p| ResourceSnapshot {
                    rss_mb: p.memory_usage as f32 / 1_048_576.0,
                    cpu_pct: p.cpu_usage,
                    swap_mb: swap_mb_now, // system-level (no per-process swap on macOS)
                })
                .unwrap_or_default();
            lctx.causal_graph.record_action_with_resources(
                &format!("throttle:{name}"),
                pressure_now,
                cycle_count,
                res,
            );
        }
        // Record applied freeze actions from audit traces. This preserves the
        // verified action identity instead of relying on raw newly_frozen_pids.
        for action in pressure_actions_for_outcome
            .iter()
            .filter(|a| a.action_type == ActionKind::Freeze)
        {
            let Some(name) = action.process_name_from_snapshot(snapshot) else {
                continue;
            };
            let res = snapshot
                .top_processes
                .iter()
                .find(|p| p.pid == action.pid || p.name == name)
                .map(|p| ResourceSnapshot {
                    rss_mb: p.memory_usage as f32 / 1_048_576.0,
                    cpu_pct: p.cpu_usage,
                    swap_mb: swap_mb_now,
                })
                .or_else(|| {
                    collector
                        .system()
                        .process(sysinfo::Pid::from_u32(action.pid))
                        .map(|process| ResourceSnapshot {
                            rss_mb: process.memory() as f32 / 1_048_576.0,
                            cpu_pct: process.cpu_usage(),
                            swap_mb: swap_mb_now,
                        })
                })
                .unwrap_or_default();
            lctx.causal_graph.record_action_with_resources(
                &format!("freeze:{name}"),
                pressure_now,
                cycle_count,
                res,
            );
        }
        // Evaluate pending actions with current resource snapshot.
        // Both fast (3-cycle) and slow (15-cycle) horizons are evaluated.
        let current_res = ResourceSnapshot {
            rss_mb: snapshot
                .top_processes
                .iter()
                .map(|p| p.memory_usage as f32 / 1_048_576.0)
                .sum(),
            cpu_pct: snapshot.top_processes.iter().map(|p| p.cpu_usage).sum(),
            swap_mb: swap_mb_now,
        };
        // Drift-adjust avg_delta (2026-06-13): subtract the do-nothing
        // counterfactual so the causal edge magnitude is the NET effect
        // (Rubin), the same units MetaCognition's "actual" measures.
        // pressure_velocity_short = per-sample drift (fast 3-cycle horizon);
        // natural_drift (60-tick cumulative) scaled to the 15-cycle slow
        // horizon. f32 Copy locals taken before the &mut causal_graph call.
        let drift_fast = lctx.outcome_tracker.pressure_velocity_short() as f32;
        let drift_slow = (lctx.outcome_tracker.natural_drift() / 60.0 * 15.0) as f32;
        let eval_start = std::time::Instant::now();
        lctx.causal_graph.evaluate_with_resources(
            pressure_now,
            cycle_count,
            &current_res,
            drift_fast,
            drift_slow,
        );
        let compaction_duration_ms = eval_start.elapsed().as_secs_f64() * 1000.0;

        // Sample every 10 cycles to avoid log bloat. Always emit if
        // compaction_duration_ms exceeds the canary rollback threshold (10ms).
        if cycle_count.is_multiple_of(10) || compaction_duration_ms > 10.0 {
            use apollo_engine::engine::causal_graph::HOT_PATH_EDGE_CAP;
            let cap_utilization_ratio =
                lctx.causal_graph.edge_count() as f64 / HOT_PATH_EDGE_CAP as f64;
            tracing::debug!(
                target: "apollo.causal_graph",
                nodes_total = lctx.causal_graph.nodes_count(),
                edges_total = lctx.causal_graph.edge_count(),
                ephemeral_edges = lctx.causal_graph.ephemeral_edge_count(),
                cap_utilization_ratio,
                evictions_total = lctx.causal_graph.evictions_total(),
                compaction_duration_ms,
                oldest_event_age_cycles = lctx.causal_graph.oldest_pending_action_age_cycles(cycle_count),
                "causal_graph_metrics"
            );
        }
    }

    // ── Policy Decision Audit (Observability Phase 2) ────────────────────────
    // Emit traces for every intended action, including success/block outcome.
    // Asynchronous I/O via apollo-shadow-writer.
    //
    // I/O reduction (2026-05-08): skip silent SetSysctl rejections.
    // SetSysctl no-ops and read-failures use push_skip without a block_reason
    // and the same information already lands in journal.jsonl. Without this
    // filter, ~45% of audit traces in a typical hour are duplicate sysctl
    // noise — pushing the daemon's sustained write rate past macOS's
    // resource-coalition limit (~99 KB/s) and triggering disk-write
    // microstackshots / I/O QoS throttling system-wide.
    {
        use apollo_engine::engine::daemon_helpers::policy_audit_path;
        use apollo_engine::engine::types::RootAction;
        let audit_path = std::path::PathBuf::from(policy_audit_path());
        for trace in &exec_outcomes.audit_traces {
            let is_silent_sysctl_skip = !trace.applied
                && trace.block_reason.is_none()
                && matches!(trace.intended_action, RootAction::SetSysctl(_));
            if is_silent_sysctl_skip {
                continue;
            }
            let mut final_trace = trace.clone();
            final_trace.cycle = cycle_count;
            emit_audit_async(audit_path.clone(), &final_trace);
        }
    }

    // ── Throttle refusals feed back to the proposal layer ───────────────────
    // Without this the decision layer never learns that the executor refused,
    // and re-proposes the same throttle every cycle. Observed 2026-08-18:
    // 1537 throttle proposals over 18 days, zero applied, 1502 of them aimed
    // at just two processes.
    //
    // The window depends on how the refusal decays. A coalition hold follows
    // the user's focus and lifts on its own, so it is re-checked soon; a
    // protection-list or platform refusal only changes with a redeploy.
    // Nothing here is permanent — a refusal describes one moment, and a
    // permanent memory would outlive the policy that justified it.
    {
        use apollo_engine::engine::audit_types::BlockReason;
        use apollo_engine::engine::throttle_refusal::RefusalKind;
        use apollo_engine::engine::types::RootAction;
        let mut refused: Vec<(u32, RefusalKind)> = Vec::new();
        for trace in &exec_outcomes.audit_traces {
            if trace.applied {
                continue;
            }
            let RootAction::ThrottleProcess { pid, .. } = &trace.intended_action else {
                continue;
            };
            let kind = match trace.block_reason {
                Some(BlockReason::ActiveCoalition) | Some(BlockReason::CpuSaturated) => {
                    RefusalKind::Transient
                }
                Some(BlockReason::ProtectedProcess)
                | Some(BlockReason::MlProtected)
                | Some(BlockReason::ApplePlatform)
                | Some(BlockReason::CriticalBackground) => RefusalKind::Structural,
                // PidRecycled means the PID is gone or reused — remembering it
                // would silence whatever process inherits the number. Every
                // other reason is left out on purpose: an unrecognised refusal
                // should keep being retried, not silently suppressed.
                _ => continue,
            };
            refused.push((*pid, kind));
        }
        if !refused.is_empty() {
            let mut cooldown = state.throttle_refusal.lock_recover();
            for (pid, kind) in refused {
                cooldown.mark_refused(pid, kind);
            }
        }
    }

    // ── Causal graph: process co-occurrence at high pressure ─────────────────
    if snapshot.pressure.memory_pressure >= 0.60 {
        let active: Vec<String> = snapshot
            .top_processes
            .iter()
            .take(10)
            .map(|p| p.name.clone())
            .collect();
        lctx.outcome_tracker.record_co_occurrence(&active);
    }

    // ── Counterfactual: observe pressure drift ───────────────────────────────
    // If no throttles this cycle, the tracker learns the natural drift rate
    // (what happens without action).
    lctx.outcome_tracker.observe_cycle(
        snapshot.pressure.memory_pressure,
        !pressure_actions_for_outcome.is_empty(),
    );

    // ── Outcome tracker tick (urgency-aware, Phase 7) ────────────────────────
    // Urgency flush: when pressure > 0.80, resolve all pending immediately.
    // Normal: use adaptive params from LearnableParams (outcome_wait_secs,
    // outcome_effective_threshold) instead of hardcoded 30s / 0.01.
    {
        let wl_id = workload_mode.code();
        let workload_name = workload_mode.as_str();
        let batch = if snapshot.pressure.memory_pressure > 0.80 {
            lctx.outcome_tracker.urgency_flush_curated(
                snapshot.pressure.memory_pressure,
                |name, pre, post, action_type| {
                    learning_pipeline.curate_resolved(
                        name,
                        workload_name,
                        pre,
                        post,
                        cycle_count,
                        action_type,
                    )
                },
            )
        } else {
            lctx.outcome_tracker.tick_with_params_curated(
                snapshot.pressure.memory_pressure,
                learnable_params.outcome_wait_secs,
                learnable_params.outcome_effective_threshold,
                wl_id,
                |name, pre, post, action_type| {
                    learning_pipeline.curate_resolved(
                        name,
                        workload_name,
                        pre,
                        post,
                        cycle_count,
                        action_type,
                    )
                },
            )
        };
        // Pre-action watts are descriptive potential, not measured savings.
        // This batch has neither matched package power nor an energy horizon.
        // Cable 1: causal_effect() → correct PatternWeight using real causal signal.
        // For each effective throttle, check if the drop was truly caused by the
        // action (causal_effect > 0) or just natural drift. Demote weights that
        // only appear effective due to natural pressure fluctuation.
        if !batch.effective_names.is_empty() {
            let drift = lctx.outcome_tracker.natural_drift();
            let short_velocity = lctx.outcome_tracker.pressure_velocity_short();
            // Demote if long-term drift is present OR short-window velocity
            // already explains the drop (faster 3-cycle attribution).
            if drift > 0.01 || short_velocity > 0.01 {
                // Pre-compute causal effects per process before mutating weights.
                let demotions: Vec<String> = batch
                    .effective_names
                    .iter()
                    .filter_map(|name| {
                        let avg_drop = lctx
                            .outcome_tracker
                            .experience
                            .query_similar_contextual(
                                name,
                                snapshot.pressure.memory_pressure,
                                learnable_params.experience_pressure_band,
                                workload_mode.code(),
                            )
                            .map(|(drop, _)| drop)
                            .unwrap_or(0.05);
                        let causal_long = lctx.outcome_tracker.causal_effect(avg_drop);
                        let causal_fast = lctx.outcome_tracker.causal_effect_fast(avg_drop);
                        // Demote if EITHER signal says natural drift explains the drop.
                        if causal_long < 0.005 || causal_fast < 0.005 {
                            Some(name.clone())
                        } else {
                            None
                        }
                    })
                    .collect();
                // Roll back effective_count for drift-only "successes".
                for name in &demotions {
                    if let Some(w) = lctx.outcome_tracker.weights.get_mut(name) {
                        if w.effective_count > 0 {
                            w.effective_count -= 1;
                        }
                    }
                }
            }
        }
        // NARS drift recalibration: detect regime changes in per-process effectiveness.
        // When ≥2 beliefs have drifted ≥20pp (or EMA score > arousal-adjusted threshold),
        // the Bayesian weights no longer reflect current system behavior. Apply soft decay:
        // halve accumulated counts toward the Laplace prior (effectiveness→0.5).
        // Threshold is Yerkes-Dodson adaptive: high arousal → 0.06 (hair-trigger),
        // low arousal → 0.10 (conservative). [Murphy 2012] §3.3 "reset toward prior".
        let recalib_threshold = arousal_state.adjusted_drift_threshold(0.08);
        if lctx
            .outcome_tracker
            .nars_needs_recalibration_at(recalib_threshold)
        {
            for w in lctx.outcome_tracker.weights.values_mut() {
                // Soft decay: halve counts. Minimum 1 each to keep Laplace structure.
                w.effective_count = (w.effective_count / 2).max(1);
                w.throttle_count = (w.throttle_count / 2).max(2);
            }
            lctx.outcome_tracker.nars_acknowledge_recalibration();
        }

        // Sync Bayesian weights to the persisted LearnedPolicy.
        if !batch.effective_names.is_empty() || !batch.low_value_names.is_empty() {
            let mut pg = state.policy.lock_recover();
            for (name, weight) in &lctx.outcome_tracker.weights {
                pg.learned_policy
                    .pattern_weights
                    .insert(name.clone(), weight.clone());
            }
        }
        // Phase 4 — Novel pattern logger: when OutcomeTracker sees a high-value
        // pattern crossing the `is_high_value()` threshold for the first time,
        // append it to `novel_patterns.jsonl`.
        //
        // Robust against off-by-one races: condition is `throttle_count ∈ [3, 4]`
        // (catches both 2→3 and 2→4 jumps when multiple outcomes resolve in the
        // same tick). File is rotated every 100 cycles when it exceeds 64 KiB
        // (≈1000 entries) to bound disk usage.
        //
        // [Simon 1955] satisficing — reliable "just confirmed" signal.
        // [Kleppmann 2017] DDIA Ch.3 — log compaction via size-triggered rotation.
        for name in &batch.effective_names {
            if let Some(w) = lctx.outcome_tracker.weights.get(name) {
                if persistence_allowed
                    && (w.throttle_count == 3 || w.throttle_count == 4)
                    && w.is_high_value()
                {
                    let pressure = snapshot.pressure.memory_pressure;
                    let workload = format!("{workload_mode:?}").to_lowercase();
                    let entry = format!(
                        "{{\"process\":{:?},\"effectiveness\":{:.3},\"pressure\":{:.3},\"workload\":{:?},\"cycle\":{}}}\n",
                        name, w.effectiveness(), pressure, workload, cycle_count
                    );
                    let novel_path = apollo_engine::engine::daemon_helpers::novel_patterns_path();
                    let _ = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(novel_path)
                        .and_then(|mut f| {
                            use std::io::Write;
                            f.write_all(entry.as_bytes())
                        });
                }
            }
        }
        // Opportunistic rotation: every 100 cycles, check size and rotate if > 64 KiB.
        if persistence_allowed && cycle_count.is_multiple_of(100) {
            let novel_path = apollo_engine::engine::daemon_helpers::novel_patterns_path();
            if let Ok(meta) = std::fs::metadata(novel_path) {
                if meta.len() > 64 * 1024 {
                    let old_path = format!("{novel_path}.old");
                    let _ = std::fs::rename(novel_path, &old_path);
                }
            }
        }

        // Restore quality monitor: track post-restore effectiveness.
        //
        // The correct "resolved this tick" count is `resolved_outcomes.len()`,
        // NOT `effective_names.len() + low_value_names.len()`. The previous
        // code conflated two unrelated lists:
        //   - effective_names: outcomes that resolved effectively in THIS tick
        //   - low_value_names: ALL patterns historically marked low-value,
        //                      recomputed every tick from self.weights
        // Summing them inflated `resolved` with the entire lifetime low-value
        // list, producing quality ≈ 0 even in a healthy system (observed in
        // production: 0/3000 over 120s). `resolved_outcomes` is the authoritative
        // per-tick resolution list documented as "includes both effective and
        // ineffective resolutions" in OutcomeBatch.
        //
        // The verdict is compared against the long-term steady-state effective
        // rate (not a hardcoded constant) so it only flags real regressions
        // rather than healthy-but-unspectacular behavior.
        if !restore_monitor.is_done() {
            let batch_res = batch.resolved_outcomes.len() as u32;
            let batch_eff = batch.effective_names.len() as u32;
            restore_monitor.observe(batch_eff, batch_res);
            let steady_state = lctx.outcome_tracker.overall_effectiveness();
            if let Some(verdict) = restore_monitor.verdict(steady_state) {
                *last_restore_quality = Some(verdict.quality);
                if verdict.stale {
                    lctx.signal_intel.reset_zones();
                }
            }
        }

        // One induced trial, one observation. A Gold throttle counts only when
        // the process is one of that trial's targets. Foreign Gold outcomes
        // do not teach it, and the outcome window expiring without a match
        // is a single unmeasured record, not a success.
        let trial_resolution = match pending_trial_skill.as_ref() {
            Some((trial_name, _)) => {
                let observations: Vec<InducedTrialObservation> = batch
                    .curated_outcomes
                    .iter()
                    .map(|resolved| InducedTrialObservation {
                        process: resolved.process_name.as_str(),
                        is_throttle: resolved.action_type == ActionKind::Throttle,
                        pre_pressure: resolved.pre_pressure,
                        post_pressure: resolved.post_pressure,
                        host_effective: resolved.host_effective,
                    })
                    .collect();
                let age_secs = pending_trial_since
                    .map(|since| since.elapsed().as_secs())
                    .unwrap_or(0);
                lctx.skill_registry.resolve_induced_trial(
                    trial_name,
                    &observations,
                    age_secs,
                    learnable_params.outcome_wait_secs,
                )
            }
            None => InducedTrialResolution::Waiting,
        };

        // Gold-only fan-out. Curation already ran inside OutcomeTracker before
        // it updated any outcome-derived state, so this path reuses the issued
        // label instead of counting the record twice.
        for resolved in batch.curated_outcomes {
            let name = resolved.process_name;
            let pre_pressure = resolved.pre_pressure;
            let post_pressure = resolved.post_pressure;
            let action_type = resolved.action_type;
            let host_effective = resolved.host_effective;
            let prefix = match action_type {
                ActionKind::Throttle => "throttle",
                ActionKind::Freeze => "freeze",
                ActionKind::Memorystatus => "memorystatus",
                ActionKind::Boost => "boost",
            };
            let skill_name = format!("{prefix}:{name}");

            let obs = LearningObservation {
                process_name: name,
                skill_name: Some(skill_name),
                pre_pressure,
                post_pressure,
                workload: workload_mode.as_str().to_string(),
                cycle: cycle_count,
                action_type,
                host_effective,
            };

            let label = learning_pipeline.push_curated(
                obs,
                resolved.label,
                lctx.outcome_tracker,
                lctx.causal_graph,
                lctx.skill_registry,
                effectiveness_tracker,
            );
            if label.is_gold() {
                // NestedLearner L1 consumes only curated outcomes. A 2pp drop
                // maps to 1.0 and a 1pp drop to 0.5 for real macOS behavior.
                // A pressure drop that regresses UX does not train L1 as a success.
                let effectiveness = if host_effective {
                    ((pre_pressure - post_pressure) / 0.02).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                if nested_learner.tick_l1(effectiveness) {
                    nested_learner.flush_l2();
                }
            }
        }
        match trial_resolution {
            InducedTrialResolution::Measured(credit) => {
                if let Some((trial_name, _)) = pending_trial_skill.take() {
                    lctx.skill_registry.record_result_with_pressure(
                        &trial_name,
                        credit.effective,
                        credit.pressure,
                    );
                }
                *pending_trial_since = None;
                delete_file_best_effort(&pending_trial_path(is_root));
            }
            InducedTrialResolution::Unmeasured => {
                if let Some((trial_name, _)) = pending_trial_skill.take() {
                    lctx.skill_registry.record_result(&trial_name, false);
                }
                *pending_trial_since = None;
                delete_file_best_effort(&pending_trial_path(is_root));
            }
            InducedTrialResolution::Waiting => {}
        }
    }

    // ── Lifelong zone learning (workload-aware, Phase 4) ────────────────────
    // Effective actions → lower zone thresholds (engage earlier).
    // Ineffective actions → raise thresholds (be more conservative).
    // Per-workload offsets accumulate so zones auto-adapt to workload type.
    {
        let effectiveness = lctx.outcome_tracker.overall_effectiveness();
        let pressure = signal_digest.pressure_smooth;
        if lctx.outcome_tracker.total_resolved > 10 {
            let wl_id = workload_mode.code();
            lctx.signal_intel
                .zone_feedback_workload(pressure, effectiveness > 0.50, wl_id);
        }
    }

    // ── RL pressure histogram sample ──────────────────────────────────────────
    // Record every cycle for quantile-based band auto-tuning.
    if let Some(rl) = &mut lctx.overflow_guard.rl_agent {
        rl.record_pressure_sample(
            snapshot.pressure.memory_pressure,
            signal_digest.pressure_smooth, // compressor proxy: smooth pressure
        );
    }

    // ── Auto-tune (Phase 2): Kalman R, RL bands, zone alpha ─────────────────
    // Every 50 cycles: Kalman R auto-tune from innovation variance.
    // Every 200 cycles: RL bands from pressure histogram quantiles.
    // Every 100 cycles: zone alpha from oscillation/stall detection.
    if cycle_count % 50 == 25 {
        if let Some(new_r) = lctx.signal_intel.auto_tune_kalman_r() {
            learnable_params.kalman_pressure_r = new_r; // persist the auto-tuned value
        }
    }
    if cycle_count % 200 == 100 {
        if let Some(rl) = &lctx.overflow_guard.rl_agent {
            if let Some((p_bands, c_bands)) = rl.auto_tune_bands() {
                learnable_params.rl_pressure_bands = p_bands;
                learnable_params.rl_compressor_bands = c_bands;
            }
        }
    }
    // Apply all learned params to live subsystems every 100 cycles.
    // Closes the wiring gap: cusum_k/h, kalman Q, pid_target/decay now consumed.
    if cycle_count % 100 == 50 {
        lctx.signal_intel.apply_learnable_params(learnable_params);
        // Wire nars_drift_threshold → DriftDetector sensitivity.
        lctx.outcome_tracker
            .drift_detector
            .set_drift_threshold(learnable_params.nars_drift_threshold as f32);
    }

    // ── Loop 2 fix: hazard model batch retrain ──────────────────────────────
    // Every 50 cycles, replay buffered OOM events through the hazard model
    // for mini-batch gradient refinement. This makes the hazard model learn
    // from ALL observed overflows (not just the latest one).
    if cycle_count % 50 == 15 {
        let _steps = lctx.signal_intel.retrain_hazard_batch();
    }

    // ── System log ingestion (Phase 5) ──────────────────────────────────────
    // Poll macOS unified logs for Jetsam/OOM kills and process crashes.
    // OOM events → feed hazard model + NARS (arousal=1.0, valence=-1.0).
    // Crash events → NARS belief update (arousal=0.9, valence=-1.0).
    // Protected processes are observed but never targeted.
    {
        let log_events = log_ingester.poll();
        for event in &log_events {
            match event {
                SystemEvent::OomKill { process_name, .. } => {
                    // B.6 gap fix (2026-06-10): mark the kill so decide_actions'
                    // MacOSCooperationMode enters JetsamFired (observation mode)
                    // for 300s — the kernel just made hard decisions; Apollo
                    // must not pile interventions on top of them.
                    apollo_engine::engine::shadow_signals::set_last_jetsam_kill_now();
                    // Feed hazard model only when swap is actively growing.
                    // Jetsam kills at moderate pressure with stable swap are
                    // macOS memory tiering, not imminent OOM — same velocity
                    // gate as the kqueue Critical and overflow_guard paths.
                    let mem_pressure = snapshot.pressure.memory_pressure;
                    let swap_ratio = snapshot.pressure.swap_used_bytes as f64
                        / (snapshot.pressure.swap_total_bytes.max(1) as f64);
                    let swap_growing = snapshot.pressure.swap_delta_bytes_per_sec > 524_288.0;
                    lctx.signal_intel.observe_overflow_episode(
                        swap_ratio > 0.10 && swap_growing,
                        mem_pressure,
                        swap_ratio,
                        signal_digest.pressure_smooth, // compressor proxy
                    );
                    // NARS: crisis-level salience for OOM kill
                    let salience = Salience {
                        arousal: 1.0,
                        valence: -1.0,
                    };
                    lctx.outcome_tracker.drift_detector.observe_contextual(
                        &format!("oom:{process_name}"),
                        false, // OOM = negative outcome
                        salience,
                        mem_pressure,
                    );
                }
                SystemEvent::Crash { process_name, .. } => {
                    // NARS: high salience for crashes (slightly less than OOM)
                    let salience = Salience {
                        arousal: 0.9,
                        valence: -1.0,
                    };
                    lctx.outcome_tracker.drift_detector.observe_contextual(
                        &format!("crash:{process_name}"),
                        false,
                        salience,
                        snapshot.pressure.memory_pressure,
                    );
                }
            }
        }
    }

    // ── Meta-learning (Phase 6): learning rates that learn ─────────────────
    // Every 500 cycles, adjust learning rates based on whether the system is
    // stuck (velocity low + effectiveness falling → explore more) or converged
    // (velocity low + effectiveness stable → slow down).
    // Safety: only adjusts rates, never safety thresholds. All clamped.
    //
    // NestedLearner L2 context flow: [Google Nested Learning 2025]
    // Blend raw effectiveness with L2 context (L0-quality-weighted outcome aggregate).
    // High l2_context (clean signal + effective outcomes) → confidence in effectiveness.
    // Low l2_context (noisy signal or poor outcomes) → meta_learn sees lower signal.
    // This is the downward context flow: outer L2 informs inner L0/L1 learning rates.
    if cycle_count % 500 == 250 {
        let raw_effectiveness = lctx.outcome_tracker.overall_effectiveness();
        let effectiveness = 0.70 * raw_effectiveness + 0.30 * nested_learner.l2_context;
        // Compute param delta as proxy for velocity: zone alpha change rate
        let zone_delta =
            (signal_digest.pressure_smooth - lctx.signal_intel.effective_zones(0).0).abs();
        learnable_params.meta_learn(effectiveness, zone_delta);
    }

    // OutcomeTracker's aggregate penalty is descriptive history, not a
    // receipt for the threshold agent's last state/action. Replaying it each
    // cycle would multiply credit and cross workload boundaries.
    // Retain the physical observation, but do not reward coincidence between a
    // host-effective pressure outcome and a package-power drop. Neither one
    // supplies the other's causal control or aligned measurement interval.
    {
        let curr_w = cycle_hw_snap
            .as_ref()
            .and_then(|h| h.power.package_watts)
            .map(|w| w as f64);
        *prev_package_watts = curr_w;
    }
    *prev_workload_mode = workload_mode;

    // Swap urgency remains an independent safety input in the daemon.
    // It is not evidence that the previous RL threshold caused saturation.
    // Offline Dr. Zero scores likewise have no live decision lineage.
    // Neither may mutate the live Q table through this secondary path.

    // A vote is not a receipt. In particular, neither an Observe penalty
    // nor an MPC reward can be inferred from this same snapshot. The daemon
    // grades predictions after the final action batch, before Ledger ingest.
    // ── Periodic persist: every 300 cycles (~90s at 300ms/cycle) ─────────────
    // Was every 100 cycles (~30s), causing learned_state.json (1MB) to be
    // written at 33KB/s — pushing total daemon writes past macOS's 24.86KB/s
    // daily budget. 300 cycles reduces this component to ~11KB/s.
    // Also skipped while in_sleep: no point persisting while system is asleep.
    let checkpoint_due = periodic_persistence_due(
        cycle_count,
        in_sleep,
        persistence_allowed,
        &LEARNED_STATE_CEILING,
    );
    let previously_deferred = checkpoint_schedule.deferred;
    let checkpoint_admitted =
        checkpoint_schedule.admit(std::time::Instant::now(), checkpoint_due, in_sleep);
    if !previously_deferred && checkpoint_schedule.deferred {
        tracing::info!(target: "apollo.wake", cycle_count, "periodic learned checkpoint deferred during wake");
    }
    if checkpoint_admitted {
        // Snapshot after admission. Continuity may withhold the nominal
        // cadence, but the ceiling commit is still a learned-state write.
        // Passing no lab here would rewrite the previous checkpoint and drop
        // every lab observation made since the last allowed snapshot.
        let microexperiment_lab = lab_checkpoint_at_commit(true, microexperiment_runtime);
        let perceptual_checkpoint = perceptual_checkpoint_at_commit(true, perceptual_store);
        // These three are restored from learned_state and keep learning after
        // boot. The previous checkpoint preserved the boot copy when the tick
        // omitted them, so a crash restored stale knowledge.
        let companion_checkpoint = companion_graph.clone();
        let tau_checkpoint = unfreeze_decay.tau_snapshot();
        let reflex_checkpoint = reflex_matcher.clone();
        // Restored at boot and updated every sensor tick. Omitting the map
        // made preserve_uncollected_fields rewrite the previous checkpoint, so
        // a crash restored the last shutdown baselines.
        let baseline_checkpoint = process_baselines.clone();
        let arm = native_wake_epoch.and_then(|_| wake_checkpoint_trial_arm());
        let start = native_wake_epoch.map(|_| std::time::Instant::now());
        learning_pipeline.flush_remaining(
            lctx.outcome_tracker,
            lctx.causal_graph,
            lctx.skill_registry,
            effectiveness_tracker,
        );
        lctx.signal_intel
            .persist(std::path::Path::new(signal_intelligence_path()));
        lctx.outcome_tracker
            .persist_hop_groups(std::path::Path::new(hop_groups_path()));
        let flush_end = start.map(|_| std::time::Instant::now());
        let committed = LearnedState::persist_improved(
            lctx.signal_intel,
            lctx.outcome_tracker,
            lctx.specialist_accuracy,
            lctx.skill_registry,
            effectiveness_tracker,
            Some(lctx.overflow_guard.export_history()),
            None,
            std::path::Path::new(ls_path),
            *persist_generations,
            *last_restore_quality,
            pending_trial_skill.clone(),
            Some(arousal_state.clone()),
            Some(lctx.causal_graph),
            Some(baseline_checkpoint),
            Some(learnable_params.clone()),
            Some(nested_learner.clone()),
            maintenance_state,
            LearnedStateSupplement {
                single_checkpoint_encoding: arm.is_some_and(|(_, single)| single),
                local_consolidator: Some(
                    local_consolidator.checkpoint_snapshot(chrono::Utc::now().timestamp()),
                ),
                neuro_state: Some(lctx.neuromod.snapshot()),
                meta_cognition: Some(meta_cognition.clone()),
                adaptive_intelligence: Some(adaptive_intelligence.clone()),
                medallion_state: Some(learning_pipeline.medallion_snapshot()),
                telemetry_medallion_state: Some(telemetry_medallion.snapshot()),
                decision_ledger: Some(decision_ledger.clone()),
                effect_ledger: Some(apollo_engine::engine::effect_ledger::snapshot_global()),
                cognitive_runtime: Some(cognitive_runtime.checkpoint()),
                exploration_scheduler: Some(exploration_scheduler.persisted()),
                microexperiment_lab,
                perceptual_store: perceptual_checkpoint,
                companion_graph: Some(companion_checkpoint),
                unfreeze_decay_tau: Some(tau_checkpoint),
                reflex_matcher: Some(reflex_checkpoint),
                omit_saga_json_authority: saga_configured,
                ..LearnedStateSupplement::default()
            },
        );
        record_checkpoint_if_committed(&LEARNED_STATE_CEILING, committed);
        advance_persist_generation(persist_generations, committed);
        let commit_end = start.map(|_| std::time::Instant::now());
        // Native WAL tombstones protect the interval between a verified XNU
        // restore and the NEXT durable LearnedState snapshot. Do not prune by
        // TTL, action_key, write completion or cycle count: independently
        // re-read the committed checkpoint and its same-boot physical capture
        // witness before fsyncing any reduction. On persist failure the older
        // checkpoint fails the monotonic proof and every undo stays durable.
        match apollo_engine::engine::effect_ledger::compact_native_undo_after_durable_learned_checkpoint(
            std::path::Path::new(ls_path),
        ) {
            Ok(pruned) if pruned > 0 => {
                tracing::debug!(pruned, "native undo WAL compacted after committed checkpoint");
            }
            Err(error) => {
                tracing::warn!(%error, "native WAL tombstones retained: no authenticated checkpoint");
            }
            Ok(_) => {}
        }
        let wal_end = start.map(|_| std::time::Instant::now());
        // Causal graph observability: log solid/weak links discovered.
        let solid = lctx.causal_graph.solid_count();
        let total = lctx.causal_graph.edge_count();
        if total > 0 {
            println!(
                "lctx.causal_graph: {}/{} edges solid, {} pending",
                solid,
                total,
                lctx.causal_graph.solid_edges().len()
            );
        }
        // NestedLearner observability: log L0/L1/L2 state every 100 cycles.
        {
            let nd = nested_learner.diagnostics();
            println!(
                "nested_learner: l0_quality={:.3} gate={} l1_agg={:.3} l2_ctx={:.3} l1_total={} l2_total={}",
                nd.l0_quality,
                if nd.l1_gate_open { "open" } else { "closed" },
                nd.l1_aggregate,
                nd.l2_context,
                nd.l1_total,
                nd.l2_total,
            );
        }
        // Persist optimization skills (Hermes pattern).
        lctx.skill_registry
            .persist(std::path::Path::new(skills_path));
        // Learn skills from causal graph solid edges, ordered by impact.
        // solid_edges_by_impact() sorts by confidence×avg_delta so high-impact
        // actions (large pressure reduction) are learned with higher priority.
        let causal_edges: Vec<apollo_engine::engine::optimization_skills::CausalSkillEdge> = lctx
            .causal_graph
            .solid_edges_by_impact()
            .iter()
            .filter_map(|edge| {
                apollo_engine::engine::optimization_skills::CausalSkillEdge::from_solid_throttle(
                    &edge.cause,
                    edge.avg_delta,
                    edge.curated_host_treatment_failed(),
                )
            })
            .collect();
        lctx.skill_registry
            .register_solid_throttle_edges(&causal_edges);
        if let (Some(daemon_epoch), Some(start), Some(flush_end), Some(commit_end), Some(wal_end)) =
            (native_wake_epoch, start, flush_end, commit_end, wal_end)
        {
            tracing::info!(
                target: "apollo.wake",
                daemon_epoch,
                cycle_count,
                pair = ?arm.map(|(pair, _)| pair),
                single_encoding = arm.is_some_and(|(_, single)| single),
                committed,
                flush_us = flush_end.duration_since(start).as_micros() as u64,
                collect_commit_us = commit_end.duration_since(flush_end).as_micros() as u64,
                wal_us = wal_end.duration_since(commit_end).as_micros() as u64,
                tail_us = wal_end.elapsed().as_micros() as u64,
                "wake durable checkpoint profile"
            );
        }
    }
}

const WAKE_CHECKPOINT_TRIAL_ARMS: u64 = 16;

fn wake_checkpoint_trial_seed() -> Option<u64> {
    use std::sync::OnceLock;
    static SEED: OnceLock<Option<u64>> = OnceLock::new();
    *SEED.get_or_init(|| {
        std::env::var("APOLLO_WAKE_CHECKPOINT_AB_SEED")
            .ok()?
            .parse()
            .ok()
    })
}

fn wake_checkpoint_trial_arm() -> Option<(u64, bool)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seed = wake_checkpoint_trial_seed()?;
    let sequence = NEXT
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            (next < WAKE_CHECKPOINT_TRIAL_ARMS).then_some(next + 1)
        })
        .ok()?;
    wake_checkpoint_assignment(seed, sequence)
}

fn wake_checkpoint_assignment(seed: u64, sequence: u64) -> Option<(u64, bool)> {
    if sequence >= WAKE_CHECKPOINT_TRIAL_ARMS {
        return None;
    }
    let pair = sequence / 2;
    let mut hash = seed.wrapping_add(pair.wrapping_mul(0x9e3779b97f4a7c15));
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d049bb133111eb);
    Some((pair, ((hash ^ (hash >> 31)) & 1 == 0) ^ (sequence % 2 == 1)))
}

/// How stale `learned_state.json` may get.
///
/// 90 s nominal is the old every-300-cycles rate at a 300 ms cycle. The
/// constrained ceiling is 15 minutes: with the budget withholding persistence
/// there was no ceiling at all, and the file was only written on a clean
/// shutdown. Measured 2026-09-06 — eleven boosts enrolled in memory, the
/// daemon was killed, and the file came back byte-identical. Everything the
/// learner had accumulated since the last graceful stop was gone, and on a
/// machine that lives in `Protected` because audio is playing, that is the
/// whole run.
///
/// It also gates `self_improve()`, which runs immediately before each persist:
/// co-occurrence pruning, the 300-record cap on experience memory, and the
/// `PolicyRollbackGuard` evaluation that is supposed to auto-revert a bad
/// policy. None of those ran either.
///
/// 9.1 MB every 15 minutes is ~10 KB/s, inside the ~24.86 KB/s the disk budget
/// allows, so the ceiling does not trade one problem for another.
static LEARNED_STATE_CEILING: StalenessCeiling = StalenessCeiling::new(90_000, 900_000);

/// A short hold for bulk learning persistence only. Native pre-write undo
/// and effect restoration do not call this schedule.
#[derive(Default)]
pub(super) struct WakeCheckpointSchedule {
    resume_at: Option<std::time::Instant>,
    deferred: bool,
    power_epoch: u64,
}

impl WakeCheckpointSchedule {
    pub fn observe_resume(&mut self, now: std::time::Instant, native: bool, power_epoch: u64) {
        if power_epoch != self.power_epoch {
            self.power_epoch = power_epoch;
            self.resume_at = None;
        }
        // The original encoding comparison measures the same awake cycle.
        if !native || wake_checkpoint_trial_seed().is_none() {
            self.observe_wake(now);
        }
    }

    fn observe_wake(&mut self, now: std::time::Instant) {
        // A pending write can outlive the previous wake (another sleep).
        // Coalesce duplicate notifications only within the current hold.
        if self.resume_at.is_none_or(|at| now >= at) {
            self.resume_at = now.checked_add(std::time::Duration::from_millis(1_500));
        }
    }

    fn admit(&mut self, now: std::time::Instant, due: bool, in_sleep: bool) -> bool {
        if in_sleep {
            return false;
        }
        if self.resume_at.is_some_and(|at| now < at) {
            self.deferred |= due;
            return false;
        }
        self.resume_at = None;
        std::mem::take(&mut self.deferred) || due
    }
}

/// The learned-state commit is the conservation boundary for the lab.
/// An unadmitted cycle writes nothing. An admitted cycle, including a
/// ceiling write while Continuity withholds the nominal cadence, carries
/// the lab that is in memory now.
fn lab_checkpoint_at_commit(
    checkpoint_admitted: bool,
    runtime: &crate::microexperiment_tick::MicroexperimentRuntime,
) -> Option<MicroexperimentLabPersisted> {
    checkpoint_admitted.then(|| runtime.persisted())
}

/// The same commit is the conservation boundary for recent perceptual
/// observations. Omitting the store lets the next checkpoint replace it
/// with absence, and a restart then cold-starts evidence that was still live.
fn perceptual_checkpoint_at_commit(
    checkpoint_admitted: bool,
    store: &apollo_engine::engine::perceptual::PerceptualObservationStore,
) -> Option<apollo_engine::engine::perceptual::PerceptualStorePersisted> {
    checkpoint_admitted.then(|| store.persisted())
}

/// A failed write leaves the file stale. The ceiling clock moves only after
/// the checkpoint reports that it landed.
fn record_checkpoint_if_committed(ceiling: &StalenessCeiling, committed: bool) {
    if committed {
        ceiling.record();
    }
}

/// `persist_improved` writes `prev + 1`. The daemon has to adopt that value
/// after the write lands. Leaving the restored generation in memory makes
/// every later commit rewrite the same generation, and the `% 100 == 50`
/// cadence that applies learned fluidity thresholds and offers an RSI
/// proposal never moves off the restored residue.
fn advance_persist_generation(generation: &mut u32, committed: bool) {
    if committed {
        *generation = generation.saturating_add(1);
    }
}

/// The budget sets the cadence; the ceiling bounds how much a crash can cost.
fn periodic_persistence_due(
    cycle_count: u64,
    in_sleep: bool,
    allowed: bool,
    ceiling: &StalenessCeiling,
) -> bool {
    if in_sleep {
        return false;
    }
    // The cycle multiple stays as the nominal trigger so a healthy daemon
    // persists on exactly the rhythm it always did.
    (allowed && cycle_count.is_multiple_of(300)) || ceiling.due(allowed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::audit_types::{DecisionReason, PolicyDecisionTrace};

    #[test]
    fn wake_checkpoint_assignment_balances_pairs_and_expires() {
        for seed in [0, 17, u64::MAX] {
            for pair in 0..8 {
                let first = wake_checkpoint_assignment(seed, pair * 2).unwrap();
                let second = wake_checkpoint_assignment(seed, pair * 2 + 1).unwrap();
                assert_eq!(first.0, pair);
                assert_eq!(second, (pair, !first.1));
            }
            assert!(wake_checkpoint_assignment(seed, 16).is_none());
        }
    }

    #[test]
    fn due_wake_checkpoint_is_coalesced_without_extending_its_deadline() {
        use std::time::{Duration, Instant};
        let mut gate = WakeCheckpointSchedule::default();
        let wake = Instant::now();
        gate.observe_wake(wake);
        assert!(!gate.admit(wake, true, false));
        gate.observe_wake(wake + Duration::from_secs(1));
        assert!(!gate.admit(wake + Duration::from_millis(1_499), false, false));
        assert!(!gate.admit(wake + Duration::from_secs(2), false, true));
        assert!(gate.admit(wake + Duration::from_secs(2), false, false));
        assert!(!gate.admit(wake + Duration::from_secs(2), false, false));
        assert!(gate.admit(wake + Duration::from_secs(3), true, false));
    }

    #[test]
    fn wall_gap_resume_holds_a_due_save_even_without_a_native_callback() {
        use std::time::{Duration, Instant};
        let mut gate = WakeCheckpointSchedule::default();
        let now = Instant::now();
        gate.observe_resume(now, false, 2);
        gate.observe_resume(now + Duration::from_millis(500), false, 2);
        assert!(!gate.admit(now + Duration::from_secs(1), true, false));
        assert!(gate.admit(now + Duration::from_millis(1500), false, false));
    }

    #[test]
    fn short_sleep_starts_a_fresh_hold_without_losing_the_deferred_save() {
        use std::time::{Duration, Instant};
        let mut gate = WakeCheckpointSchedule::default();
        let now = Instant::now();
        gate.observe_resume(now, false, 2);
        assert!(!gate.admit(now, true, false));
        gate.observe_resume(now + Duration::from_secs(1), false, 4);
        assert!(!gate.admit(now + Duration::from_millis(1500), false, false));
        assert!(gate.admit(now + Duration::from_millis(2500), false, false));
    }

    #[test]
    fn pending_wake_checkpoint_survives_a_second_sleep_without_running_at_resume() {
        use std::time::{Duration, Instant};
        let mut gate = WakeCheckpointSchedule::default();
        let first = Instant::now();
        gate.observe_wake(first);
        assert!(!gate.admit(first, true, false));
        let second = first + Duration::from_secs(60);
        assert!(!gate.admit(second, false, true));
        gate.observe_wake(second);
        assert!(!gate.admit(second, false, false));
        gate.observe_wake(second + Duration::from_millis(900));
        assert!(!gate.admit(second + Duration::from_millis(1499), false, false));
        assert!(gate.admit(second + Duration::from_millis(1500), false, false));
        assert!(!gate.admit(second + Duration::from_secs(2), false, false));
    }

    #[test]
    fn a_wake_without_a_due_checkpoint_does_not_create_one() {
        use std::time::{Duration, Instant};
        let mut gate = WakeCheckpointSchedule::default();
        let wake = Instant::now();
        gate.observe_wake(wake);
        assert!(!gate.admit(wake, false, false));
        assert!(!gate.admit(wake + Duration::from_secs(2), false, false));
    }

    #[test]
    fn periodic_persistence_waits_for_a_healthy_continuity_window() {
        let ceiling = StalenessCeiling::new(90_000, 900_000);
        assert!(periodic_persistence_due(299, false, false, &ceiling));
        assert!(periodic_persistence_due(300, false, true, &ceiling));
        ceiling.record();
        // A withheld budget no longer means "never": the first call after the
        // ceiling has never fired is due, which is what stops a crash from
        // costing the whole run. Subsequent off-cadence calls wait.
        assert!(!periodic_persistence_due(300, true, true, &ceiling));
        assert!(!periodic_persistence_due(299, false, true, &ceiling));
        assert!(!periodic_persistence_due(300, false, false, &ceiling));
    }

    #[test]
    fn failed_learned_checkpoint_does_not_advance_the_staleness_ceiling() {
        let ceiling = StalenessCeiling::new(90_000, 900_000);
        assert!(ceiling.due(false));
        record_checkpoint_if_committed(&ceiling, false);
        assert!(
            ceiling.due(false),
            "a write that did not land must stay due"
        );
        record_checkpoint_if_committed(&ceiling, true);
        assert!(!ceiling.due(false));
    }

    #[test]
    fn committed_learned_checkpoint_advances_persist_generation_once() {
        let mut generation = 49;
        advance_persist_generation(&mut generation, false);
        assert_eq!(
            generation, 49,
            "a failed write must keep the restored generation"
        );
        advance_persist_generation(&mut generation, true);
        assert_eq!(generation, 50);
        let daemon = include_str!("main.rs");
        assert!(daemon.contains("&mut persist_generations,"));
        let production = include_str!("learning_tick.rs")
            .split("mod tests {")
            .next()
            .expect("learning tick production source");
        let persist = production
            .find("LearnedState::persist_improved(")
            .expect("learned-state commit");
        let advance = production
            .find("advance_persist_generation(persist_generations, committed)")
            .expect("generation advances from the commit result");
        assert!(advance > persist);
        assert!(production.contains("*persist_generations,"));
    }

    #[test]
    fn admitted_learned_checkpoint_carries_the_lab_while_persistence_is_withheld() {
        let daemon = include_str!("main.rs");
        assert!(
            !daemon.contains("then(|| microexperiment_runtime.persisted())"),
            "main must not drop the lab snapshot before the ceiling commit"
        );
        assert!(daemon.contains("&microexperiment_runtime,"));
        let production = include_str!("learning_tick.rs")
            .split("mod tests {")
            .next()
            .expect("learning tick production source");
        let admit = production
            .find("if checkpoint_admitted {")
            .expect("checkpoint admission");
        let snapshot = production
            .find("lab_checkpoint_at_commit(true, microexperiment_runtime)")
            .expect("lab snapshot at commit");
        let runtime = crate::microexperiment_tick::MicroexperimentRuntime::with_epoch(
            apollo_engine::engine::exploration_scheduler::ExplorationOrigin {
                installation_id: 7,
                hardware: apollo_engine::engine::exploration_scheduler::HardwareIdentity {
                    p_core_count: 4,
                    e_core_count: 6,
                    ram_gib: 16,
                },
            },
            None,
            1,
        );
        assert!(lab_checkpoint_at_commit(false, &runtime).is_none());
        assert!(lab_checkpoint_at_commit(true, &runtime).is_some());
        let persist = production
            .find("LearnedState::persist_improved(")
            .expect("learned-state commit");
        let record = production
            .find("record_checkpoint_if_committed(&LEARNED_STATE_CEILING, committed)")
            .expect("ceiling advances only after the commit result");
        assert!(snapshot > admit);
        assert!(record > persist);
        assert!(!production.contains("LEARNED_STATE_CEILING.record();"));
    }

    #[test]
    fn admitted_learned_checkpoint_carries_the_live_perceptual_store() {
        let daemon = include_str!("main.rs");
        assert!(daemon.contains("&perceptual_store,"));
        let production = include_str!("learning_tick.rs")
            .split("mod tests {")
            .next()
            .expect("learning tick production source");
        let admit = production
            .find("if checkpoint_admitted {")
            .expect("checkpoint admission");
        let snapshot = production
            .find("perceptual_checkpoint_at_commit(true, perceptual_store)")
            .expect("perceptual snapshot at commit");
        assert!(snapshot > admit);
        assert!(production.contains("perceptual_store: perceptual_checkpoint"));
        let store = apollo_engine::engine::perceptual::PerceptualObservationStore::new();
        assert!(perceptual_checkpoint_at_commit(false, &store).is_none());
        assert!(perceptual_checkpoint_at_commit(true, &store).is_some());
    }

    #[test]
    fn admitted_learned_checkpoint_carries_live_companion_tau_and_reflex() {
        let daemon = include_str!("main.rs");
        assert!(daemon.contains("&companion_graph,"));
        assert!(daemon.contains("&unfreeze_decay,"));
        assert!(daemon.contains("&reflex_matcher,"));
        let production = include_str!("learning_tick.rs")
            .split("mod tests {")
            .next()
            .expect("learning tick production source");
        let admit = production
            .find("if checkpoint_admitted {")
            .expect("checkpoint admission");
        for needle in [
            "let companion_checkpoint = companion_graph.clone();",
            "let tau_checkpoint = unfreeze_decay.tau_snapshot();",
            "let reflex_checkpoint = reflex_matcher.clone();",
            "companion_graph: Some(companion_checkpoint)",
            "unfreeze_decay_tau: Some(tau_checkpoint)",
            "reflex_matcher: Some(reflex_checkpoint)",
        ] {
            let at = production
                .find(needle)
                .unwrap_or_else(|| panic!("{needle}"));
            assert!(at > admit, "{needle} must follow checkpoint admission");
        }
    }

    #[test]
    fn admitted_learned_checkpoint_carries_the_live_process_baselines() {
        let daemon = include_str!("main.rs");
        assert!(daemon.contains("&energy_pid_tracker.baseline,"));
        let production = include_str!("learning_tick.rs")
            .split("mod tests {")
            .next()
            .expect("learning tick production source");
        assert!(
            !production.contains("process_baselines: persisted at shutdown"),
            "periodic commit must not leave process baselines to shutdown"
        );
        let admit = production
            .find("if checkpoint_admitted {")
            .expect("checkpoint admission");
        let snapshot = production
            .find("let baseline_checkpoint = process_baselines.clone();")
            .expect("baseline snapshot at commit");
        let persist_arg = production
            .find("Some(baseline_checkpoint),")
            .expect("live baselines enter the learned-state commit");
        assert!(snapshot > admit);
        assert!(persist_arg > snapshot);
    }

    #[test]
    fn shutdown_learned_checkpoint_carries_the_live_pending_trial() {
        let daemon = include_str!("main.rs");
        let shutdown = daemon
            .split("LearnedState::persist_improved(")
            .nth(1)
            .expect("shutdown learned-state commit")
            .split("shutdown saga decision ledger APCB persist failed")
            .next()
            .expect("shutdown persist precedes the saga checkpoint");
        assert!(
            shutdown.contains("pending_trial_skill.clone(),"),
            "shutdown must conserve the live pending trial instead of writing None"
        );
    }

    #[test]
    fn boot_recovers_pending_trial_wal_without_learned_state() {
        let daemon = include_str!("main.rs");
        let boot = daemon
            .split("let mut restored_trial_skill")
            .nth(1)
            .expect("pending trial restore");
        let load_end = boot
            .find("restore_monitor = RestoreQualityMonitor::new();")
            .expect("learned-state restore ends");
        let wal = boot
            .find("pending_trial_path(is_root)")
            .expect("pending trial WAL fallback");
        assert!(
            wal > load_end,
            "WAL fallback must run even when learned_state does not load"
        );
    }
    use apollo_engine::engine::learning_pipeline::ActionKind;
    use apollo_engine::engine::types::RootAction;
    use chrono::Utc;

    fn trace(action: RootAction, applied: bool) -> PolicyDecisionTrace {
        PolicyDecisionTrace {
            t: Utc::now(),
            cycle: 1,
            intended_action: action,
            decision_reason: DecisionReason::PressureContext,
            applied,
            block_reason: None,
            pressure: 0.72,
            swap_gb: 2.0,
            thrashing: 0.1,
        }
    }

    #[test]
    fn outcome_actions_from_root_actions_preserves_kind_without_prefixing_names() {
        let actions = vec![
            RootAction::throttle(10, "Safari", true, "test", DecisionReason::PressureContext),
            RootAction::freeze(
                20,
                "language_server",
                "test",
                DecisionReason::PressureContext,
            ),
            RootAction::set_memorystatus(30, 10, "test", DecisionReason::PressureContext),
            RootAction::BoostProcess {
                pid: 40,
                name: "Finder".to_string(),
                reason: "latency".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            },
        ];

        let outcome_actions = outcome_actions_from_root_actions(&actions);

        // Was 3 until 2026-09-06: the fixture already carried a BoostProcess
        // and the assertion pinned it being dropped. Three weeks of journal
        // said what that cost — 460 boosts, all confirmed mutations, none of
        // them ever reaching the learner, while the 1535 throttles it did
        // accept mutated nothing.
        assert_eq!(outcome_actions.len(), 4);
        assert_eq!(outcome_actions[0].action_type, ActionKind::Throttle);
        assert_eq!(outcome_actions[0].name.as_deref(), Some("Safari"));
        assert_eq!(outcome_actions[1].action_type, ActionKind::Freeze);
        assert_eq!(outcome_actions[1].name.as_deref(), Some("language_server"));
        assert_eq!(outcome_actions[2].action_type, ActionKind::Memorystatus);
        assert_eq!(outcome_actions[2].pid, 30);
        assert_eq!(outcome_actions[2].name, None);
        assert_eq!(outcome_actions[3].action_type, ActionKind::Boost);
        assert_eq!(outcome_actions[3].pid, 40);
        assert_eq!(outcome_actions[3].name.as_deref(), Some("Finder"));
    }

    /// A cargo test binary is not a workload, whatever the action was.
    #[test]
    fn build_artifacts_never_enter_the_learner() {
        let actions = vec![
            RootAction::BoostProcess {
                pid: 50,
                name: "apollo_engine-ef2b7a8cb4946a25".to_string(),
                reason: "latency".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            },
            RootAction::throttle(
                51,
                "protection_contract-d5843b05a9294572",
                true,
                "test",
                DecisionReason::PressureContext,
            ),
        ];
        assert!(
            outcome_actions_from_root_actions(&actions).is_empty(),
            "two of these were sitting in production experience memory"
        );
    }

    #[test]
    fn outcome_actions_from_applied_traces_ignores_blocked_actions() {
        let exec_outcomes = ExecuteOutcomes {
            audit_traces: vec![
                trace(
                    RootAction::throttle(
                        10,
                        "Safari",
                        true,
                        "test",
                        DecisionReason::PressureContext,
                    ),
                    true,
                ),
                trace(
                    RootAction::freeze(
                        20,
                        "language_server",
                        "test",
                        DecisionReason::PressureContext,
                    ),
                    false,
                ),
                trace(
                    RootAction::set_memorystatus(30, 10, "test", DecisionReason::PressureContext),
                    true,
                ),
            ],
            ..ExecuteOutcomes::default()
        };

        let outcome_actions = outcome_actions_from_applied_traces(&exec_outcomes);

        assert_eq!(outcome_actions.len(), 2);
        assert_eq!(outcome_actions[0].action_type, ActionKind::Throttle);
        assert_eq!(outcome_actions[0].name.as_deref(), Some("Safari"));
        assert_eq!(outcome_actions[1].action_type, ActionKind::Memorystatus);
        assert_eq!(outcome_actions[1].pid, 30);
    }

    #[test]
    fn outcome_action_names_from_applied_traces_ignores_blocked_actions() {
        let exec_outcomes = ExecuteOutcomes {
            audit_traces: vec![
                trace(
                    RootAction::throttle(
                        10,
                        "Safari",
                        true,
                        "test",
                        DecisionReason::PressureContext,
                    ),
                    true,
                ),
                trace(
                    RootAction::freeze(20, "kernel_task", "test", DecisionReason::PressureContext),
                    false,
                ),
                trace(
                    RootAction::set_memorystatus(
                        30,
                        10,
                        "page-hint",
                        DecisionReason::PressureContext,
                    ),
                    true,
                ),
            ],
            ..ExecuteOutcomes::default()
        };

        let names = outcome_action_names_from_applied_traces(&exec_outcomes);

        // Format now sourced from `action_accumulator::outcome_name` — the
        // shared exhaustive-match outcome label. SetMemorystatus has no
        // `name` field on the variant, so the label uses `pid` as the
        // closest identity proxy (see brief).
        assert_eq!(
            names,
            vec![
                "throttle:Safari".to_string(),
                "memstatus:pid:30".to_string()
            ]
        );
    }
}

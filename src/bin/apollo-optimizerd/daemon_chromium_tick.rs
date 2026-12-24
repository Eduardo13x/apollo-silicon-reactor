//! # Daemon Chromium Tick
//!
//! Per-cycle Chromium Renderer Manager update extracted from the daemon main loop.
//! Wave 11 Strangler Fig extraction [Fowler 2004].
//!
//! ## Responsibilities
//! - Prime ChromiumManager context (Markov, pressure, arousal, build-preemption, fluidity)
//! - Refresh CGWindowList visibility every 10 cycles (~5s)
//! - Run `chromium_mgr.update()` to compute freeze/thaw/demotion actions
//! - Publish metrics unconditionally (observability decoupled from actuation)
//! - Execute ChromiumActions when `CHROMIUM_FREEZE_DISABLED = false`
//!
//! ## Ordering invariant
//! Must run AFTER `win_workload_intent` and `arousal_state` are computed for this cycle,
//! and AFTER main-loop freeze decisions (so excluded PIDs are already in `frozen_state`).
//! [NotebookLM peer review — 2026-04-22]

use std::collections::HashSet;
use std::path::Path;

use apollo_engine::engine::chromium_manager::{ChromiumAction, ChromiumManager};
use apollo_engine::engine::continuity::{
    ActionRisk, AuthorityPurpose, ContinuityGuardian, DirectActionTarget,
};
use apollo_engine::engine::daemon_helpers::{
    apply_reversible_background_jetsam, write_frozen_state, ReversibleJetsamOutcome,
};
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
};
use apollo_engine::engine::fluidity::FluidityState;
use apollo_engine::engine::focus_markov::FocusMarkov;
use apollo_engine::engine::lock_ext::LockRecover;
// Switch-4b: SchedulingTier no longer needed — mediator::MachPolicyKind drives dispatch
use apollo_engine::engine::nars_belief::ArousalState;
use apollo_engine::engine::process_classifier::ProcessSnapshot;
use apollo_engine::engine::process_identity::ProcessIdentity;
use apollo_engine::engine::safety::freeze_is_permitted;
use apollo_engine::engine::types::{FreezeSource, FrozenEntry};
use apollo_engine::engine::window_sensor::WorkloadIntent;
use apollo_engine::engine::world_model::{ContextualActionBias, WorldModel};

#[derive(Debug, Default)]
pub struct ChromiumTickOutput {
    pub decision_events: CycleDecisionEvents,
}

fn mach_policy_error_detail(error: &apollo_engine::engine::mediator::BlockReason) -> String {
    use apollo_engine::engine::mediator::BlockReason;
    match error {
        BlockReason::OsError { errno, context } => {
            format!("Mach policy apply failed: errno={errno}; {context}")
        }
        BlockReason::GateRejected { gate } => gate.clone(),
        BlockReason::ProcessProtected { name } => format!("protected process: {name}"),
        BlockReason::IdentityMismatch { pid, .. } => format!("identity mismatch: pid:{pid}"),
        BlockReason::PreconditionViolated { which } => format!("precondition: {which}"),
        BlockReason::BudgetExhausted { budget_kind } => format!("budget: {budget_kind}"),
        BlockReason::NoOpDetected => "already-satisfied: Mach policy".to_string(),
    }
}

fn is_task_port_denial(error: &apollo_engine::engine::mediator::BlockReason) -> bool {
    matches!(
        error,
        apollo_engine::engine::mediator::BlockReason::OsError { errno, context }
            if *errno == libc::EPERM && context.starts_with("task_for_pid failed:")
    )
}

fn chromium_event(
    action: &ChromiumAction,
    cycle: u64,
    outcome: ActuatorDecisionOutcome,
    detail: impl Into<String>,
) -> ActuatorDecisionEvent {
    let (action_key, pid, name) = match action {
        ChromiumAction::DemoteToEcores { pid, name } => {
            ("chromium_ecore:background_renderer", *pid, name.as_str())
        }
        ChromiumAction::DemoteJetsam { pid, name } => {
            ("chromium_jetsam:background_renderer", *pid, name.as_str())
        }
        ChromiumAction::PurgePurgeable { pid, name } => {
            ("chromium_purge:purgeable_renderer", *pid, name.as_str())
        }
        ChromiumAction::FreezeRenderer { pid, name, .. } => {
            ("freeze:chromium_renderer", *pid, name.as_str())
        }
        ChromiumAction::ThawRenderer { pid, name } => {
            ("unfreeze:chromium_renderer", *pid, name.as_str())
        }
    };
    ActuatorDecisionEvent::local(
        action_key,
        format!("{name}:pid:{pid}"),
        cycle,
        outcome,
        "chromium-manager",
        detail,
    )
}

fn chromium_qos_restore_event(
    action: &ChromiumAction,
    cycle: u64,
    result: Result<bool, apollo_engine::engine::mediator::BlockReason>,
) -> ActuatorDecisionEvent {
    let ChromiumAction::ThawRenderer { pid, name } = action else {
        unreachable!("QoS restoration only follows a renderer thaw")
    };
    let (outcome, detail) = match result {
        Ok(false) => (
            ActuatorDecisionOutcome::Reverted,
            "renderer Mach policy restored".to_string(),
        ),
        Ok(true) => (
            ActuatorDecisionOutcome::NoOp,
            "renderer Mach policy already at default".to_string(),
        ),
        Err(apollo_engine::engine::mediator::BlockReason::NoOpDetected) => (
            ActuatorDecisionOutcome::NoOp,
            "already-satisfied: Mach policy".to_string(),
        ),
        Err(error @ apollo_engine::engine::mediator::BlockReason::OsError { .. }) => (
            ActuatorDecisionOutcome::Failed,
            mach_policy_error_detail(&error),
        ),
        Err(error) => (
            ActuatorDecisionOutcome::Blocked,
            mach_policy_error_detail(&error),
        ),
    };
    ActuatorDecisionEvent::local(
        "thread_qos:chromium_recovery",
        format!("{name}:pid:{pid}"),
        cycle,
        outcome,
        "chromium-manager",
        detail,
    )
}

/// True when Apollo should hold off Chromium E-core demotion to protect a live
/// Meet/call: audio is actively flowing AND memory is not in genuine crisis.
/// Above the crisis floor (0.75) RAM placement wins over a smooth call.
/// [2026-06-18 call-safety — scheduler axis]
pub(crate) fn ecore_demote_suppressed_for_call(audio_flowing: bool, pressure_smooth: f32) -> bool {
    audio_flowing && pressure_smooth < 0.75
}

/// The World Model may suppress a soft Chromium action only with mature,
/// strongly-negative evidence. Real memory pressure remains the authority:
/// at/above 0.65 the existing specialist decision always proceeds.
pub(crate) fn contextual_chromium_action_allowed(
    bias: ContextualActionBias,
    pressure_smooth: f32,
) -> bool {
    !pressure_smooth.is_finite()
        || !bias.score.is_finite()
        || pressure_smooth >= 0.65
        || !bias.authoritative
        || bias.score > -0.60
}

fn record_chromium_context(
    state: &SharedState,
    action_key: &'static str,
    bias: ContextualActionBias,
    suppressed: bool,
) {
    if !bias.is_informative() {
        return;
    }
    let mut metrics = state.metrics.lock_recover();
    metrics.metrics.world_model_contextual_chromium_total = metrics
        .metrics
        .world_model_contextual_chromium_total
        .saturating_add(1);
    metrics
        .metrics
        .world_model_contextual_chromium_suppressed_total = metrics
        .metrics
        .world_model_contextual_chromium_suppressed_total
        .saturating_add(u64::from(suppressed));
    metrics.metrics.world_model_contextual_last_action = action_key.to_string();
    metrics.metrics.world_model_contextual_last_bias = bias.score;
    if bias.has_gpu_influence() {
        metrics.metrics.record_gpu_contextual_influence(
            "chromium",
            action_key,
            bias.gpu_context_support,
        );
    }
}

/// Per-cycle Chromium renderer management tick.
///
/// Set `CHROMIUM_FREEZE_DISABLED = false` to re-enable renderer SIGSTOP/SIGCONT.
/// Inventory update and metrics run unconditionally regardless of the flag.
///
/// # Parameters
/// - `chromium_mgr` — ChromiumManager owning renderer state.
/// - `focus_markov` — FocusMarkov for predictive pre-thaw context.
/// - `foreground_app` — Current foreground app name (for Markov + update()).
/// - `foreground_pid` — Current foreground PID (for update()).
/// - `proc_snaps` — Process snapshot slice (CPU%, RSS, name).
/// - `state` — SharedState (metrics, frozen_state, mach_qos).
/// - `win_workload_intent` — Workload intent for build-preemption gate.
/// - `arousal_state` — Global arousal level (thresholds adapt to system stress).
/// - `fluidity_state` — Fluidity state (window-op + launch gates).
/// - `pressure_smooth` — Smoothed memory pressure [0,1].
/// - `memory_pressure_at_freeze` — Raw pressure at freeze time (stored in FrozenEntry).
/// - `cycle_count` — Current cycle number (CGWindowList refresh rate gate).
/// - `swap_velocity_bps` — Kalman-smoothed swap I/O velocity (bytes/sec) from
///   `signal_digest.swap_velocity_smooth`. Drives anticipatory E-core demotion of
///   invisible fg-browser tabs before pressure peaks.
#[allow(clippy::too_many_arguments)]
pub fn run_chromium_tick(
    chromium_mgr: &mut ChromiumManager,
    focus_markov: &FocusMarkov,
    foreground_app: Option<&str>,
    foreground_pid: Option<u32>,
    proc_snaps: &[ProcessSnapshot],
    state: &SharedState,
    frozen_state_path: &Path,
    win_workload_intent: WorkloadIntent,
    arousal_state: &ArousalState,
    fluidity_state: &FluidityState,
    pressure_smooth: f32,
    memory_pressure_at_freeze: f64,
    cycle_count: u64,
    swap_velocity_bps: f32,
    thrashing_score: f64,
    media_active: bool,
    build_active: bool,
    call_in_progress: bool,
    llm_active: bool,
    external_4k_attached: bool,
    world_model: &WorldModel,
    workload: &str,
    continuity_guardian: &mut ContinuityGuardian,
    wake_profile: &mut Option<super::daemon_wake_handler::WakeProfile>,
    caps: &apollo_engine::engine::types::CapabilityReport,
    journal_path: &std::path::Path,
    dry_run: bool,
    saga_authority: Option<&crate::daemon_durable_unfreeze::SagaAuthority>,
) -> ChromiumTickOutput {
    let mut output = ChromiumTickOutput::default();
    // Step 2 (2026-05-11): conditional SIGSTOP enablement on crisis only.
    // Historical context (commit 712b927, Apr 21): SIGSTOP on chromium renderers
    // caused Brave IPC timeouts / beachballs. Kept globally disabled.
    // Step 2 reframes as "emergency-only": SIGSTOP fires only when memory is
    // genuinely tight (pressure ≥ 0.75 OR thrashing ≥ 10k). All other safety
    // gates (visibility, MAX_FREEZE_RATIO, assertion check, inet sockets,
    // NEW_RENDERER_GRACE) remain active. The pressure-floor (Step 1)
    // DemoteToEcores + PurgePurgeable continue to run unconditionally at
    // pressure ≥ 0.55, providing the soft escalation.
    //
    // Thrashing escalation (2026-05-11 evening): user reported swap saturation
    // at pressure ≈ 0.62 (below the 0.75 gate) — Apollo paralyzed while system
    // crawled. Compressor 0.77, thrashing 94k (9× crisis threshold), swap 88%.
    // Pressure-smooth alone misses sticky-swap states where the kernel has
    // already swapped out hot pages and pressure relaxes. Thrashing >10k is an
    // independent flow-crisis signal that justifies SIGSTOP on its own.
    // Workload-aware threshold relaxation. Priority strict-max — NOT additive,
    // because compounding gates (call+build+media → 0.40 SIGSTOP floor) would
    // breach the freeze_protected invariant Apollo trusts elsewhere. The chain
    // chooses ONE regime per cycle.
    //
    //   call_in_progress : strictest. Codec needs RAM+bandwidth, beachball =
    //                      unacceptable. Lower gate → more aggressive on
    //                      invisible browser tabs. freeze_protected still
    //                      vetoes SIGSTOP downstream, so effect is via
    //                      DemoteToEcores + PurgePurgeable only.
    //   build_active      : 2-4 GB rustc heap imminent. Preempt invisible tabs
    //                      BEFORE rustc spikes — Nygard 2018 bulkheading.
    //   media_active      : 4K decode + audio buffer compete with background
    //                      tabs. Same logic as commits 0f2c99c/8ab7d28.
    //   default           : crisis-only.
    //
    // CGWindowList visibility gate (chromium_manager.rs:919) ensures
    // foreground/visible tabs are NEVER demoted/frozen regardless of regime.
    // 2026-05-13 FINAL: SIGSTOP path PERMANENTLY DISABLED for chromium
    // renderers. User confirmed (multiple report cycles in this session)
    // that ANY threshold tuning still produces "tabs frozen, won't
    // resume, eventually crashed" — the historical regression that
    // motivated commit 712b927 (2026-04-17 permanent disable).
    //
    // Root cause is architectural per NotebookLM institutional memory:
    //   Brave's main process retries IPC to frozen renderers with no
    //   way for Apollo to intercept the timeout. The browser's own
    //   watchdog kills the tab before SIGCONT can land. No threshold
    //   makes this safe.
    //
    // Step 1 paths (DemoteToEcores + PurgePurgeable) remain ACTIVE —
    // they are scheduling/RAM hints, not freezes, and have no IPC
    // interaction risk. jetsam BACKGROUND demote under survival mode
    // (commit 59b449d) still handles real OOM via kernel-managed
    // discard. Maintenance Purge Gate (commit 41cf1161) cleans
    // pre-emptively at moderate pressure to prevent reaching the
    // crisis zone where Step 2 used to fire.
    //
    // Gate values below are kept (as comment) for future reference
    // if a non-SIGSTOP "freeze" mechanism becomes available (e.g.,
    // browser cooperation via CDP, Accessibility API).
    let _regime_history = (
        ("call", 0.55, 25_000.0),
        ("llm", 0.60, 30_000.0),
        ("media", 0.60, 30_000.0),
        ("build", 0.65, 35_000.0),
        ("external_4k", 0.65, 35_000.0),
        ("default", 0.75, 50_000.0),
    );
    let _ = (
        call_in_progress,
        llm_active,
        media_active,
        build_active,
        external_4k_attached,
    );
    // Effective: chromium SIGSTOP unconditionally disabled.
    let (pressure_gate, thrashing_gate, regime): (f64, f64, &str) =
        (f64::INFINITY, f64::INFINITY, "disabled");
    // Surface regime for observability — silent regression to "default"
    // under crisis would otherwise be invisible.
    {
        let mut m = state.metrics.lock_recover();
        if m.metrics.chromium_gate_regime != regime {
            m.metrics.chromium_gate_regime = regime.to_string();
        }
    }
    // Never rely on comparisons with infinity to disable a capability:
    // NaN and +infinity would otherwise reopen this branch.
    let chromium_freeze_disabled = regime == "disabled"
        || (pressure_smooth < pressure_gate as f32
            && memory_pressure_at_freeze < pressure_gate
            && thrashing_score < thrashing_gate);

    // Context setters prime thresholds used by update()'s freeze logic.
    // Run unconditionally so state is warm when CHROMIUM_FREEZE_DISABLED is set to false.
    {
        let preds: Vec<(String, f64, f64)> = focus_markov
            .predict_top_n(foreground_app.unwrap_or(""), 5)
            .into_iter()
            .map(|p| (p.app_name, p.probability, p.avg_dwell_secs))
            .collect();
        let elapsed = focus_markov.elapsed_dwell_secs();
        chromium_mgr.set_markov_context(&preds, elapsed);
    }
    chromium_mgr.set_pressure_context(pressure_smooth);
    chromium_mgr.set_arousal_context(arousal_state.level);
    chromium_mgr.set_build_preemption(win_workload_intent == WorkloadIntent::BuildSession);
    chromium_mgr.set_velocity_context(swap_velocity_bps);
    chromium_mgr.set_fluidity_context(
        fluidity_state.window_op_active(),
        fluidity_state.launch_active,
    );
    // Step 2 (2026-05-11): hard-disable freeze emit when pressure is low,
    // so chromium_manager doesn't optimistically mark info.frozen for
    // actions the daemon-side gate would block.
    chromium_mgr.set_freeze_globally_disabled(chromium_freeze_disabled);

    // F3: CGWindowList visibility gate — refresh at most every 10 cycles (~5s).
    // Syscall costs ~1-3ms; window ownership rarely changes faster than that.
    if cycle_count.is_multiple_of(10) {
        let visible = apollo_engine::engine::cg_window::visible_pids();
        chromium_mgr.set_visible_pids(visible);
    }

    super::daemon_wake_handler::mark(wake_profile, "chromium_gate");
    let main_frozen_set: HashSet<u32> = state.frozen_state.lock_recover().keys().copied().collect();
    let proc_list: Vec<(u32, &str, f32, u64)> = proc_snaps
        .iter()
        .map(|p| (p.pid, p.name.as_str(), p.cpu_percent, p.rss_bytes))
        .collect();

    // The only consumer of per-PID power assertions was the disabled
    // freeze/jetsam pass. Never wait for it or substitute an empty PID set.
    let chromium_actions = chromium_mgr.update_without_freeze(
        &proc_list,
        foreground_pid,
        foreground_app,
        &main_frozen_set,
    );
    super::daemon_wake_handler::mark(wake_profile, "renderer_update");

    // Call/media safety (2026-06-18): E-core demotion moves a Chromium renderer
    // onto the slow efficiency cores. Meet's GPU / audio / WebRTC helper
    // processes have no window, so the visibility gate reads them as
    // "background" — demoting them mid-call slows video encode/decode and
    // glitches audio. While audio is actively flowing, hold the demotion off.
    // Survival escape: a genuine memory crisis (pressure >= 0.75, the same
    // floor the SIGSTOP path uses) still demotes — RAM placement then matters
    // more than a smooth call. Fresh CoreAudio probe (not the stale pmset
    // flag) — but unlike the network gate, this is harmless if it over-fires
    // (skipping a scheduling hint never strangles anything).
    let audio_flowing = apollo_engine::engine::coreaudio_active::is_audio_running_somewhere();
    let demote_unsafe_for_call = ecore_demote_suppressed_for_call(audio_flowing, pressure_smooth);

    // Query only when the specialist emitted the corresponding action. Both
    // searches are bounded and remain off the idle path.
    let ecore_bias = if chromium_actions
        .iter()
        .any(|action| matches!(action, ChromiumAction::DemoteToEcores { .. }))
    {
        world_model.contextual_action_bias("chromium_ecore:background_renderer", workload)
    } else {
        ContextualActionBias::default()
    };
    let purge_bias = if chromium_actions
        .iter()
        .any(|action| matches!(action, ChromiumAction::PurgePurgeable { .. }))
    {
        world_model.contextual_action_bias("chromium_purge:purgeable_renderer", workload)
    } else {
        ContextualActionBias::default()
    };
    let jetsam_bias = if chromium_actions
        .iter()
        .any(|action| matches!(action, ChromiumAction::DemoteJetsam { .. }))
    {
        world_model.contextual_action_bias("chromium_jetsam:background_renderer", workload)
    } else {
        ContextualActionBias::default()
    };

    // Non-SIGSTOP actions retain their normal gates. Background scheduling is
    // a Mach policy request, not proof of physical E-core residence.
    for action in &chromium_actions {
        match action {
            ChromiumAction::DemoteToEcores { pid, name } => {
                if demote_unsafe_for_call {
                    chromium_mgr.confirm_ecore_demotion(*pid, false);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        ActuatorDecisionOutcome::Blocked,
                        "active audio call",
                    ));
                    tracing::debug!(
                        pid = pid,
                        name = name.as_str(),
                        "chromium: E-core demotion suppressed (audio active — protect Meet)"
                    );
                    continue;
                }
                // An earlier sibling in this batch may have opened the cooldown.
                if chromium_mgr.ecore_permission_cooling_down(
                    ChromiumManager::browser_name(name),
                    std::time::Instant::now(),
                ) {
                    chromium_mgr.confirm_ecore_demotion(*pid, false);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        ActuatorDecisionOutcome::Blocked,
                        "chromium-task-port-permission-cooldown",
                    ));
                    continue;
                }
                let allowed = contextual_chromium_action_allowed(ecore_bias, pressure_smooth);
                record_chromium_context(
                    state,
                    "chromium_ecore:background_renderer",
                    ecore_bias,
                    !allowed,
                );
                if !allowed {
                    chromium_mgr.confirm_ecore_demotion(*pid, false);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        ActuatorDecisionOutcome::Vetoed,
                        "mature negative contextual evidence",
                    ));
                    continue;
                }
                tracing::debug!(
                    pid = pid,
                    name = name.as_str(),
                    "chromium: E-core demotion for background renderer"
                );
                let Some(identity) = ProcessIdentity::from_pid(*pid).filter(|identity| {
                    identity.matches_exact(Some(name), identity.start_sec, identity.start_usec)
                }) else {
                    chromium_mgr.confirm_ecore_demotion(*pid, false);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        ActuatorDecisionOutcome::Blocked,
                        "stale process identity",
                    ));
                    continue;
                };
                if let Err(blocker) = continuity_guardian.authorize_direct_effect(
                    ActionRisk::SoftReversible,
                    DirectActionTarget {
                        pid: *pid,
                        start_sec: identity.start_sec,
                        start_usec: identity.start_usec,
                    },
                    AuthorityPurpose::Normal,
                ) {
                    chromium_mgr.confirm_ecore_demotion(*pid, false);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        ActuatorDecisionOutcome::Blocked,
                        format!("continuity-guardian:{}", blocker.as_str()),
                    ));
                    continue;
                }
                // RAM Switch-4 (2026-06-03): route chromium E-core demotion
                // through MachPolicyEffector. Mediator chokepoint accounts
                // for the dispatch via mediator_blocks/postcondition counters
                // when applicable. The effector internally locks the manager
                // once; no outer guard needed at this site.
                let effector = apollo_engine::engine::mediator::MachPolicyEffector::new(
                    state.mach_qos.clone(),
                );
                let eff = apollo_engine::engine::mediator::Effect::SetMachPolicy {
                    pid: *pid,
                    start_sec: identity.start_sec,
                    policy: apollo_engine::engine::mediator::MachPolicyKind::Background,
                };
                let pre = apollo_engine::engine::mediator::PreCondition {
                    pid_identity: Some((*pid, identity.start_sec, identity.start_usec)),
                    require_not_protected: true,
                    ..apollo_engine::engine::mediator::PreCondition::default()
                };
                let result = apollo_engine::engine::mediator::mediate(&eff, &pre, &effector);
                if result.as_ref().is_err_and(is_task_port_denial) {
                    chromium_mgr.note_ecore_task_port_denial(name, std::time::Instant::now());
                }
                let confirmed = result.as_ref().is_ok_and(|receipt| {
                    receipt.after.mach_policy
                        == Some(apollo_engine::engine::mediator::MachPolicyKind::Background)
                });
                chromium_mgr.confirm_ecore_demotion(*pid, confirmed);
                let event_outcome = match &result {
                    Ok(receipt) if confirmed && receipt.no_op => ActuatorDecisionOutcome::NoOp,
                    Ok(_) if confirmed => ActuatorDecisionOutcome::Applied,
                    Err(apollo_engine::engine::mediator::BlockReason::OsError { .. }) => {
                        ActuatorDecisionOutcome::Failed
                    }
                    Err(apollo_engine::engine::mediator::BlockReason::NoOpDetected) => {
                        ActuatorDecisionOutcome::NoOp
                    }
                    Err(_) => ActuatorDecisionOutcome::Blocked,
                    Ok(_) => ActuatorDecisionOutcome::Failed,
                };
                let detail = match &result {
                    Err(error) => mach_policy_error_detail(error),
                    Ok(_) if event_outcome == ActuatorDecisionOutcome::Failed => {
                        "Mach policy apply failed".to_string()
                    }
                    Ok(_) => "Mach policy receipt".to_string(),
                };
                output.decision_events.push(chromium_event(
                    action,
                    cycle_count,
                    event_outcome,
                    detail,
                ));
                if confirmed {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.chromium_ecore_demotions_total = metrics
                        .metrics
                        .chromium_ecore_demotions_total
                        .saturating_add(1);
                }
                if let Err(error) = result {
                    tracing::debug!(
                        pid,
                        name = name.as_str(),
                        error = ?error,
                        "chromium: E-core demotion not confirmed"
                    );
                }
            }
            ChromiumAction::DemoteJetsam { pid, name } => {
                let allowed = contextual_chromium_action_allowed(jetsam_bias, pressure_smooth);
                record_chromium_context(
                    state,
                    "chromium_jetsam:background_renderer",
                    jetsam_bias,
                    !allowed,
                );
                if !allowed {
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        ActuatorDecisionOutcome::Vetoed,
                        "mature negative contextual evidence",
                    ));
                    continue;
                }
                const OWNER: &str = "chromium visible background: jetsam BACKGROUND";
                const TTL: std::time::Duration = std::time::Duration::from_secs(30);
                match apply_reversible_background_jetsam(
                    *pid,
                    Some(name),
                    TTL,
                    OWNER,
                    continuity_guardian,
                ) {
                    Ok(ReversibleJetsamOutcome::Applied) => {
                        output.decision_events.push(chromium_event(
                            action,
                            cycle_count,
                            ActuatorDecisionOutcome::Applied,
                            "temporary jetsam demotion applied",
                        ));
                        state
                            .metrics
                            .lock_recover()
                            .metrics
                            .chromium_jetsam_demotions_total += 1;
                        tracing::debug!(
                            pid,
                            name = name.as_str(),
                            "chromium: temporary reversible Jetsam demotion applied"
                        );
                    }
                    Ok(ReversibleJetsamOutcome::Refreshed | ReversibleJetsamOutcome::Unchanged) => {
                        output.decision_events.push(chromium_event(
                            action,
                            cycle_count,
                            ActuatorDecisionOutcome::NoOp,
                            "existing jetsam lease retained",
                        ));
                    }
                    Ok(ReversibleJetsamOutcome::Stale) => {
                        output.decision_events.push(chromium_event(
                            action,
                            cycle_count,
                            ActuatorDecisionOutcome::Blocked,
                            "stale process identity",
                        ));
                    }
                    Err(error) => {
                        output.decision_events.push(chromium_event(
                            action,
                            cycle_count,
                            ActuatorDecisionOutcome::Failed,
                            error.clone(),
                        ));
                        tracing::debug!(
                            pid,
                            name = name.as_str(),
                            error = error.as_str(),
                            "chromium: reversible Jetsam demotion skipped"
                        );
                    }
                }
            }
            ChromiumAction::PurgePurgeable { pid, name } => {
                let allowed = contextual_chromium_action_allowed(purge_bias, pressure_smooth);
                record_chromium_context(
                    state,
                    "chromium_purge:purgeable_renderer",
                    purge_bias,
                    !allowed,
                );
                if !allowed {
                    chromium_mgr.confirm_purge_observation(*pid, false);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        ActuatorDecisionOutcome::Vetoed,
                        "mature negative contextual evidence",
                    ));
                    continue;
                }
                let Some(identity) = ProcessIdentity::from_pid(*pid).filter(|identity| {
                    identity.matches_exact(Some(name), identity.start_sec, identity.start_usec)
                }) else {
                    chromium_mgr.confirm_purge_observation(*pid, false);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        ActuatorDecisionOutcome::Blocked,
                        "stale process identity",
                    ));
                    continue;
                };
                if let Err(blocker) = continuity_guardian.authorize_direct_effect(
                    ActionRisk::SoftReversible,
                    DirectActionTarget {
                        pid: *pid,
                        start_sec: identity.start_sec,
                        start_usec: identity.start_usec,
                    },
                    AuthorityPurpose::Normal,
                ) {
                    chromium_mgr.confirm_purge_observation(*pid, false);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        ActuatorDecisionOutcome::Blocked,
                        format!("continuity-guardian:{}", blocker.as_str()),
                    ));
                    continue;
                }
                // RAM Switch-5 (2026-06-03): route through PurgeableEffector
                // via mediator chokepoint. The effector internally walks
                // purgeable VM regions and issues madvise; the no_op signal
                // counts hits against the NLM-confirmed Brave Renderer
                // pressure_no_change pattern (corpus 2026-05-30).
                //
                // Region-count plumbing through the Receipt is deferred so
                // we avoid double-walking. The log line below loses the
                // exact region count; the mediator counters
                // (mediator_noop_writes_total) are the new ground truth.
                let effector = apollo_engine::engine::mediator::PurgeableEffector;
                let eff = apollo_engine::engine::mediator::Effect::PurgeHint {
                    pid: *pid,
                    start_sec: identity.start_sec,
                    target_bytes: 0,
                };
                let pre = apollo_engine::engine::mediator::PreCondition {
                    pid_identity: Some((*pid, identity.start_sec, identity.start_usec)),
                    require_not_protected: true,
                    ..apollo_engine::engine::mediator::PreCondition::default()
                };
                let receipt = apollo_engine::engine::mediator::mediate(&eff, &pre, &effector);
                let purged: u32 = match &receipt {
                    Ok(r) if !r.no_op => 1, // 1 = "at least one region purged"
                    _ => 0,
                };
                let purge_noop = receipt.as_ref().is_ok_and(|result| result.no_op);
                output.decision_events.push(chromium_event(
                    action,
                    cycle_count,
                    match &receipt {
                        Ok(result) if result.no_op => ActuatorDecisionOutcome::NoOp,
                        Ok(_) if purged > 0 => ActuatorDecisionOutcome::Applied,
                        _ => ActuatorDecisionOutcome::Failed,
                    },
                    receipt
                        .as_ref()
                        .err()
                        .map(|error| format!("{error:?}"))
                        .unwrap_or_else(|| format!("regions_purged={purged}")),
                ));
                chromium_mgr.confirm_purge_observation(*pid, purged > 0);
                {
                    let mut metrics = state.metrics.lock_recover();
                    if purged > 0 {
                        metrics.metrics.chromium_purge_hints_total =
                            metrics.metrics.chromium_purge_hints_total.saturating_add(1);
                    } else if purge_noop {
                        metrics.metrics.chromium_purge_noops_total =
                            metrics.metrics.chromium_purge_noops_total.saturating_add(1);
                    }
                }
                tracing::debug!(
                    pid = pid,
                    name = name.as_str(),
                    regions_purged = purged,
                    "chromium: velocity-anticipatory purgeable hint"
                );
            }
            _ => {} // SIGSTOP-related actions handled in the gated block below.
        }
    }

    let mut frozen_state_changed = false;
    if !chromium_freeze_disabled {
        for action in &chromium_actions {
            match action {
                ChromiumAction::FreezeRenderer {
                    pid,
                    name,
                    estimated_mb,
                } => {
                    if let Some(reason) = apollo_engine::engine::mediator::NEW_FREEZE_BLOCKER {
                        chromium_mgr.confirm_freeze(*pid, false);
                        output.decision_events.push(chromium_event(
                            action,
                            cycle_count,
                            ActuatorDecisionOutcome::Blocked,
                            reason,
                        ));
                        continue;
                    }
                    let Some(identity) = ProcessIdentity::from_pid(*pid).filter(|identity| {
                        identity.matches_exact(Some(name), identity.start_sec, identity.start_usec)
                    }) else {
                        chromium_mgr.confirm_freeze(*pid, false);
                        output.decision_events.push(chromium_event(
                            action,
                            cycle_count,
                            ActuatorDecisionOutcome::Blocked,
                            "stale process identity",
                        ));
                        continue;
                    };
                    tracing::info!(
                        pid = pid,
                        name = name.as_str(),
                        estimated_mb = estimated_mb,
                        "chromium: freezing idle renderer"
                    );
                    if freeze_is_permitted(name, &[], None).is_err() {
                        chromium_mgr.confirm_freeze(*pid, false);
                        output.decision_events.push(chromium_event(
                            action,
                            cycle_count,
                            ActuatorDecisionOutcome::Blocked,
                            "freeze-not-permitted",
                        ));
                        continue;
                    }
                    // CognitiveCore is the unique freeze producer. This tick
                    // runs after planning, so it cannot nominate a new freeze.
                    // Dispatch owns any certified FreezeProcess later in the cycle.
                    let _ = ChromiumManager::freeze_renderer(&identity);
                    let already_frozen = state.frozen_state.lock_recover().contains_key(pid);
                    chromium_mgr.confirm_freeze(*pid, already_frozen);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        if already_frozen {
                            ActuatorDecisionOutcome::Applied
                        } else {
                            ActuatorDecisionOutcome::Blocked
                        },
                        if already_frozen {
                            "already frozen by certified dispatch"
                        } else {
                            "CognitiveCore is the unique freeze producer"
                        },
                    ));
                    if already_frozen {
                        let mut fs = state.frozen_state.lock_recover();
                        if let std::collections::hash_map::Entry::Vacant(slot) = fs.entry(*pid) {
                            slot.insert(FrozenEntry {
                                frozen_at: chrono::Utc::now(),
                                source: FreezeSource::ChromiumManager,
                                pressure_at_freeze: memory_pressure_at_freeze,
                                process_name: Some(name.clone()),
                                start_sec: identity.start_sec,
                                start_usec: Some(identity.start_usec),
                                original_jetsam_priority: None,
                            });
                            frozen_state_changed = true;
                        }
                    }
                }
                ChromiumAction::ThawRenderer { pid, name } => {
                    let entry = state.frozen_state.lock_recover().get(pid).cloned();
                    let Some(identity) = entry.as_ref().and_then(|entry| {
                        apollo_engine::engine::daemon_helpers::frozen_process_identity(*pid, entry)
                    }) else {
                        let stale = entry.as_ref().is_none_or(|e| {
                            apollo_engine::engine::daemon_helpers::frozen_birth_definitively_stale(
                                *pid,
                                e.start_sec,
                                e.start_usec,
                            )
                        });
                        chromium_mgr.confirm_thaw(*pid, stale);
                        output.decision_events.push(chromium_event(
                            action,
                            cycle_count,
                            ActuatorDecisionOutcome::Blocked,
                            "stale process identity",
                        ));
                        continue;
                    };
                    if let Err(blocker) = continuity_guardian.authorize_direct_effect(
                        ActionRisk::Restorative,
                        DirectActionTarget {
                            pid: *pid,
                            start_sec: identity.start_sec,
                            start_usec: identity.start_usec,
                        },
                        AuthorityPurpose::Restore,
                    ) {
                        output.decision_events.push(chromium_event(
                            action,
                            cycle_count,
                            ActuatorDecisionOutcome::Blocked,
                            format!("continuity-guardian:{}", blocker.as_str()),
                        ));
                        continue;
                    }
                    tracing::info!(
                        pid = pid,
                        name = name.as_str(),
                        "chromium: thawing renderer (became active)"
                    );
                    let entries = std::collections::HashMap::from([(
                        *pid,
                        entry.clone().expect("frozen chromium entry"),
                    )]);
                    let outcome = crate::daemon_durable_unfreeze::unfreeze_entries(
                        &entries,
                        state,
                        caps,
                        journal_path,
                        dry_run,
                        continuity_guardian,
                        saga_authority,
                    );
                    let ok = outcome.applied_pids.contains(pid);
                    if ok || outcome.stale_pids.contains(pid) {
                        state.frozen_state.lock_recover().remove(pid);
                    }
                    chromium_mgr.confirm_thaw(*pid, ok);
                    output.decision_events.push(chromium_event(
                        action,
                        cycle_count,
                        if ok {
                            ActuatorDecisionOutcome::Reverted
                        } else {
                            ActuatorDecisionOutcome::Failed
                        },
                        if ok {
                            "renderer SIGCONT"
                        } else {
                            "renderer SIGCONT failed"
                        },
                    ));
                    if ok {
                        // Restore Mach scheduling to Normal (P-cores) so renderer resumes fast.
                        // Switch-4b (2026-06-03): route through MachPolicyEffector.
                        let mach_effector =
                            apollo_engine::engine::mediator::MachPolicyEffector::new(
                                state.mach_qos.clone(),
                            );
                        let mach_eff = apollo_engine::engine::mediator::Effect::SetMachPolicy {
                            pid: *pid,
                            start_sec: identity.start_sec,
                            policy: apollo_engine::engine::mediator::MachPolicyKind::Default,
                        };
                        let qos_result = apollo_engine::engine::mediator::mediate(
                            &mach_eff,
                            &apollo_engine::engine::mediator::PreCondition {
                                pid_identity: Some((*pid, identity.start_sec, identity.start_usec)),
                                ..apollo_engine::engine::mediator::PreCondition::default()
                            },
                            &mach_effector,
                        )
                        .map(|receipt| receipt.no_op);
                        output.decision_events.push(chromium_qos_restore_event(
                            action,
                            cycle_count,
                            qos_result,
                        ));
                        frozen_state_changed |=
                            state.frozen_state.lock_recover().remove(pid).is_some();
                        // NARS belief update: observe whether renderer survived freeze.
                        // [Pei Wang 2013] Revision rule accumulates evidence over time.
                        let alive = proc_snaps.iter().any(|p| p.pid == *pid);
                        chromium_mgr.observe_freeze_outcome(
                            name.as_str(),
                            alive,
                            if alive { 0.3 } else { 0.8 },
                        );
                    } else {
                        let ChromiumAction::ThawRenderer { pid, name } = action else {
                            unreachable!()
                        };
                        output.decision_events.push(ActuatorDecisionEvent::local(
                            "thread_qos:chromium_recovery",
                            format!("{name}:pid:{pid}"),
                            cycle_count,
                            ActuatorDecisionOutcome::Blocked,
                            "chromium-manager",
                            "Mach policy restore skipped because SIGCONT failed",
                        ));
                    }
                }
                ChromiumAction::DemoteToEcores { .. }
                | ChromiumAction::DemoteJetsam { .. }
                | ChromiumAction::PurgePurgeable { .. } => {
                    // Already handled in the unconditional block above.
                }
            }
        }
    }

    if frozen_state_changed {
        let frozen_state = state.frozen_state.lock_recover();
        write_frozen_state(frozen_state_path, &frozen_state);
    }

    // Publish after syscall confirmation so telemetry never exposes the
    // optimistic pre-actuation state from ChromiumManager::update().
    {
        let cm = chromium_mgr.metrics();
        let mut m = state.metrics.lock_recover();
        m.metrics.chromium_renderers_total = cm.total_renderers;
        m.metrics.chromium_renderers_frozen = cm.frozen_renderers;
        m.metrics.chromium_renderers_ecore = cm.ecore_renderers;
        m.metrics.chromium_freed_mb = cm.estimated_freed_mb;
        m.metrics.chromium_browsers_managed = cm.browsers_managed;
    }
    output
}

#[cfg(test)]
mod tests {
    #[test]
    fn mach_denial_preserves_errno_target_and_capability_block() {
        use apollo_engine::engine::{
            actuation_metrics::ActuationMetrics, decision_ledger::CycleDecisionEvents,
            mediator::BlockReason,
        };
        let error = BlockReason::OsError {
            errno: libc::EPERM,
            context: "task_for_pid failed: kern_return=5".into(),
        };
        assert!(super::is_task_port_denial(&error));
        assert!(!super::is_task_port_denial(&BlockReason::OsError {
            errno: libc::EPERM,
            context: "task_policy_set failed: kern_return=5".into(),
        }));
        assert!(!super::is_task_port_denial(&BlockReason::OsError {
            errno: libc::ESRCH,
            context: "task_for_pid failed: kern_return=4".into(),
        }));
        let mut events = CycleDecisionEvents::default();
        events.push(super::chromium_event(
            &ChromiumAction::DemoteToEcores {
                pid: 42,
                name: "renderer".into(),
            },
            1,
            ActuatorDecisionOutcome::Failed,
            super::mach_policy_error_detail(&error),
        ));
        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(1, &events);
        assert_eq!(metrics.failed_by_reason.permission, 1);
        assert_eq!(metrics.last_execution_failure.errno, Some(libc::EPERM));
        assert_eq!(metrics.last_execution_failure.target, "renderer:pid:42");
        assert!(metrics
            .last_execution_failure
            .error
            .contains("kern_return=5"));
        let blocked = BlockReason::GateRejected {
            gate: "unsupported-actuator:mach-task-access".into(),
        };
        assert!(!super::is_task_port_denial(&blocked));
        assert_eq!(
            super::mach_policy_error_detail(&blocked),
            "unsupported-actuator:mach-task-access"
        );
    }

    use super::{
        chromium_event, chromium_qos_restore_event, contextual_chromium_action_allowed,
        ecore_demote_suppressed_for_call,
    };
    use apollo_engine::engine::chromium_manager::ChromiumAction;
    use apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome;
    use apollo_engine::engine::world_model::ContextualActionBias;

    #[test]
    fn ecore_demote_protects_call_unless_crisis() {
        // Audio flowing + non-crisis pressure → suppress demotion (protect Meet).
        assert!(ecore_demote_suppressed_for_call(true, 0.50));
        assert!(ecore_demote_suppressed_for_call(true, 0.74));
        // Survival escape: at/above the crisis floor, demote anyway.
        assert!(!ecore_demote_suppressed_for_call(true, 0.75));
        assert!(!ecore_demote_suppressed_for_call(true, 0.90));
        // No audio → never suppressed (normal behavior).
        assert!(!ecore_demote_suppressed_for_call(false, 0.50));
    }

    #[test]
    fn chromium_context_requires_mature_negative_evidence_and_yields_to_pressure() {
        let preliminary_negative = ContextualActionBias {
            score: -1.0,
            episodic_observations: 8,
            authoritative: false,
            ..ContextualActionBias::default()
        };
        let mature_negative = ContextualActionBias {
            score: -0.80,
            model_observations: 20,
            authoritative: true,
            ..ContextualActionBias::default()
        };
        let mature_positive = ContextualActionBias {
            score: 0.80,
            model_observations: 20,
            authoritative: true,
            ..ContextualActionBias::default()
        };

        assert!(contextual_chromium_action_allowed(
            preliminary_negative,
            0.30
        ));
        assert!(!contextual_chromium_action_allowed(mature_negative, 0.30));
        assert!(contextual_chromium_action_allowed(mature_negative, 0.65));
        assert!(contextual_chromium_action_allowed(mature_positive, 0.30));
        assert!(contextual_chromium_action_allowed(
            mature_negative,
            f32::NAN
        ));
        assert!(contextual_chromium_action_allowed(
            ContextualActionBias {
                score: f64::NAN,
                ..mature_negative
            },
            0.30
        ));
    }

    #[test]
    fn chromium_side_channel_event_keeps_pid_and_exact_family() {
        let event = chromium_event(
            &ChromiumAction::DemoteToEcores {
                pid: 42,
                name: "Brave Browser Helper (Renderer)".to_string(),
            },
            12,
            ActuatorDecisionOutcome::Applied,
            "confirmed",
        );

        assert_eq!(
            event.proposal.action_key,
            "chromium_ecore:background_renderer"
        );
        assert!(event.proposal.target.contains("pid:42"));
        assert_eq!(event.proposal.proposed_cycle, 12);
    }

    #[test]
    fn chromium_thaw_audits_sigcont_and_qos_restore_separately() {
        let action = ChromiumAction::ThawRenderer {
            pid: 42,
            name: "Brave Renderer".to_string(),
        };

        let reverted = chromium_qos_restore_event(&action, 12, Ok(false));
        let noop = chromium_qos_restore_event(&action, 12, Ok(true));
        let failed = chromium_qos_restore_event(
            &action,
            12,
            Err(apollo_engine::engine::mediator::BlockReason::OsError {
                errno: libc::EPERM,
                context: "task_for_pid failed: kern_return=5".into(),
            }),
        );
        let blocked = chromium_qos_restore_event(
            &action,
            12,
            Err(apollo_engine::engine::mediator::BlockReason::GateRejected {
                gate: "unsupported-actuator:mach-task-access".into(),
            }),
        );

        assert_eq!(reverted.proposal.action_key, "thread_qos:chromium_recovery");
        assert_eq!(reverted.outcome, ActuatorDecisionOutcome::Reverted);
        assert_eq!(noop.outcome, ActuatorDecisionOutcome::NoOp);
        assert_eq!(failed.outcome, ActuatorDecisionOutcome::Failed);
        assert!(failed.detail.contains("failed"));
        assert_eq!(blocked.outcome, ActuatorDecisionOutcome::Blocked);
        assert_eq!(blocked.detail, "unsupported-actuator:mach-task-access");
        let mut events = apollo_engine::engine::decision_ledger::CycleDecisionEvents::default();
        events.push(blocked);
        let mut metrics = apollo_engine::engine::actuation_metrics::ActuationMetrics::default();
        metrics.record_cycle(12, &events);
        assert_eq!(metrics.failed_execution, 0);
        assert_eq!(metrics.blocked_by_reason.unsupported_actuator, 1);
        assert!(failed.proposal.target.contains("pid:42"));
    }
}

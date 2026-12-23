//! # Daemon Feature Gates
//!
//! Cohesive home for macOS-specific per-cycle feature blocks extracted from
//! `apollo-optimizerd`'s hot loop during the V1.1.0 Strangler Fig pass
//! [Fowler 2004].
//!
//! The five features share a common shape — read some cycle-local signals,
//! make a per-PID decision, push the result into `mach_qos`/Spotlight — but
//! are functionally independent of each other. Keeping them side-by-side here
//! makes their invariants easy to audit:
//!
//! - **F1 LLM Inference Mode**: detect ollama/llama.cpp/MLX/LM Studio and
//!   toggle Spotlight + emit a pressure boost.
//! - **F3 RT Boost**: apply THREAD_TIME_CONSTRAINT_POLICY to the foreground
//!   UI thread — unless thermal Phase3+ has requested E-core exile.
//! - **F4 Post-Wake Suppression**: if the inter-cycle gap jumps > 30s, the
//!   daemon assumes the system slept; opens a 60s grace window so foreground
//!   apps can restore state before background apps get CPU.
//! - **F5 Wakeup Budget**: detect wake-storms and retain their evidence for the
//!   typed Cognitive Core; this module only performs stale-effect release.
//! - **F2+F4 App-Nap Scheduling**: protection/recovery bookkeeping remains
//!   here, while new adaptive App-Nap authority belongs to the Cognitive Core.
//!
//! ## Inter-feature invariants (peer-review 2026-04-18)
//!
//! - **RT Boost persists across post-wake grace**: F3 runs every cycle; F4
//!   only *suppresses* background apps. Foreground fluidity is guaranteed
//!   immediately after wake.
//! - **Thermal Phase3+ vetoes RT Boost**: force_ecores wins — no P-core
//!   pinning while the package is hot.
//! - **LLM Mode respects freeze_protected**: App-Nap is applied only through
//!   `classify_protection`, which already honours OS/infra/user-interactive
//!   protection tiers.
//! - **Wake-storm authority**: detection feeds cognition; no new adaptive
//!   App-Nap/tier mutation is originated from this helper.
//! - **App-Nap release bypasses active storms**: when neither LLM nor wake
//!   suppression is active, we release every App-Nap *except* PIDs still in
//!   a wake storm — prevents F5's work from being undone by F2+F4.

#![allow(clippy::too_many_arguments)]

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use apollo_engine::collector::{SystemCollector, SystemSnapshot};
// spotlight_set_indexing import removed 2026-05-08: Apollo no longer
// touches mdutil automatically (user-reported Finder beachball regression).
use apollo_engine::engine::continuity::{
    ActionRisk, AuthorityPurpose, ContinuityGuardian, DirectActionTarget,
};
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
};
use apollo_engine::engine::llm_inference_mode::{LlmInferenceDetector, LlmProcess};
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::mach_qos::SchedulingTier;
use apollo_engine::engine::process_classifier::ProcessSnapshot;
use apollo_engine::engine::process_identity::ProcessIdentity;
use apollo_engine::engine::safety::{
    cached_policy_protected_ac, classify_protection_canonical, is_user_interactive_app,
    ProtectionLevel,
};
use apollo_engine::engine::thermal_bailout::{CoolingPhase, ThermalAction};
use apollo_engine::engine::wake_storm_detector::{WakePattern, WakeStormDetector};

/// Result of the Feature 1 per-cycle tick.
pub struct LlmInferenceOutcome {
    /// Additive pressure boost (0.0..=0.20) contributed to the aggregator.
    pub llm_boost: f64,
    /// True when the detector currently classifies an LLM workload as active.
    pub llm_active: bool,
    pub decision_events: CycleDecisionEvents,
}

const LLM_PCORE_OWNER: &str = "llm inference: UserInitiated P-core preference";
const LLM_PCORE_TTL: Duration = Duration::from_secs(5);

// These side channels do not have the native per-policy/per-thread preimage,
// fsynced intention, independent readback and exact durable rollback required
// for new physical XNU mutations. A PID-named EffectLedger entry written
// AFTER mediate/thread_policy_set cannot close a crash-before-record window.
// Restore previously recorded effects separately; never create new ones here.
const LLM_MACH_PREWRITE_WAL_READY: bool = false;
const FOREGROUND_RT_PER_THREAD_WAL_READY: bool = false;

fn rt_thread_write_authorized() -> bool {
    FOREGROUND_RT_PER_THREAD_WAL_READY
}

fn llm_pcore_preference_allowed(
    process_pid: u32,
    foreground_pid: Option<u32>,
    thermal_action: &ThermalAction,
) -> bool {
    LLM_MACH_PREWRITE_WAL_READY
        && Some(process_pid) != foreground_pid
        && thermal_action.phase < CoolingPhase::Phase3Aggressive
}

/// Prefer P-cores for the current inference feeder without pinning threads or
/// fighting macOS scheduling. The lease is refreshed only while the exact PID
/// identity is observed; it restores to Normal automatically after five seconds.
fn llm_policy_event(
    pid: u32,
    name: &str,
    cycle: u64,
    outcome: ActuatorDecisionOutcome,
    detail: impl Into<String>,
) -> ActuatorDecisionEvent {
    ActuatorDecisionEvent::local(
        "thread_qos:llm_inference",
        format!("{name}:pid:{pid}"),
        cycle,
        outcome,
        "llm-feature-gate",
        detail,
    )
}

fn llm_policy_error_outcome(
    error: &apollo_engine::engine::mediator::BlockReason,
) -> ActuatorDecisionOutcome {
    use apollo_engine::engine::mediator::BlockReason;
    match error {
        BlockReason::NoOpDetected => ActuatorDecisionOutcome::NoOp,
        BlockReason::OsError { .. } => ActuatorDecisionOutcome::Failed,
        BlockReason::IdentityMismatch { .. }
        | BlockReason::PreconditionViolated { .. }
        | BlockReason::ProcessProtected { .. }
        | BlockReason::BudgetExhausted { .. }
        | BlockReason::GateRejected { .. } => ActuatorDecisionOutcome::Blocked,
    }
}

fn apply_llm_pcore_preference(
    state: &SharedState,
    process: &LlmProcess,
    continuity_guardian: &mut ContinuityGuardian,
    cycle: u64,
) -> ActuatorDecisionEvent {
    use apollo_engine::engine::effect_ledger::{
        record_global, refresh_global_if_justification, AppliedEffect,
    };
    use apollo_engine::engine::mediator::{
        mediate, Effect, MachPolicyEffector, MachPolicyKind, PreCondition,
    };
    use apollo_engine::engine::process_identity::ProcessIdentity;

    if !LLM_MACH_PREWRITE_WAL_READY {
        return llm_policy_event(
            process.pid,
            &process.name,
            cycle,
            ActuatorDecisionOutcome::Blocked,
            "native Mach preimage/WAL/physical readback absent; no P-core write",
        );
    }
    let Some(identity) = ProcessIdentity::from_pid(process.pid) else {
        return llm_policy_event(
            process.pid,
            &process.name,
            cycle,
            ActuatorDecisionOutcome::Blocked,
            "process identity unavailable",
        );
    };
    if !identity.matches_exact(Some(&process.name), identity.start_sec, identity.start_usec) {
        return llm_policy_event(
            process.pid,
            &process.name,
            cycle,
            ActuatorDecisionOutcome::Blocked,
            "stale process identity",
        );
    }

    let key = AppliedEffect::MachTier { pid: process.pid };
    let current_tier = state.mach_qos.lock_recover().current_tier(process.pid);
    if current_tier == Some(SchedulingTier::Foreground) {
        refresh_global_if_justification(
            &key,
            LLM_PCORE_TTL,
            (identity.start_sec, identity.start_usec),
            LLM_PCORE_OWNER,
        );
        return llm_policy_event(
            process.pid,
            &process.name,
            cycle,
            ActuatorDecisionOutcome::NoOp,
            "existing Foreground tier lease refreshed",
        );
    }
    if let Err(blocker) = continuity_guardian.authorize_direct_effect(
        ActionRisk::SoftReversible,
        DirectActionTarget {
            pid: process.pid,
            start_sec: identity.start_sec,
            start_usec: identity.start_usec,
        },
        AuthorityPurpose::Normal,
    ) {
        return llm_policy_event(
            process.pid,
            &process.name,
            cycle,
            ActuatorDecisionOutcome::Blocked,
            blocker.as_str(),
        );
    }

    let effect = Effect::SetMachPolicy {
        pid: process.pid,
        start_sec: identity.start_sec,
        policy: MachPolicyKind::UserInitiated,
    };
    let precondition = PreCondition {
        pid_identity: Some((process.pid, identity.start_sec, identity.start_usec)),
        ..Default::default()
    };
    let effector = MachPolicyEffector::new(state.mach_qos.clone());
    match mediate(&effect, &precondition, &effector) {
        Ok(receipt) if receipt.applied_count > 0 => {
            record_global(
                key,
                LLM_PCORE_TTL,
                (identity.start_sec, identity.start_usec),
                LLM_PCORE_OWNER,
            );
            tracing::debug!(
                pid = process.pid,
                process = process.name.as_str(),
                cpu_pct = process.cpu_usage,
                "llm-mode: reversible UserInitiated preference applied"
            );
            llm_policy_event(
                process.pid,
                &process.name,
                cycle,
                ActuatorDecisionOutcome::Applied,
                "UserInitiated policy applied",
            )
        }
        Ok(_) => llm_policy_event(
            process.pid,
            &process.name,
            cycle,
            ActuatorDecisionOutcome::NoOp,
            "UserInitiated policy already satisfied",
        ),
        Err(error) => {
            tracing::debug!(
                pid = process.pid,
                process = process.name.as_str(),
                ?error,
                "llm-mode: P-core preference skipped"
            );
            llm_policy_event(
                process.pid,
                &process.name,
                cycle,
                llm_policy_error_outcome(&error),
                format!("Mach policy failed: {error:?}"),
            )
        }
    }
}

/// Feature 1: LLM Inference Mode tick.
///
/// Feeds the top-process iterator into `LlmInferenceDetector::observe`,
/// applies a short reversible UserInitiated lease to the observed feeder, and
/// returns the pressure boost + active flag for the aggregator.
///
/// ## Ordering
/// Runs AFTER the sensor tick (needs `snapshot.top_processes`) and BEFORE
/// `daemon_pressure_aggregator` (consumes `llm_boost`).
pub fn run_llm_inference_mode_tick(
    snapshot: &SystemSnapshot,
    state: &SharedState,
    llm_detector: &mut LlmInferenceDetector,
    llm_spotlight_disabled: &mut bool,
    is_root: bool,
    foreground_pid: Option<u32>,
    thermal_action: &ThermalAction,
    continuity_guardian: &mut ContinuityGuardian,
    cycle: u64,
) -> LlmInferenceOutcome {
    let llm_boost = {
        let proc_iter = snapshot
            .top_processes
            .iter()
            .map(|p| (p.pid, p.name.as_str(), p.cpu_usage));
        llm_detector.observe(proc_iter);
        llm_detector.pressure_boost()
    };
    let llm_active = llm_detector.is_active();
    let mut decision_events = CycleDecisionEvents::default();
    if let Some(process) = llm_detector.observed_primary() {
        if llm_pcore_preference_allowed(process.pid, foreground_pid, thermal_action) {
            decision_events.push(apply_llm_pcore_preference(
                state,
                process,
                continuity_guardian,
                cycle,
            ));
        } else {
            decision_events.push(llm_policy_event(
                process.pid,
                &process.name,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                if Some(process.pid) == foreground_pid {
                    "foreground feeder inherits interactive scheduling"
                } else if !LLM_MACH_PREWRITE_WAL_READY {
                    "Mach preimage and durable undo unavailable"
                } else {
                    "thermal crisis blocks P-core preference"
                },
            ));
        }
    }

    // Spotlight toggle disabled (2026-05-08): user reported Finder beachball
    // when Apollo flipped mdutil during LLM bursts. The off→on edge invalidates
    // Spotlight metadata caches and any open Finder window stalls waiting on
    // mds. We keep the LLM detection + pressure boost, but never touch
    // `mdutil` automatically. Re-enable behind a config flag if ever needed.
    let _ = is_root;
    let _ = llm_spotlight_disabled;

    LlmInferenceOutcome {
        llm_boost,
        llm_active,
        decision_events,
    }
}

/// Feature 3: RT Boost for foreground UI thread.
///
/// Applies THREAD_TIME_CONSTRAINT_POLICY (2ms/10ms) to the foreground PID
/// so UI frames hit their deadlines even while background CPU hogs run.
///
/// Skipped entirely during Phase3+ thermal bailout — pinning to P-cores
/// while the package is overheating would defeat the cooling strategy.
///
/// Clears any prior RT boost when foreground changes or disappears.
pub fn apply_rt_boost_foreground(
    state: &SharedState,
    thermal_action: &ThermalAction,
    foreground_pid: Option<u32>,
    rt_boosted_process: &mut Option<ProcessIdentity>,
    continuity_guardian: &mut ContinuityGuardian,
) {
    if thermal_action.phase >= CoolingPhase::Phase3Aggressive {
        return;
    }
    if rt_boosted_process
        .as_ref()
        .is_some_and(|identity| Some(identity.pid) == foreground_pid && identity.is_still_valid())
    {
        return;
    }
    if let Some(previous) = rt_boosted_process.take() {
        state
            .mach_qos
            .lock_recover()
            .clear_realtime_boost(&previous);
    }
    if !rt_thread_write_authorized() {
        return;
    }
    let Some(identity) = foreground_pid.and_then(ProcessIdentity::from_pid) else {
        return;
    };
    if identity.start_sec != 0
        && continuity_guardian
            .authorize_direct_effect(
                ActionRisk::SoftReversible,
                DirectActionTarget {
                    pid: identity.pid,
                    start_sec: identity.start_sec,
                    start_usec: identity.start_usec,
                },
                AuthorityPurpose::Normal,
            )
            .is_ok()
        && state.mach_qos.lock_recover().set_realtime_boost(&identity)
    {
        *rt_boosted_process = Some(identity);
    }
}

/// Feature 5: Wakeup Budget Enforcer.
///
/// Detect wake-storms and mechanically release stale App-Nap state.
///
/// Adaptive App-Nap/background-tier application used to happen here. That was
/// a parallel actuation authority outside the typed CognitiveRuntime, so this
/// helper is now observation + recovery only. Wake-storm evidence remains
/// available to the cognitive pipeline; only the Core may originate a new
/// adaptive scheduling mutation.
///
/// Returns the raw storms vector so F2+F4 can reuse the snapshot for
/// release filtering (avoids a double scan).
///
/// [Nygard 2018 "Release It!" Ch.5 — graduated response]
pub fn enforce_wakeup_budget(
    state: &SharedState,
    wake_storm: &mut WakeStormDetector,
    _heuristic_critical_pids: &HashSet<u32>,
    _foreground_pid: Option<u32>,
    _continuity_guardian: &mut ContinuityGuardian,
) -> Vec<WakePattern> {
    let storms = wake_storm.detect_storms();
    let storm_pids: HashSet<u32> = storms.iter().map(|s| s.pid).collect();
    let mut qos = state.mach_qos.lock_recover();

    // Release App Nap for pids that are no longer in a storm.
    // (gc_dead_pids handles dead pids; this handles calmed pids)
    let app_napped_snapshot: Vec<u32> = qos
        .current_tier_keys()
        .iter()
        .filter(|(pid, _)| qos.is_app_napped(*pid))
        .map(|(pid, _)| *pid)
        .collect();
    for pid in app_napped_snapshot {
        if !storm_pids.contains(&pid) {
            qos.set_app_nap(pid, false);
        }
    }

    storms
}

/// Feature 2 + 4: App Nap scheduling for LLM mode and post-wake window.
///
/// Two modes:
///
/// 1. **LLM active**: release App Nap on protected processes.
/// 2. **Otherwise**: release any tracked App Nap that isn't also a live
///    wake-storm offender — the latter is the F5 invariant.
///
/// Protection classification uses `classify_protection` with hard/infra
/// pattern sets + the learned protected_patterns + behavioural
/// is_user_interactive_app (GUI + recent interaction + RSS) heuristic.
pub fn apply_app_nap_scheduling(
    state: &SharedState,
    collector: &SystemCollector,
    proc_snaps: &[ProcessSnapshot],
    foreground_pid: Option<u32>,
    llm_active: bool,
    storms: &[WakePattern],
    _continuity_guardian: &mut ContinuityGuardian,
) {
    if llm_active {
        let appnap_policy = state
            .policy
            .lock_recover()
            .learned_policy
            .protected_patterns
            .clone();
        // Pre-build AC once before per-PID app-nap loop.
        let appnap_policy_ac = cached_policy_protected_ac(&appnap_policy);
        // Preserve `iter().find()` semantics for the unlikely duplicate-PID case
        // while avoiding one full snapshot scan per live process.
        let mut snaps_by_pid: HashMap<u32, &ProcessSnapshot> =
            HashMap::with_capacity(proc_snaps.len());
        for snap in proc_snaps {
            snaps_by_pid.entry(snap.pid).or_insert(snap);
        }
        let mut qos = state.mach_qos.lock_recover();
        for (pid, process) in collector.system().processes() {
            let pid_u32 = pid.as_u32();
            let name = process.name();
            let is_foreground = Some(pid_u32) == foreground_pid;
            // Evaluate behavioral signals for Tier-4 interactive detection.
            let snap = snaps_by_pid.get(&pid_u32).copied();
            let has_gui = snap.is_some_and(|s| s.has_gui_window);
            let idle_s = snap.map_or(3600, |s| s.secs_since_user_interaction);
            let rss = snap.map_or(process.memory(), |s| s.rss_bytes);
            let is_interactive = is_user_interactive_app(has_gui, idle_s, rss, name);
            let protection = classify_protection_canonical(
                name,
                &appnap_policy,
                appnap_policy_ac.as_deref(),
                is_interactive,
            );
            // Apollo itself is never app-napped (self-protection).
            // Unconditional: OS/infra/policy — always skip.
            // ConditionalForeground: user-interactive apps — skip only when foreground.
            let should_protect = name == "apollo-optimizerd"
                || protection == ProtectionLevel::Unconditional
                || (protection == ProtectionLevel::ConditionalForeground && is_foreground);
            if should_protect {
                // Protected: ensure NOT app-napped.
                if qos.is_app_napped(pid_u32) {
                    qos.set_app_nap(pid_u32, false);
                }
                continue;
            }
            // Observation only. A new App-Nap is an adaptive scheduling
            // decision and must originate from the typed CognitiveRuntime.
        }
    } else {
        // Release tracked App Naps that aren't also wake-storm offenders.
        let storm_pids: HashSet<u32> = storms.iter().map(|s| s.pid).collect();
        let mut qos = state.mach_qos.lock_recover();
        // Fight-hunt fix (2026-06-10): iterate the nap set itself, not
        // current_tier_keys() — napped pids without a tier entry were
        // invisible to this sweep and stayed App-Napped forever.
        let app_napped: Vec<u32> = qos
            .app_napped_pids()
            .into_iter()
            .filter(|pid| !storm_pids.contains(pid))
            .collect();
        for pid in app_napped {
            qos.set_app_nap(pid, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome;

    fn thermal(phase: CoolingPhase) -> ThermalAction {
        ThermalAction {
            phase,
            force_ecores: phase >= CoolingPhase::Phase3Aggressive,
            freeze_background: false,
            freeze_all_non_critical: false,
            warm_pressure_boost: 0.0,
        }
    }

    #[test]
    fn llm_pcore_preference_skips_foreground_and_thermal_crisis() {
        assert!(!llm_pcore_preference_allowed(
            42,
            Some(42),
            &thermal(CoolingPhase::Normal)
        ));
        assert!(!llm_pcore_preference_allowed(
            42,
            None,
            &thermal(CoolingPhase::Phase3Aggressive)
        ));
        assert!(
            !llm_pcore_preference_allowed(42, None, &thermal(CoolingPhase::Phase2Moderate)),
            "no native P-core preference without preaction WAL"
        );
    }

    #[test]
    fn pass21_llm_mach_userinitiated_cannot_gain_native_authority_without_prewrite_wal() {
        // main.rs calls run_llm_inference_mode_tick every real cycle. The
        // previous nominal/moderate thermal gate reached mediate/TaskPolicy
        // before any durable Mach-tier preimage, fsynced intention or ACK.
        assert!(
            !llm_pcore_preference_allowed(42, None, &thermal(CoolingPhase::Phase2Moderate)),
            "the observed LLM model may give advisory pressure hints, but no unjournaled Mach write"
        );
    }

    #[test]
    fn pass21_foreground_rt_time_constraint_must_veto_without_per_thread_durable_undo() {
        // The existing main.rs caller reaches THREAD_TIME_CONSTRAINT_POLICY
        // through MachQosManager::set_realtime_boost without any thread-port
        // preimage or per-thread durable WAL. This is NOT a safe NoOp control.
        assert!(
            !rt_thread_write_authorized(),
            "foreground RT cannot execute a thread_policy_set without a durable per-thread rollback"
        );
    }

    #[test]
    fn llm_mach_policy_receipt_keeps_exact_feeder_identity() {
        let event = llm_policy_event(
            91,
            "ollama",
            14,
            ActuatorDecisionOutcome::Applied,
            "UserInitiated applied",
        );

        assert_eq!(event.proposal.action_key, "thread_qos:llm_inference");
        assert_eq!(event.proposal.target, "ollama:pid:91");
        assert_eq!(event.outcome, ActuatorDecisionOutcome::Applied);
    }

    #[test]
    fn llm_mach_policy_distinguishes_gate_blocks_from_syscall_failures() {
        use apollo_engine::engine::mediator::BlockReason;

        assert_eq!(
            llm_policy_error_outcome(&BlockReason::IdentityMismatch {
                pid: 42,
                expected_start_sec: 7,
            }),
            ActuatorDecisionOutcome::Blocked
        );
        assert_eq!(
            llm_policy_error_outcome(&BlockReason::OsError {
                errno: libc::EPERM,
                context: "task_policy_set".to_string(),
            }),
            ActuatorDecisionOutcome::Failed
        );
        assert_eq!(
            llm_policy_error_outcome(&BlockReason::NoOpDetected),
            ActuatorDecisionOutcome::NoOp
        );
    }
}

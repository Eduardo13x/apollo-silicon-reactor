//! # Daemon Turbo Manager
//!
//! Display-Off Turbo: Android Doze-like power management for the daemon.
//!
//! When the display turns off for more than a configurable dwell period (2s on battery,
//! 5s on AC), Apollo freezes all non-essential background processes to cut power and
//! memory pressure. When the display turns back on, all frozen processes are unfrozen
//! immediately.
//!
//! This module contains the per-cycle turbo tick extracted from the main daemon loop.
//! [Nygard 2018] bulkhead pattern: bound the blast radius of state transitions.

use std::path::Path;

use apollo_engine::collector::SystemCollector;
use apollo_engine::engine::background_collectors::PressureCollector;
use apollo_engine::engine::continuity::{
    ActionRisk, AuthorityPurpose, ContinuityBlocker, ContinuityGuardian, DirectActionTarget,
};
use apollo_engine::engine::daemon_helpers::{
    unfreeze_outcome_events, unfreeze_pids_verified_outcome, write_frozen_state,
};
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
};
use apollo_engine::engine::display_turbo::{DisplayTurbo, TurboAction};
use apollo_engine::engine::foreground::ForegroundDetector;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::process_identity::ProcessIdentity;
use apollo_engine::engine::protection_lineage::{freeze_forbidden_pids, LineageSample};
use apollo_engine::engine::safety::freeze_is_permitted;
use apollo_engine::engine::stability_oracle::StabilityOracle;
use apollo_engine::engine::types::{FreezeSource, FrozenEntry};
use chrono::Utc;

/// Run one display-off turbo tick.
///
/// Sets the dwell sensitivity based on power source, then handles the result of
/// `DisplayTurbo::tick()`:
/// - `ActivateTurbo`: freeze all non-essential background processes (SIGSTOP).
/// - `DeactivateTurbo`: SIGCONT all previously-turbo-frozen PIDs (A-B-A verified).
/// - `None`: record absence of jank for StabilityOracle EMA.
///
/// # Parameters
/// - `display_turbo` — Display-off turbo state machine.
/// - `state` — Shared daemon state (policy, frozen_state, metrics).
/// - `fg_detector` — Current foreground process detector.
/// - `collector` — System process collector (provides live process list).
/// - `pressure_collector` — Background pressure collector (for `pressure_at_freeze`).
/// - `frozen_state_path` — Path to `frozen_state.json` for atomic persistence.
/// - `stability_oracle` — Records display jank events for RL reward signal.
/// - `is_on_battery` — If true, use shorter dwell (2s) for faster turbo activation.
#[allow(clippy::too_many_arguments)]
#[derive(Debug, Default)]
pub struct TurboTickOutput {
    pub decision_events: CycleDecisionEvents,
}

fn turbo_freeze_event(
    pid: u32,
    name: &str,
    cycle: u64,
    outcome: ActuatorDecisionOutcome,
    detail: &str,
) -> ActuatorDecisionEvent {
    ActuatorDecisionEvent::local(
        "freeze:display_turbo",
        format!("{name}:pid:{pid}"),
        cycle,
        outcome,
        "display-turbo",
        detail,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_turbo_tick(
    display_turbo: &mut DisplayTurbo,
    state: &SharedState,
    fg_detector: &ForegroundDetector,
    collector: &SystemCollector,
    pressure_collector: &PressureCollector,
    frozen_state_path: &Path,
    stability_oracle: &mut StabilityOracle,
    continuity_guardian: &mut ContinuityGuardian,
    is_on_battery: bool,
    cycle: u64,
) -> TurboTickOutput {
    let mut output = TurboTickOutput::default();
    // Battery-aware dwell: on battery shorten to 2s so turbo activates faster
    // → more aggressive power savings when user steps away.
    display_turbo.set_dwell_secs(if is_on_battery { 2 } else { 5 });

    match display_turbo.tick() {
        TurboAction::ActivateTurbo => {
            // Freeze non-essential background processes.
            let policy_protected = state
                .policy
                .lock_recover()
                .learned_policy
                .protected_patterns
                .clone();
            // Compiled once for the whole table; see protection_lineage.
            let policy_ac =
                apollo_engine::engine::safety::cached_policy_protected_ac(&policy_protected);
            let lineage_forbidden = freeze_forbidden_pids(
                &collector
                    .system()
                    .processes()
                    .iter()
                    .map(|(pid, process)| LineageSample {
                        pid: pid.as_u32(),
                        ppid: process.parent().map(|p| p.as_u32()).unwrap_or(0),
                        name: process.name().to_string(),
                        path: apollo_engine::engine::proc_taskinfo::get_proc_path(pid.as_u32()),
                    })
                    .collect::<Vec<_>>(),
                &policy_protected,
            );
            let fg_pid = fg_detector.detect().pid();
            let mut frozen_guard = state.frozen_state.lock_recover();
            let mut turbo_frozen = 0u32;
            let max_freeze = display_turbo.max_freeze_count();

            for (pid, process) in collector.system().processes() {
                let pid_u32 = pid.as_u32();
                let name = process.name().to_string();
                // Never freeze: foreground, OS/infra/dev-runtime/policy-protected,
                // or Apollo itself. [Saltzer & Kaashoek 2009] Complete Mediation.
                // freeze_is_permitted is case-insensitive for learned patterns;
                // the previous name.contains(pattern) was not.
                if Some(pid_u32) == fg_pid
                    || freeze_is_permitted(&name, &policy_protected, policy_ac.as_deref()).is_err()
                    || lineage_forbidden.contains(&pid_u32)
                    || name == "apollo-optimizerd"
                    || frozen_guard.contains_key(&pid_u32)
                {
                    output.decision_events.push(turbo_freeze_event(
                        pid_u32,
                        &name,
                        cycle,
                        ActuatorDecisionOutcome::Blocked,
                        "foreground or protected process",
                    ));
                    continue;
                }
                if turbo_frozen as usize >= max_freeze {
                    output.decision_events.push(turbo_freeze_event(
                        pid_u32,
                        &name,
                        cycle,
                        ActuatorDecisionOutcome::Blocked,
                        "display turbo freeze cap",
                    ));
                    break;
                }
                let Some(identity) = ProcessIdentity::from_pid(pid_u32) else {
                    output.decision_events.push(turbo_freeze_event(
                        pid_u32,
                        &name,
                        cycle,
                        ActuatorDecisionOutcome::Blocked,
                        "process identity unavailable",
                    ));
                    continue;
                };
                if let Err(blocker) = continuity_guardian.authorize_direct_effect(
                    ActionRisk::Disruptive,
                    DirectActionTarget {
                        pid: pid_u32,
                        start_sec: identity.start_sec,
                        start_usec: identity.start_usec,
                    },
                    AuthorityPurpose::Normal,
                ) {
                    output.decision_events.push(turbo_freeze_event(
                        pid_u32,
                        &name,
                        cycle,
                        ActuatorDecisionOutcome::Blocked,
                        blocker.as_str(),
                    ));
                    if blocker == ContinuityBlocker::DisruptiveSettling {
                        break;
                    }
                    continue;
                }
                if !identity.is_still_valid() {
                    output.decision_events.push(turbo_freeze_event(
                        pid_u32,
                        &name,
                        cycle,
                        ActuatorDecisionOutcome::Blocked,
                        "process identity changed before SIGSTOP",
                    ));
                    continue;
                }
                if unsafe { libc::kill(pid_u32 as i32, libc::SIGSTOP) } == 0 {
                    display_turbo.record_turbo_freeze(pid_u32);
                    frozen_guard.insert(
                        pid_u32,
                        FrozenEntry {
                            frozen_at: Utc::now(),
                            source: FreezeSource::MainLoop,
                            pressure_at_freeze: pressure_collector.latest().memory_pressure,
                            process_name: Some(name.clone()),
                            // A3: capture start_sec for identity check on unfreeze.
                            start_sec: identity.start_sec,
                            original_jetsam_priority: None,
                        },
                    );
                    turbo_frozen += 1;
                    output.decision_events.push(turbo_freeze_event(
                        pid_u32,
                        &name,
                        cycle,
                        ActuatorDecisionOutcome::Applied,
                        "SIGSTOP applied",
                    ));
                } else {
                    output.decision_events.push(turbo_freeze_event(
                        pid_u32,
                        &name,
                        cycle,
                        ActuatorDecisionOutcome::Failed,
                        "SIGSTOP failed",
                    ));
                }
            }
            write_frozen_state(frozen_state_path, &frozen_guard);
            drop(frozen_guard);
            state.metrics.lock_recover().metrics.freezes_applied += turbo_frozen as u64;
        }

        TurboAction::DeactivateTurbo {
            unfreeze_pids: pids,
        } => {
            // A-B-A defense: verify PID identity before SIGCONT.
            // Lock frozen_guard first so we can read start_sec for each PID
            // before signalling. PIDs recycled between the display-off freeze
            // and the display-on thaw are skipped.
            // [Saltzer & Kaashoek 2009] §3.3 Complete Mediation.
            let mut frozen_guard = state.frozen_state.lock_recover();
            let entries_to_unfreeze: std::collections::HashMap<u32, FrozenEntry> = pids
                .iter()
                .filter_map(|&pid| frozen_guard.get(&pid).map(|e| (pid, e.clone())))
                .collect();
            let outcome = unfreeze_pids_verified_outcome(&entries_to_unfreeze);
            output
                .decision_events
                .extend_buffer(&unfreeze_outcome_events(
                    "unfreeze:display_turbo",
                    "display-turbo-recovery",
                    cycle,
                    &outcome,
                ));
            for pid in outcome.forgettable_pids() {
                frozen_guard.remove(&pid);
            }
            write_frozen_state(frozen_state_path, &frozen_guard);
            drop(frozen_guard);
            // Mark thawed PIDs in cooldown to prevent gate_e re-freeze oscillation.
            // [Nygard 2018] §8.5 — circuit breaker hold-down after recovery.
            {
                let mut cooldown = state.freeze_cooldown.lock_recover();
                for pid in &outcome.applied_pids {
                    cooldown.mark_thawed(*pid);
                }
            }
            // Clear turbo internal state so stale PIDs don't block re-freeze on
            // the next display-off cycle.
            display_turbo.clear_frozen();
            let unfreeze_count = outcome.applied_count();
            state.metrics.lock_recover().metrics.unfreezes_applied += unfreeze_count;
            // Jank is recorded only when we ACTUALLY froze processes during turbo.
            // Pure display on/off cycles with zero freezes are normal user behavior.
            // [Nielsen 1993] usability heuristics — count only user-perceptible impact.
            stability_oracle.record_display_jank(unfreeze_count > 0);
        }

        TurboAction::None => {
            stability_oracle.record_display_jank(false);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome;

    #[test]
    fn turbo_freeze_receipt_keeps_exact_pid_and_application() {
        let event = turbo_freeze_event(
            77,
            "idle-worker",
            12,
            ActuatorDecisionOutcome::Applied,
            "SIGSTOP applied",
        );

        assert_eq!(event.proposal.action_key, "freeze:display_turbo");
        assert_eq!(event.proposal.target, "idle-worker:pid:77");
        assert_eq!(event.outcome, ActuatorDecisionOutcome::Applied);
    }
}

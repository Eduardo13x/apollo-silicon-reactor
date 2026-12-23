//! # Daemon Thermal Freeze
//!
//! Thermal pre-throttle freeze/unfreeze extracted from main.rs (Wave 20).
//! [Fowler 2004] Strangler Fig — pure move, no semantic change.
//!
//! ## Responsibilities
//! - Phase3/Phase4: SIGSTOP background processes before hardware throttles (5-10°C ahead)
//! - Cooled: SIGCONT processes frozen by thermal (hysteresis via ThermalBailout)
//!
//! ## Safety
//! - `freeze_is_permitted` is the single freeze chokepoint [Saltzer & Kaashoek 2009]
//! - Max 80 freezes per cycle to bound per-cycle cost
//!
//! ## Ordering invariant
//! Must run AFTER thermal_action is computed (thermal_bailout.evaluate()) and BEFORE
//! the main decide_actions pass (thermal_frozen PIDs visible to downstream dedup).

#![allow(clippy::too_many_arguments)]

use std::path::Path;

use apollo_engine::collector::SystemCollector;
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
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::outcome_tracker::OutcomeTracker;
use apollo_engine::engine::process_identity::ProcessIdentity;
use apollo_engine::engine::protection_lineage::{freeze_forbidden_pids, LineageSample};
use apollo_engine::engine::safety::freeze_is_permitted;
use apollo_engine::engine::thermal_bailout::ThermalAction;
use apollo_engine::engine::types::{FreezeSource, FrozenEntry};
use chrono::Utc;

/// Apply thermal pre-throttle freeze or unfreeze for this cycle.
///
/// # Parameters
/// - `thermal_action` — action computed by ThermalBailout::evaluate()
/// - `state` — SharedState (frozen_state + metrics locks)
/// - `collector` — SystemCollector (process iterator)
/// - `foreground_pid` — current foreground PID (never frozen thermally)
/// - `memory_pressure` — effective memory pressure for this cycle
/// - `frozen_state_path` — path to persist frozen state JSON
/// - `outcome_tracker` — recipient of survival-bias closure events: each
///   freeze candidate skipped here is `record_blocked` so the learning
///   loop can later infer (counterfactually) whether the block was a
///   missed opportunity. SHADOW-MODE-ONLY signal.
#[derive(Debug, Default)]
pub struct ThermalFreezeOutput {
    pub decision_events: CycleDecisionEvents,
}

fn thermal_freeze_event(
    pid: u32,
    name: &str,
    cycle: u64,
    outcome: ActuatorDecisionOutcome,
    detail: &str,
) -> ActuatorDecisionEvent {
    ActuatorDecisionEvent::local(
        "freeze:thermal_prethrottle",
        format!("{name}:pid:{pid}"),
        cycle,
        outcome,
        "thermal-prethrottle",
        detail,
    )
}

pub fn run_thermal_freeze(
    thermal_action: &ThermalAction,
    state: &SharedState,
    collector: &SystemCollector,
    foreground_pid: Option<u32>,
    memory_pressure: f64,
    frozen_state_path: &Path,
    outcome_tracker: &mut OutcomeTracker,
    continuity_guardian: &mut ContinuityGuardian,
    cycle: u64,
) -> ThermalFreezeOutput {
    let mut output = ThermalFreezeOutput::default();
    if thermal_action.freeze_background || thermal_action.freeze_all_non_critical {
        if let Some(reason) = apollo_engine::engine::mediator::NEW_FREEZE_BLOCKER {
            output.decision_events.push(ActuatorDecisionEvent::local(
                "freeze:thermal_prethrottle",
                "system",
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "thermal-prethrottle",
                reason,
            ));
            return output;
        }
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
        let mut frozen_guard = state.frozen_state.lock_recover();
        let mut thermal_frozen = 0u32;
        let cpu_threshold: f32 = if thermal_action.freeze_all_non_critical {
            100.0 // Phase4: no CPU filter
        } else {
            2.0 // Phase3: only idle processes
        };

        for (pid, process) in collector.system().processes() {
            let pid_u32 = pid.as_u32();
            let name = process.name().to_string();
            let cpu = process.cpu_usage();
            // Survival-bias closure: when freeze_is_permitted blocks a freeze
            // candidate that otherwise qualified (cpu/foreground/duplicate
            // checks already passed), record the block so OutcomeTracker can
            // post-hoc infer whether the protection was a missed opportunity.
            // Local skip only — do not route this into learning_tick's
            // Structural cooldown.
            //
            // [Bengio 2013] Counterfactual reasoning needs the unobserved
            // branch. SHADOW-MODE-ONLY — never used to auto-unblock.
            let freeze_denied = freeze_is_permitted(&name, &policy_protected, policy_ac.as_deref())
                .is_err()
                || lineage_forbidden.contains(&pid_u32);
            if cpu <= cpu_threshold
                && Some(pid_u32) != foreground_pid
                && !frozen_guard.contains_key(&pid_u32)
                && name != "apollo-optimizerd"
                && freeze_denied
            {
                outcome_tracker.record_blocked("freeze", "is-protected-name", memory_pressure);
            }
            if cpu > cpu_threshold {
                continue;
            }
            let block_detail = if Some(pid_u32) == foreground_pid {
                Some("foreground process")
            } else if freeze_denied {
                Some("protected process")
            } else if name == "apollo-optimizerd" {
                Some("self protection")
            } else {
                None
            };
            if let Some(detail) = block_detail {
                output.decision_events.push(thermal_freeze_event(
                    pid_u32,
                    &name,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    detail,
                ));
                continue;
            }
            if frozen_guard.contains_key(&pid_u32) {
                output.decision_events.push(thermal_freeze_event(
                    pid_u32,
                    &name,
                    cycle,
                    ActuatorDecisionOutcome::NoOp,
                    "already frozen",
                ));
                continue;
            }
            if thermal_frozen >= 80 {
                output.decision_events.push(thermal_freeze_event(
                    pid_u32,
                    &name,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "thermal freeze cycle cap",
                ));
                break;
            }
            let Some(identity) = ProcessIdentity::from_pid(pid_u32) else {
                output.decision_events.push(thermal_freeze_event(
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
                output.decision_events.push(thermal_freeze_event(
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
                output.decision_events.push(thermal_freeze_event(
                    pid_u32,
                    &name,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "process identity changed before SIGSTOP",
                ));
                continue;
            }
            if unsafe { libc::kill(pid_u32 as i32, libc::SIGSTOP) } == 0 {
                frozen_guard.insert(
                    pid_u32,
                    FrozenEntry {
                        frozen_at: Utc::now(),
                        source: FreezeSource::ThermalPreThrottle,
                        pressure_at_freeze: memory_pressure,
                        process_name: Some(name.clone()),
                        start_sec: identity.start_sec,
                        start_usec: Some(identity.start_usec),
                        original_jetsam_priority: None,
                    },
                );
                thermal_frozen += 1;
                output.decision_events.push(thermal_freeze_event(
                    pid_u32,
                    &name,
                    cycle,
                    ActuatorDecisionOutcome::Applied,
                    "SIGSTOP applied",
                ));
            } else {
                output.decision_events.push(thermal_freeze_event(
                    pid_u32,
                    &name,
                    cycle,
                    ActuatorDecisionOutcome::Failed,
                    "SIGSTOP failed",
                ));
            }
        }
        if thermal_frozen > 0 {
            write_frozen_state(frozen_state_path, &frozen_guard);
            state.metrics.lock_recover().metrics.freezes_applied += thermal_frozen as u64;
            println!(
                "[thermal] Phase {:?}: froze {} background processes (pre-throttle)",
                thermal_action.phase, thermal_frozen
            );
        }
        drop(frozen_guard);
    } else {
        // Temperature dropped back to Phase2 or below — unfreeze any thermally-frozen PIDs.
        let thermal_frozen_entries: std::collections::HashMap<u32, FrozenEntry> = {
            let frozen_guard = state.frozen_state.lock_recover();
            frozen_guard
                .iter()
                .filter(|(_, e)| e.source == FreezeSource::ThermalPreThrottle)
                .map(|(&pid, entry)| (pid, entry.clone()))
                .collect()
        };
        if !thermal_frozen_entries.is_empty() {
            let outcome = unfreeze_pids_verified_outcome(&thermal_frozen_entries);
            output
                .decision_events
                .extend_buffer(&unfreeze_outcome_events(
                    "unfreeze:thermal_recovery",
                    "thermal-recovery",
                    cycle,
                    &outcome,
                ));
            let mut frozen_guard = state.frozen_state.lock_recover();
            for pid in outcome.forgettable_pids() {
                frozen_guard.remove(&pid);
            }
            write_frozen_state(frozen_state_path, &frozen_guard);
            drop(frozen_guard);
            let n = outcome.applied_count();
            state.metrics.lock_recover().metrics.unfreezes_applied += n;
            println!("[thermal] Cooled: unfroze {n} pre-throttled processes");
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome;

    #[test]
    fn thermal_freeze_receipt_keeps_exact_pid_and_failure() {
        let event = thermal_freeze_event(
            42,
            "background-worker",
            9,
            ActuatorDecisionOutcome::Failed,
            "SIGSTOP failed",
        );

        assert_eq!(event.proposal.action_key, "freeze:thermal_prethrottle");
        assert_eq!(event.proposal.target, "background-worker:pid:42");
        assert_eq!(event.outcome, ActuatorDecisionOutcome::Failed);
    }
}

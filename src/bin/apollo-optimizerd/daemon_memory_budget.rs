//! # Daemon Memory Budget
//!
//! Jetsam inactive-limit enforcement from memory budget computation extracted
//! from main.rs (Wave 28). [Fowler 2004] Strangler Fig — pure move.
//!
//! ## Responsibilities
//! - When pressure ≥ 0.60: compute per-process jetsam inactive limits
//! - Use TASK_VM_INFO WSS when available, fault-rate heuristic otherwise
//! - Apply set_memlimit() to over-budget processes (active=0 = never kill)
//!
//! ## Ordering invariant
//! Must run AFTER proc_snaps is populated (process_enrichment) and BEFORE
//! the main decision pass.

#![allow(dead_code)] // Strangler extract; live path still in main.rs.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use apollo_engine::engine::compressor_aware::query_memory_profile;
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
};
use apollo_engine::engine::jetsam_control;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::memory_analyzer::MemoryAnalyzer;
use apollo_engine::engine::memory_budget::{self, ProcessBudgetInput};
use apollo_engine::engine::overflow_guard::is_build_tool_name;
use apollo_engine::engine::process_classifier::ProcessSnapshot;

/// Pressure zones with hysteresis thresholds.
/// [Hellerstein 2004] Operating-regime control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureZone {
    Normal,
    Elevated,
    Critical,
}

/// Persistent state for memory budget enforcement.
pub struct MemoryBudgetState {
    /// PID -> last applied inactive limit in MiB.
    pub last_applied_limits: HashMap<u32, ((u64, u64), u64)>,
    /// Last time working sets and budgets were evaluated, including passes
    /// that correctly found no over-budget process.
    pub last_evaluated_at: Option<Instant>,
    /// Last time any limit was applied.
    pub last_applied_at: Option<Instant>,
    /// Current operating regime for hysteresis.
    pub current_zone: PressureZone,
    /// Last time a Critical zone bypass triggered immediate evaluation.
    pub last_critical_bypass_at: Option<Instant>,
    /// Last time the system exited Critical zone — used to mark
    /// HysteresisRecovery on subsequent paging hints during the
    /// 30s recovery window.
    pub last_critical_exit_at: Option<Instant>,
}

impl MemoryBudgetState {
    /// Returns true when the system is in a hysteresis recovery window:
    /// exited Critical zone within the last 30 seconds.
    /// [Hellerstein 2004 §9] — recovery markers preserve regime context
    /// for downstream consumers (audit log, World Model, local learner).
    pub fn recovering_from_critical(&self) -> bool {
        self.last_critical_exit_at
            .map(|t| t.elapsed() <= Duration::from_secs(30))
            .unwrap_or(false)
    }
}

impl Default for MemoryBudgetState {
    fn default() -> Self {
        Self {
            last_applied_limits: HashMap::new(),
            last_evaluated_at: None,
            last_applied_at: None,
            current_zone: PressureZone::Normal,
            last_critical_bypass_at: None,
            last_critical_exit_at: None,
        }
    }
}

/// Explicit thresholds for pressure zones.
/// [Hellerstein 2004] Operating-regime control.
const ELEVATED_ENTER_PRESSURE: f64 = 0.65;
const ELEVATED_EXIT_PRESSURE: f64 = 0.55;
const CRITICAL_ENTER_PRESSURE: f64 = 0.80;
const CRITICAL_EXIT_PRESSURE: f64 = 0.74; // Widened to prevent bouncing
const CRITICAL_BYPASS_COOLDOWN: Duration = Duration::from_secs(20);

/// Get the enforcement interval based on the current pressure zone.
/// [Hellerstein 2004] Adaptive sampling frequency.
pub fn memory_budget_enforcement_interval(zone: PressureZone) -> Duration {
    match zone {
        PressureZone::Normal => Duration::from_secs(60),
        PressureZone::Elevated => Duration::from_secs(10), // Closes the OOM window gap
        PressureZone::Critical => Duration::from_secs(5),
    }
}

/// A return to Normal must stop NEW jetsam enforcement, but must not suppress
/// clearing an effect Apollo previously applied. Likewise, an empty set of
/// >50MiB candidates is a legitimate all-recovered state, not a reason to
/// > leave an old physical memlimit indefinitely.
fn budget_input_cap_for_recovery(zone: PressureZone, outstanding_applied: usize) -> Option<usize> {
    match (zone, outstanding_applied) {
        (PressureZone::Normal, 0) => None,
        (PressureZone::Normal, _) => Some(0),
        _ => Some(30),
    }
}

/// Enforce jetsam inactive limits for over-budget processes under memory pressure.
///
/// Includes hysteresis and rate-limiting to prevent "thrashing" syscall spam
/// when pressure oscillates around thresholds.
#[derive(Debug, Default)]
pub struct MemoryBudgetTickOutput {
    pub decision_events: CycleDecisionEvents,
}

/// Before changing the native memlimit, distinguish the current incarnation
/// from any unresolved physical rollback owned by an older PID generation.
fn memory_budget_memlimit_slot_admits_birth<T>(
    pid: u32,
    birth: (u64, u64),
    admit: impl FnOnce(&[apollo_engine::engine::effect_ledger::AppliedEffect], (u64, u64)) -> T,
) -> T {
    admit(
        &[apollo_engine::engine::effect_ledger::AppliedEffect::Memlimit { pid }],
        birth,
    )
}

/// The existing Memlimit EffectLedger undo restores 0/0, not an arbitrary
/// pre-existing third-party limit. A native write without a restorable
/// baseline cannot earn a reversible treatment.
fn memlimit_preimage_restorable(prior: Option<(i32, i32, u32, u32)>, same_owner: bool) -> bool {
    prior.is_some_and(|value| value == (0, 0, 0, 0) || same_owner)
}

/// Syscall success is not an independent XNU ACK, nor does it prove that the
/// exact birth has a persisted rollback owner.
fn memlimit_independent_applied_credit(native_ack: Option<bool>, undo_owned: bool) -> bool {
    native_ack == Some(true) && undo_owned
}

fn memlimit_set_after_durable_prewrite(
    prewrite: impl FnOnce() -> Result<(), String>,
    set: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    prewrite().map_err(|error| format!("native-prewrite:{error}"))?;
    set()
}

fn with_exclusive_memlimit_restoration<G, T>(
    slot: Option<G>,
    restore: impl FnOnce() -> T,
) -> Option<T> {
    slot.map(|_held| restore())
}

fn fast_memlimit_terminal_receipt(
    native_reverted: bool,
    ledger_or_wal_undo_still_pending: bool,
) -> ActuatorDecisionOutcome {
    if native_reverted && !ledger_or_wal_undo_still_pending {
        ActuatorDecisionOutcome::Reverted
    } else {
        ActuatorDecisionOutcome::Blocked
    }
}

fn native_memlimit_matches_for_birth(
    pid: u32,
    birth: (u64, u64),
    inactive_mb: i32,
) -> Option<bool> {
    use apollo_engine::engine::daemon_helpers::pid_start_time;
    if birth.0 == 0 || birth.1 >= 1_000_000 || pid_start_time(pid) != birth {
        return None;
    }
    let actual = jetsam_control::get_memlimit(pid).ok()?;
    (pid_start_time(pid) == birth).then_some(actual.matches_nonfatal_inactive_limit(inactive_mb))
}

fn memory_budget_event(
    pid: u32,
    name: &str,
    cycle: u64,
    outcome: ActuatorDecisionOutcome,
    detail: impl Into<String>,
) -> ActuatorDecisionEvent {
    ActuatorDecisionEvent::local(
        "memorystatus:memory_budget",
        format!("{name}:pid:{pid}"),
        cycle,
        outcome,
        "memory-budget",
        detail,
    )
}

/// Recovery-side PID-only native mutation guard. Both the fast recovered-PID
/// path and the EffectLedger TTL reconciler must require independent kernel
/// readback: a successful syscall is not a physical restore ACK. This cannot
/// make the PID-only syscall atomic against kernel PID recycling.
fn verified_recovered_memlimit_clear(
    expected_birth: (u64, u64),
    mut probe_birth: impl FnMut() -> (u64, u64),
    clear: impl FnOnce() -> Result<(), String>,
    mut readback: impl FnMut() -> Result<bool, String>,
) -> (ActuatorDecisionOutcome, String) {
    use apollo_engine::engine::effect_ledger::{
        memorystatus_errno, restore_pid_only_if_needed, ReconcileDisposition,
    };
    let mut clear_error = None;
    let mut read_error = None;
    let disposition = restore_pid_only_if_needed(
        expected_birth,
        || Some(probe_birth()),
        || match clear() {
            Ok(()) => (true, None),
            Err(error) => {
                let errno = memorystatus_errno(&error);
                clear_error = Some(error);
                (false, errno)
            }
        },
        || match readback() {
            Ok(matches) => Some(matches),
            Err(error) => {
                read_error = Some(error);
                None
            }
        },
    );
    match disposition {
        ReconcileDisposition::Reverted => (
            ActuatorDecisionOutcome::Reverted,
            "inactive limit cleared and independently read back as 0/0".into(),
        ),
        ReconcileDisposition::NoOp => (
            ActuatorDecisionOutcome::NoOp,
            "memlimit already at verified default; no physical mutation".into(),
        ),
        ReconcileDisposition::Failed => (
            ActuatorDecisionOutcome::Failed,
            clear_error
                .unwrap_or_else(|| "kernel readback disagrees with the default memlimit".into()),
        ),
        ReconcileDisposition::Blocked => (
            ActuatorDecisionOutcome::Blocked,
            read_error
                .or(clear_error)
                .unwrap_or_else(|| "memlimit restore identity or readback unavailable".into()),
        ),
    }
}

pub fn run_memory_budget(
    memory_pressure: f64,
    total_ram: u64,
    state: &SharedState,
    proc_snaps: &[ProcessSnapshot],
    mem_analyzer: &MemoryAnalyzer,
    budget_state: &mut MemoryBudgetState,
) {
    let _ = run_memory_budget_with_decisions(
        memory_pressure,
        total_ram,
        state,
        proc_snaps,
        mem_analyzer,
        budget_state,
        0,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn run_memory_budget_with_decisions(
    memory_pressure: f64,
    total_ram: u64,
    state: &SharedState,
    proc_snaps: &[ProcessSnapshot],
    mem_analyzer: &MemoryAnalyzer,
    budget_state: &mut MemoryBudgetState,
    cycle: u64,
) -> MemoryBudgetTickOutput {
    let mut output = MemoryBudgetTickOutput::default();
    // 1. Update Pressure Zone with explicit hysteresis.
    let next_zone = match budget_state.current_zone {
        PressureZone::Normal => {
            if memory_pressure >= ELEVATED_ENTER_PRESSURE {
                PressureZone::Elevated
            } else {
                PressureZone::Normal
            }
        }
        PressureZone::Elevated => {
            if memory_pressure >= CRITICAL_ENTER_PRESSURE {
                PressureZone::Critical
            } else if memory_pressure <= ELEVATED_EXIT_PRESSURE {
                PressureZone::Normal
            } else {
                PressureZone::Elevated
            }
        }
        PressureZone::Critical => {
            if memory_pressure <= CRITICAL_EXIT_PRESSURE {
                PressureZone::Elevated
            } else {
                PressureZone::Critical
            }
        }
    };
    let zone_changed = next_zone != budget_state.current_zone;
    if zone_changed {
        tracing::info!(
            target: "apollo.memory_budget",
            old_zone = ?budget_state.current_zone,
            new_zone = ?next_zone,
            pressure = memory_pressure,
            "pressure_zone_changed"
        );
        // Mark exit from Critical to enable HysteresisRecovery on subsequent hints.
        if budget_state.current_zone == PressureZone::Critical
            && next_zone != PressureZone::Critical
        {
            budget_state.last_critical_exit_at = Some(Instant::now());
        }
    }
    budget_state.current_zone = next_zone;

    // The Normal zone cannot issue NEW jetsam limits. A previous physical
    // limit still needs the existing guarded recovery path, even at Normal.
    let Some(budget_input_cap) =
        budget_input_cap_for_recovery(next_zone, budget_state.last_applied_limits.len())
    else {
        return output;
    };

    // 2. Decide if we should evaluate budgets this cycle.
    let now = Instant::now();
    let time_since_last = budget_state
        .last_evaluated_at
        .map(|t| now.duration_since(t))
        .unwrap_or(Duration::from_secs(u64::MAX));

    let rate_limit = memory_budget_enforcement_interval(next_zone);

    // Evaluate if zone changed, adaptive time passed, or if we just entered Critical (bypass).
    // Entering Critical triggers immediate action, but with a cooldown to prevent
    // "bang-bang" oscillation (e.g. 0.79-0.81 bouncing).
    let time_since_last_bypass = budget_state
        .last_critical_bypass_at
        .map(|t| now.duration_since(t))
        .unwrap_or(Duration::from_secs(u64::MAX));

    let entering_critical = zone_changed && next_zone == PressureZone::Critical;
    let bypass_cooldown_ok = time_since_last_bypass >= CRITICAL_BYPASS_COOLDOWN;

    let force_eval =
        zone_changed || time_since_last >= rate_limit || (entering_critical && bypass_cooldown_ok);

    if entering_critical && bypass_cooldown_ok {
        budget_state.last_critical_bypass_at = Some(now);
    }

    // TASK_VM_INFO is one Mach round trip per process. Respect the zone
    // interval before building inputs so an elevated but stable machine does
    // not issue up to 30 calls on every daemon cycle. A zone edge still
    // evaluates immediately, including Critical transitions.
    if !force_eval {
        return output;
    }
    budget_state.last_evaluated_at = Some(now);

    let usage_guard = state.usage.lock_recover();
    let budget_inputs: Vec<ProcessBudgetInput> = proc_snaps
        .iter()
        .take(budget_input_cap)
        .filter(|s| s.rss_bytes > 50 * 1024 * 1024)
        .map(|s| {
            let (presence, interactive) = usage_guard
                .usage_model
                .entries()
                .get(&s.name.to_ascii_lowercase())
                .map(|e| (e.presence_ema, e.interactive_ema))
                .unwrap_or((0.1, 0.0));
            // Use real WSS from TASK_VM_INFO when available,
            // fall back to fault-rate heuristic.
            let wss_bytes = query_memory_profile(s.pid)
                .map(|p| p.working_set_bytes)
                .unwrap_or_else(|| {
                    let fault_rate = mem_analyzer.major_fault_rate(s.pid);
                    if fault_rate > 50.0 {
                        (s.rss_bytes as f64 * 1.3) as u64
                    } else {
                        s.rss_bytes
                    }
                });
            ProcessBudgetInput {
                pid: s.pid,
                name: s.name.clone(),
                rss_bytes: s.rss_bytes,
                working_set_bytes: wss_bytes,
                is_foreground: s.has_gui_window && s.secs_since_foreground == 0,
                is_build_tool: is_build_tool_name(&s.name),
                presence_ema: presence,
                interactive_ema: interactive,
            }
        })
        .collect();
    drop(usage_guard);

    // GC dead PIDs from history.
    let live_pids: std::collections::HashSet<u32> = proc_snaps.iter().map(|s| s.pid).collect();
    budget_state
        .last_applied_limits
        .retain(|pid, _| live_pids.contains(pid));

    let budgets = memory_budget::compute_budgets(total_ram, &budget_inputs);
    for budget in budgets.iter().filter(|b| b.over_budget) {
        use apollo_engine::engine::process_identity::ProcessIdentity;
        let Some(identity) = ProcessIdentity::from_pid(budget.pid).filter(|identity| {
            identity.matches_exact(Some(&budget.name), identity.start_sec, identity.start_usec)
        }) else {
            continue;
        };
        let birth = (identity.start_sec, identity.start_usec);
        let last_limit = budget_state
            .last_applied_limits
            .get(&budget.pid)
            .filter(|(applied_birth, _)| *applied_birth == birth)
            .map(|(_, limit)| *limit);
        let limit_delta = last_limit
            .map(|l| (l as i64 - budget.inactive_limit_mb as i64).unsigned_abs())
            .unwrap_or(u64::MAX);

        // Significant change: >15% change in limit AND at least 50MiB.
        // Prevents jitter in budget computation from triggering syscalls.
        let significant_change = limit_delta > (last_limit.unwrap_or(0) / 7).max(50);

        if force_eval || significant_change {
            let Some(_memlimit_native_slot_guard) = memory_budget_memlimit_slot_admits_birth(
                budget.pid,
                birth,
                apollo_engine::engine::effect_ledger::try_begin_global_actuator_slots,
            ) else {
                // A previous process incarnation still owns the physical
                // rollback slot. Do not mutate the recycled PID or replace
                // the old checkpointed undo with this new budget policy.
                output.decision_events.push(memory_budget_event(
                    budget.pid,
                    &budget.name,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "physical memlimit undo slot belongs to another PID birth",
                ));
                continue;
            };
            let effect =
                apollo_engine::engine::effect_ledger::AppliedEffect::Memlimit { pid: budget.pid };
            let prior = jetsam_control::get_memlimit(budget.pid).ok().map(|value| {
                (
                    value.memlimit_active,
                    value.memlimit_inactive,
                    value.memlimit_active_attr,
                    value.memlimit_inactive_attr,
                )
            });
            let same_owner = apollo_engine::engine::effect_ledger::is_global_owner_for_birth(
                &effect,
                "memory-budget: jetsam inactive limit",
                birth,
            );
            let durable_same_owner = same_owner
                && apollo_engine::engine::effect_ledger::has_native_undo_prewrite_global(
                    effect, birth,
                )
                .unwrap_or(false);
            if !memlimit_preimage_restorable(prior, durable_same_owner)
                || apollo_engine::engine::daemon_helpers::pid_start_time(budget.pid) != birth
            {
                output.decision_events.push(memory_budget_event(
                    budget.pid,
                    &budget.name,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "memlimit preimage unavailable, nondefault unowned, or PID birth changed",
                ));
                continue;
            }
            let apply_result = memlimit_set_after_durable_prewrite(
                || {
                    apollo_engine::engine::effect_ledger::arm_native_undo_prewrite_global(
                        effect,
                        birth,
                        "memory-budget: jetsam inactive limit",
                    )
                    .map_err(|error| error.to_string())
                },
                || {
                    if apollo_engine::engine::daemon_helpers::pid_start_time(budget.pid) != birth {
                        return Err("native-prewrite:PID birth changed before XNU memlimit".into());
                    }
                    jetsam_control::set_memlimit(
                        budget.pid,
                        0, // active: unlimited (don't kill foreground)
                        budget.inactive_limit_mb,
                    )
                },
            );
            if let Err(error) = apply_result {
                let refused = error.starts_with("native-prewrite:")
                    || apollo_engine::engine::effect_ledger::memorystatus_permission_refusal(
                        &error,
                    );
                output.decision_events.push(memory_budget_event(
                    budget.pid,
                    &budget.name,
                    cycle,
                    if refused {
                        ActuatorDecisionOutcome::Blocked
                    } else {
                        ActuatorDecisionOutcome::Failed
                    },
                    if refused {
                        format!("protected process: inactive limit apply refused: {error}")
                    } else {
                        format!("inactive limit apply failed: {error}")
                    },
                ));
                continue;
            }
            // Strangler-fig (phase-2): also record the memlimit in the
            // unified EffectLedger so the periodic reconcile pass provides a
            // TTL-based safety-net reversal (set_memlimit(pid, 0, 0)). The
            // bespoke recovered-pid sweep below is the fast revert; the
            // ledger catches the slow path where it never runs (daemon
            // restart, the pid never re-evaluated under budget). Re-applying
            // refreshes the TTL, so a continuously-over-budget process is
            // never spuriously cleared. last_applied_limits stays the source
            // of truth for the significant-change dedup above.
            let native_ack =
                native_memlimit_matches_for_birth(budget.pid, birth, budget.inactive_limit_mb);
            let applied_credit =
                apollo_engine::engine::effect_ledger::commit_verified_native_effect(
                    true,
                    native_ack,
                    || {
                        apollo_engine::engine::effect_ledger::record_global(
                            effect,
                            apollo_engine::engine::effect_ledger::DEFAULT_TTL,
                            birth,
                            "memory-budget: jetsam inactive limit",
                        );
                        apollo_engine::engine::effect_ledger::is_global_owner_for_birth(
                            &effect,
                            "memory-budget: jetsam inactive limit",
                            birth,
                        )
                    },
                );
            // The native write may have taken effect even if the readback is
            // unknown: preserve local restoration history and the exact
            // EffectLedger undo. Only separate XNU readback earns Applied.
            budget_state
                .last_applied_limits
                .insert(budget.pid, (birth, budget.inactive_limit_mb as u64));
            budget_state.last_applied_at = Some(now);
            output.decision_events.push(memory_budget_event(
                budget.pid,
                &budget.name,
                cycle,
                if applied_credit {
                    ActuatorDecisionOutcome::Applied
                } else {
                    ActuatorDecisionOutcome::Blocked
                },
                if applied_credit {
                    format!(
                        "inactive_limit_mb={}, native-XNU-ACK",
                        budget.inactive_limit_mb
                    )
                } else {
                    "possible memlimit mutation; native readback/undo ownership unverified".into()
                },
            ));

            tracing::info!(
                target: "apollo.memory_budget",
                pid = budget.pid,
                name = %budget.name,
                limit_mb = budget.inactive_limit_mb,
                zone = ?next_zone,
                "memlimit_applied"
            );
        } else if time_since_last < rate_limit {
            tracing::debug!(
                target: "apollo.memory_budget",
                pid = budget.pid,
                name = %budget.name,
                ?time_since_last,
                ?rate_limit,
                "memlimit_skipped_due_to_cooldown"
            );
        } else {
            tracing::debug!(
                target: "apollo.memory_budget",
                pid = budget.pid,
                name = %budget.name,
                limit_delta,
                "memlimit_skipped_no_significant_delta"
            );
        }
    }

    // Fight-hunt fix (2026-06-10): clear limits for RECOVERED processes.
    // The loop above only touches over-budget pids; a process that shrank
    // back under budget kept its kernel memlimit forever. When its
    // legitimate workload later grew (user opens a big project), the stale
    // inactive limit had jetsam kill it in the background (EXC_RESOURCE) —
    // mysterious app deaths. 0/0 = unlimited (kernel default semantics).
    let over_budget_pids: std::collections::HashSet<u32> = budgets
        .iter()
        .filter(|b| b.over_budget)
        .map(|b| b.pid)
        .collect();
    let recovered = recovered_pids(&budget_state.last_applied_limits, &over_budget_pids);
    for pid in recovered {
        let (expected, _) = budget_state.last_applied_limits[&pid];
        let live = apollo_engine::engine::daemon_helpers::pid_start_time(pid);
        if live.0 == 0 {
            continue;
        }
        if live != expected {
            budget_state.last_applied_limits.remove(&pid);
            continue;
        }
        let name = budget_inputs
            .iter()
            .find(|input| input.pid == pid)
            .map_or("unknown", |input| input.name.as_str());
        let effect = apollo_engine::engine::effect_ledger::AppliedEffect::Memlimit { pid };
        // Never clear a different producer's active limit, even if its PID
        // and family match our stale local history. Keep our local record
        // until verified or explicitly invalidated by changed birth above.
        let (disposition, detail) = with_exclusive_memlimit_restoration(
            memory_budget_memlimit_slot_admits_birth(
                pid,
                expected,
                apollo_engine::engine::effect_ledger::try_begin_global_actuator_slots,
            ),
            || {
                if !apollo_engine::engine::effect_ledger::is_global_owner_for_birth(
                    &effect,
                    "memory-budget: jetsam inactive limit",
                    expected,
                ) {
                    return (
                        ActuatorDecisionOutcome::Blocked,
                        "physical memlimit recovery has no exact active ledger owner".into(),
                    );
                }
                verified_recovered_memlimit_clear(
                    expected,
                    || apollo_engine::engine::daemon_helpers::pid_start_time(pid),
                    || jetsam_control::set_memlimit(pid, 0, 0),
                    || {
                        jetsam_control::get_memlimit(pid)
                            .map(|actual| actual.matches_nonfatal_inactive_limit(0))
                    },
                )
            },
        )
        .unwrap_or((
            ActuatorDecisionOutcome::Blocked,
            "memlimit restoration deferred: physical slot reserved by another writer".into(),
        ));
        match disposition {
            ActuatorDecisionOutcome::Reverted => {
                budget_state.last_applied_limits.remove(&pid);
                // The periodic reconciler owns durable retirement. Do not
                // treat this root event as an exact causal child receipt.
                tracing::info!(
                    target: "apollo.memory_budget",
                    pid,
                    "memlimit_cleared_recovered"
                );
                let event = memory_budget_event(
                    pid,
                    name,
                    cycle,
                    fast_memlimit_terminal_receipt(true, true),
                    format!(
                        "{detail}; physically verified but EffectLedger/WAL undo still pending"
                    ),
                );
                output.decision_events.push(event);
            }
            ActuatorDecisionOutcome::NoOp => {
                budget_state.last_applied_limits.remove(&pid);
                output.decision_events.push(memory_budget_event(
                    pid,
                    name,
                    cycle,
                    disposition,
                    detail,
                ));
            }
            other => {
                output
                    .decision_events
                    .push(memory_budget_event(pid, name, cycle, other, detail));
            }
        }
    }
    output
}

/// Fight-hunt fix (2026-06-10): pids holding a kernel memlimit that are no
/// longer over budget this evaluation — their limit must be cleared or a
/// later legitimate growth gets jetsam-killed in the background.
fn recovered_pids<T>(
    last_applied: &std::collections::HashMap<u32, T>,
    over_budget: &std::collections::HashSet<u32>,
) -> Vec<u32> {
    last_applied
        .keys()
        .copied()
        .filter(|pid| !over_budget.contains(pid))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pass21_memlimit_fast_undo_waits_for_exclusive_writer_slot_and_durable_discharge() {
        let mut native_writes = 0;
        let blocked = with_exclusive_memlimit_restoration(Option::<()>::None, || {
            native_writes += 1;
            ActuatorDecisionOutcome::Reverted
        });
        assert!(
            blocked.is_none(),
            "inflight producer must prevent simultaneous memlimit rollback"
        );
        assert_eq!(
            native_writes, 0,
            "no exclusive reservation = no XNU mutation"
        );
        let healthy = with_exclusive_memlimit_restoration(Some(()), || {
            native_writes += 1;
            ActuatorDecisionOutcome::Reverted
        });
        assert_eq!(
            healthy,
            Some(ActuatorDecisionOutcome::Reverted),
            "legitimate settled same-birth rollback remains possible"
        );
        assert_eq!(native_writes, 1);
        assert_eq!(
            fast_memlimit_terminal_receipt(true, true),
            ActuatorDecisionOutcome::Blocked,
            "native 0/0 readback is not terminal Reverted while WAL/EffectLedger still owns undo"
        );
        assert_eq!(
            fast_memlimit_terminal_receipt(true, false),
            ActuatorDecisionOutcome::Reverted,
            "verified restoration with discharged undo can emit a terminal receipt"
        );
        assert_eq!(
            fast_memlimit_terminal_receipt(false, false),
            ActuatorDecisionOutcome::Blocked,
            "no native ACK is never a restoration"
        );
    }

    #[test]
    fn pass21_memlimit_wal_failure_must_never_invoke_memorystatus_setter() {
        let mut syscalls = 0;
        let refused = memlimit_set_after_durable_prewrite(
            || Err("disk sync unavailable".into()),
            || {
                syscalls += 1;
                Ok(())
            },
        );
        assert!(
            refused.is_err(),
            "fsync failure must veto the memlimit syscall"
        );
        assert_eq!(syscalls, 0, "prewrite failure must never reach XNU");
        assert!(memlimit_set_after_durable_prewrite(
            || Ok(()),
            || {
                syscalls += 1;
                Ok(())
            }
        )
        .is_ok());
        assert_eq!(syscalls, 1, "durable positive path must remain reachable");
    }

    #[test]
    fn pass21_memlimit_without_restorable_preimage_or_native_ack_never_credits_applied() {
        assert!(
            !memlimit_preimage_restorable(None, false),
            "unreadable prior is not a restorable preimage"
        );
        assert!(
            !memlimit_preimage_restorable(Some((0, 180, 0, 0)), false),
            "unowned nondefault XNU inactive limit must not be overwritten with undo 0/0"
        );
        assert!(
            !memlimit_preimage_restorable(Some((0, 0, 0, 1)), false),
            "nondefault XNU attributes cannot be silently lost by undo 0/0"
        );
        assert!(
            memlimit_preimage_restorable(Some((0, 0, 0, 0)), false),
            "unowned kernel-default baseline is restorable"
        );
        assert!(
            memlimit_preimage_restorable(Some((0, 180, 0, 0)), true),
            "an existing matching-owner lease can renew"
        );

        assert!(
            !memlimit_independent_applied_credit(None, true),
            "successful native set with unreadable readback is epistemically unknown"
        );
        assert!(
            !memlimit_independent_applied_credit(Some(false), true),
            "observed XNU disagreement vetoes credit"
        );
        assert!(
            !memlimit_independent_applied_credit(Some(true), false),
            "native ACK without exact owned undo must not be Applied"
        );
        assert!(
            memlimit_independent_applied_credit(Some(true), true),
            "both independent ACK and owned rollback license an applied receipt"
        );
    }

    #[test]
    fn pass21_memory_budget_replayed_undo_blocks_recycled_memlimit_before_native_write() {
        use apollo_engine::engine::effect_ledger::{AppliedEffect, EffectLedger};
        use std::time::Duration;

        let pid = 9_007_443;
        let old_birth = (61_001, 17);
        let reused_birth = (61_002, 17);
        let effect = AppliedEffect::Memlimit { pid };
        let mut original = EffectLedger::new();
        original.record(
            effect,
            Duration::from_secs(30),
            old_birth,
            "memory-budget: jetsam inactive limit",
        );
        let (replayed, stats) = EffectLedger::restore(original.persisted());
        assert_eq!(stats.restored, 1);
        assert!(
            !memory_budget_memlimit_slot_admits_birth(pid, reused_birth, |slots, birth| {
                replayed.actuator_slots_admit_birth(slots, birth)
            }),
            "a newly created B budget cannot overwrite A's pending memlimit undo"
        );
        assert!(
            memory_budget_memlimit_slot_admits_birth(pid, old_birth, |slots, birth| {
                replayed.actuator_slots_admit_birth(slots, birth)
            }),
            "same original PID birth keeps its legitimate renewal path"
        );
        assert!(replayed.has_recorded_effect_slot(&effect));
        assert_eq!(replayed.len(), 1);
        let empty = EffectLedger::new();
        assert!(memory_budget_memlimit_slot_admits_birth(
            pid,
            reused_birth,
            |slots, birth| { empty.actuator_slots_admit_birth(slots, birth) }
        ));
        assert!(!memory_budget_memlimit_slot_admits_birth(
            pid,
            (0, 0),
            |slots, birth| { empty.actuator_slots_admit_birth(slots, birth) }
        ));
    }
    use apollo_engine::engine::adaptive_governor::AdaptiveGovernor;
    use apollo_engine::engine::circuit_breaker::CircuitBreaker;
    use apollo_engine::engine::daemon_helpers::WakeRuntimeState;
    use apollo_engine::engine::daemon_state::{
        HardwareState, MetricsState, PolicyState, ProcessState, ReactorStatus, UsageDomainState,
        UsageTrackerState,
    };
    use apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome;
    use apollo_engine::engine::degradation::DegradationController;
    use apollo_engine::engine::mach_qos::MachQoSManager;
    use apollo_engine::engine::policy_store::LearnedPolicy;
    use apollo_engine::engine::profile_governor::ProfileGovernor;
    use apollo_engine::engine::sysctl_governor::SysctlGovernorStatus;
    use apollo_engine::engine::thermal_interrupt::ResourceInterruptState;
    use apollo_engine::engine::types::{LatencyTarget, OptimizationProfile, RuntimeMetrics};
    use apollo_engine::engine::usage_model::UsageModel;
    use std::collections::{HashMap, VecDeque};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::Condvar;
    use std::sync::{Arc, Mutex};

    fn mock_state() -> SharedState {
        SharedState {
            metrics: Arc::new(Mutex::new(MetricsState {
                metrics: RuntimeMetrics::default(),
                throttle_level: "balanced".to_string(),
                thermal_state: "nominal".to_string(),
                thermal_level_real: "nominal".to_string(),
                fast_tick_until: None,
                reactor_event_weight: 0.0,
                reactor_status: ReactorStatus::default(),
                survival_window:
                    apollo_engine::engine::survival_window::SurvivalActivationWindow::new(),
            })),
            policy: Arc::new(Mutex::new(PolicyState {
                profile: OptimizationProfile::BalancedRoot,
                governor: ProfileGovernor::new(OptimizationProfile::BalancedRoot),
                learned_policy: LearnedPolicy::default(),
                learned_policy_path: PathBuf::from("/tmp/apollo_mock_lp"),
                feedback_path: PathBuf::from("/tmp/apollo_mock_feedback"),
                adaptive_governor: AdaptiveGovernor::new(),
                latency_target: LatencyTarget::Normal,
                timeline: VecDeque::new(),
                circuit_breaker: CircuitBreaker::default(),
                degradation: DegradationController::default(),
            })),
            process: Arc::new(Mutex::new(ProcessState {
                last_blockers: Vec::new(),
                wake_state: WakeRuntimeState {
                    last_cycle_wallclock: chrono::Utc::now(),
                    last_wake_at: None,
                    post_wake_grace_until: None,
                    post_wake_policy: "normal".to_string(),
                    post_wake_reclaim_until: None,
                },
            })),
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
            usage: Arc::new(Mutex::new(UsageDomainState {
                usage_model: UsageModel::default(),
                usage_tracker: UsageTrackerState::default(),
                usage_model_path: PathBuf::from("/tmp/apollo_mock_um"),
                usage_events_path: PathBuf::from("/tmp/apollo_mock_ue"),
            })),
            frozen_state: Arc::new(Mutex::new(HashMap::new())),
            mach_qos: Arc::new(Mutex::new(MachQoSManager::new())),
            freeze_cooldown: Arc::new(Mutex::new(
                apollo_engine::engine::freeze_cooldown::FreezeCooldown::new(),
            )),
            throttle_refusal: Default::default(),
            micro_canary: Arc::new(Mutex::new(
                apollo_engine::engine::micro_canary::MicroCanary::new_disabled(1),
            )),
            effect_decay: Arc::new(Mutex::new(
                apollo_engine::engine::effect_decay::DecayWatchdog::new(),
            )),
            stop: Arc::new(AtomicBool::new(false)),
            revert_sysctls_requested: Arc::new(AtomicBool::new(false)),
            restore_frozen_requested: Arc::new(AtomicBool::new(false)),
            rsi_enabled: Arc::new(AtomicBool::new(true)),
            rsi_rollback_requested: Arc::new(AtomicBool::new(false)),
            cycle_condvar: Arc::new((Mutex::new(false), Condvar::new())),
            resource_interrupt: Arc::new(ResourceInterruptState::new()),
            subscribers: Arc::new(Mutex::new(Vec::new())),
            user_profile_path: PathBuf::from("/tmp/apollo_mock_user_profile"),
        }
    }

    #[test]
    fn recovered_pids_excludes_still_over_budget() {
        use std::collections::{HashMap, HashSet};
        let mut applied = HashMap::new();
        applied.insert(100u32, 600u64); // recovered
        applied.insert(200u32, 800u64); // still over budget
        let over: HashSet<u32> = [200u32].into_iter().collect();
        let rec = recovered_pids(&applied, &over);
        assert!(rec.contains(&100), "shrunk process must be cleared");
        assert!(!rec.contains(&200), "still-over-budget keeps its limit");
    }

    #[test]
    fn test_pressure_zone_hysteresis() {
        let mut state = MemoryBudgetState::default();
        let shared = mock_state();
        let analyzer = MemoryAnalyzer::new();
        assert_eq!(state.current_zone, PressureZone::Normal);

        // Entry to Elevated >= 0.65
        run_memory_budget(0.64, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Normal);

        run_memory_budget(0.65, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Elevated);

        // Exit from Elevated <= 0.55
        run_memory_budget(0.56, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Elevated);

        run_memory_budget(0.55, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Normal);
    }

    #[test]
    fn test_memory_budget_enforcement_intervals() {
        assert_eq!(
            memory_budget_enforcement_interval(PressureZone::Normal),
            Duration::from_secs(60)
        );
        assert_eq!(
            memory_budget_enforcement_interval(PressureZone::Elevated),
            Duration::from_secs(10)
        );
        assert_eq!(
            memory_budget_enforcement_interval(PressureZone::Critical),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn stable_zone_rate_limits_working_set_evaluation_even_without_actions() {
        let mut budget = MemoryBudgetState::default();
        let shared = mock_state();
        let analyzer = MemoryAnalyzer::new();

        run_memory_budget(0.65, 16 << 30, &shared, &[], &analyzer, &mut budget);
        let first = budget
            .last_evaluated_at
            .expect("zone entry evaluates immediately");
        assert!(budget.last_applied_at.is_none());

        run_memory_budget(0.66, 16 << 30, &shared, &[], &analyzer, &mut budget);
        assert_eq!(budget.last_evaluated_at, Some(first));
        assert!(budget.last_applied_at.is_none());
    }

    #[test]
    fn test_pressure_zone_hysteresis_hardened() {
        let mut state = MemoryBudgetState::default();
        let shared = mock_state();
        let analyzer = MemoryAnalyzer::new();

        // Entry to Elevated >= 0.65
        run_memory_budget(0.65, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Elevated);

        // Entry to Critical >= 0.80
        run_memory_budget(0.80, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Critical);

        // Exit Critical <= 0.74 (Hysteresis)
        run_memory_budget(0.75, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Critical);

        run_memory_budget(0.74, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Elevated);
    }

    #[test]
    fn test_critical_bypass_cooldown() {
        let mut state = MemoryBudgetState::default();
        let shared = mock_state();
        let analyzer = MemoryAnalyzer::new();
        let now = Instant::now();

        // 1. Initial bypass allowed
        // Step 1: Normal -> Elevated
        run_memory_budget(0.70, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Elevated);

        // Step 2: Elevated -> Critical (triggers bypass)
        run_memory_budget(0.81, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Critical);
        assert!(state.last_critical_bypass_at.is_some());
        let first_bypass = state.last_critical_bypass_at.unwrap();

        // 2. Drop to Elevated then back to Critical immediately
        run_memory_budget(0.70, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Elevated);

        run_memory_budget(0.81, 8589934592, &shared, &[], &analyzer, &mut state);
        // Bypass should NOT re-trigger because of cooldown
        assert_eq!(state.last_critical_bypass_at.unwrap(), first_bypass);

        // 3. Mock time passing for cooldown (20s)
        state.last_critical_bypass_at = Some(now - Duration::from_secs(21));
        run_memory_budget(0.70, 8589934592, &shared, &[], &analyzer, &mut state);
        run_memory_budget(0.81, 8589934592, &shared, &[], &analyzer, &mut state);
        // Bypass should re-trigger
        assert!(state.last_critical_bypass_at.unwrap() > first_bypass);
    }

    #[test]
    fn test_recovering_from_critical_window() {
        let mut state = MemoryBudgetState::default();
        let shared = mock_state();
        let analyzer = MemoryAnalyzer::new();

        // Fresh state — no Critical exit yet.
        assert!(!state.recovering_from_critical());

        // Drive Normal → Elevated → Critical → Elevated; expect last_critical_exit_at set.
        run_memory_budget(0.70, 8589934592, &shared, &[], &analyzer, &mut state);
        run_memory_budget(0.85, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Critical);
        assert!(state.last_critical_exit_at.is_none());

        // Exit Critical → Elevated should set last_critical_exit_at.
        run_memory_budget(0.70, 8589934592, &shared, &[], &analyzer, &mut state);
        assert_eq!(state.current_zone, PressureZone::Elevated);
        assert!(state.last_critical_exit_at.is_some());
        assert!(
            state.recovering_from_critical(),
            "should be recovering immediately after exit"
        );

        // Simulate 31s elapsed: recovery window closed.
        state.last_critical_exit_at = Some(Instant::now() - Duration::from_secs(31));
        assert!(
            !state.recovering_from_critical(),
            "should NOT be recovering after 30s window"
        );
    }

    #[test]
    fn memory_budget_receipts_distinguish_apply_and_clear_per_pid() {
        let applied = memory_budget_event(
            55,
            "compiler",
            7,
            ActuatorDecisionOutcome::Applied,
            "inactive limit applied",
        );
        let cleared = memory_budget_event(
            55,
            "compiler",
            8,
            ActuatorDecisionOutcome::Reverted,
            "inactive limit cleared",
        );

        assert_eq!(applied.proposal.action_key, "memorystatus:memory_budget");
        assert_eq!(applied.proposal.target, "compiler:pid:55");
        assert_eq!(cleared.outcome, ActuatorDecisionOutcome::Reverted);
    }

    #[test]
    fn recovered_memlimit_must_have_independent_kernel_readback_and_stable_birth() {
        let birth = (100, 42);
        // Already at verified default: NoOp with zero compensating writes.
        let mut writes = 0;
        let noop = verified_recovered_memlimit_clear(
            birth,
            || birth,
            || {
                writes += 1;
                Ok(())
            },
            || Ok(true),
        );
        assert_eq!(noop.0, ActuatorDecisionOutcome::NoOp);
        assert_eq!(writes, 0);

        // Non-default limit observed first, then cleared and independently read back.
        let mut writes = 0;
        let mut reads = 0;
        let result = verified_recovered_memlimit_clear(
            birth,
            || birth,
            || {
                writes += 1;
                Ok(())
            },
            || {
                reads += 1;
                Ok(reads >= 2)
            },
        );
        assert_eq!(result.0, ActuatorDecisionOutcome::Reverted);
        assert_eq!(writes, 1);
        assert!(result.1.contains("independently"));

        let mut writes = 0;
        let (outcome, _) = verified_recovered_memlimit_clear(
            birth,
            || (101, 42),
            || {
                writes += 1;
                Ok(())
            },
            || Ok(true),
        );
        assert_eq!(outcome, ActuatorDecisionOutcome::Blocked);
        assert_eq!(writes, 0, "wrong PID birth can never cross syscall seam");

        let mut probes = 0;
        let (outcome, _) = verified_recovered_memlimit_clear(
            birth,
            || {
                probes += 1;
                if probes == 1 {
                    birth
                } else {
                    (200, 42)
                }
            },
            || Ok(()),
            || Ok(true),
        );
        assert_eq!(outcome, ActuatorDecisionOutcome::Blocked);
        assert_eq!(probes, 2, "changed PID cannot claim readback ACK");

        for (read, expected) in [
            (Ok(false), ActuatorDecisionOutcome::Failed),
            (Err("unavailable".into()), ActuatorDecisionOutcome::Blocked),
        ] {
            let (actual, _) =
                verified_recovered_memlimit_clear(birth, || birth, || Ok(()), || read.clone());
            assert_eq!(actual, expected);
        }
        let mut reads = 0;
        let (failed, _) = verified_recovered_memlimit_clear(
            birth,
            || birth,
            || Err("kernel refused".into()),
            || {
                reads += 1;
                Ok(reads >= 2)
            },
        );
        assert_eq!(failed, ActuatorDecisionOutcome::Failed);
        let mut probes = 0;
        let mut reads = 0;
        let (blocked, _) = verified_recovered_memlimit_clear(
            birth,
            || {
                probes += 1;
                if probes < 3 {
                    birth
                } else {
                    (201, 42)
                }
            },
            || Ok(()),
            || {
                reads += 1;
                Ok(reads >= 2)
            },
        );
        assert_eq!(blocked, ActuatorDecisionOutcome::Blocked);
    }

    #[test]
    fn normal_zone_and_empty_budget_candidates_preserve_recovery_work_only() {
        assert_eq!(budget_input_cap_for_recovery(PressureZone::Normal, 0), None);
        assert_eq!(
            budget_input_cap_for_recovery(PressureZone::Normal, 1),
            Some(0),
            "prior physical limits require cleanup, but no new enforcement"
        );
        assert_eq!(
            budget_input_cap_for_recovery(PressureZone::Elevated, 0),
            Some(30)
        );
        // A formerly large process can fall below the 50MiB input threshold
        // while remaining a live PID with a tracked previous kernel limit.
        // The empty budget list must still identify its physical undo.
        let previously_applied = HashMap::from([(123_u32, ((50_u64, 7_u64), 96_u64))]);
        let none_over_budget = std::collections::HashSet::new();
        let no_new_budgets = memory_budget::compute_budgets(8 << 30, &[]);
        assert!(no_new_budgets.is_empty());
        assert_eq!(
            recovered_pids(&previously_applied, &none_over_budget),
            vec![123],
        );
    }
}

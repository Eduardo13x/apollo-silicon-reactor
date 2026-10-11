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
    pub last_applied_limits: HashMap<u32, u64>,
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

/// Enforce jetsam inactive limits for over-budget processes under memory pressure.
///
/// Includes hysteresis and rate-limiting to prevent "thrashing" syscall spam
/// when pressure oscillates around thresholds.
#[derive(Debug, Default)]
pub struct MemoryBudgetTickOutput {
    pub decision_events: CycleDecisionEvents,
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

    // Normal zone: no enforcement.
    if next_zone == PressureZone::Normal {
        return output;
    }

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
        .take(30)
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

    if budget_inputs.is_empty() {
        return output;
    }

    // GC dead PIDs from history.
    let live_pids: std::collections::HashSet<u32> = proc_snaps.iter().map(|s| s.pid).collect();
    budget_state
        .last_applied_limits
        .retain(|pid, _| live_pids.contains(pid));

    let budgets = memory_budget::compute_budgets(total_ram, &budget_inputs);
    for budget in budgets.iter().filter(|b| b.over_budget) {
        let last_limit = budget_state.last_applied_limits.get(&budget.pid).copied();
        let limit_delta = last_limit
            .map(|l| (l as i64 - budget.inactive_limit_mb as i64).unsigned_abs())
            .unwrap_or(u64::MAX);

        // Significant change: >15% change in limit AND at least 50MiB.
        // Prevents jitter in budget computation from triggering syscalls.
        let significant_change = limit_delta > (last_limit.unwrap_or(0) / 7).max(50);

        if force_eval || significant_change {
            let apply_result = jetsam_control::set_memlimit(
                budget.pid,
                0, // active: unlimited (don't kill foreground)
                budget.inactive_limit_mb,
            );
            if let Err(error) = apply_result {
                output.decision_events.push(memory_budget_event(
                    budget.pid,
                    &budget.name,
                    cycle,
                    ActuatorDecisionOutcome::Failed,
                    format!("inactive limit apply failed: {error}"),
                ));
                continue;
            }
            budget_state
                .last_applied_limits
                .insert(budget.pid, budget.inactive_limit_mb as u64);
            budget_state.last_applied_at = Some(now);
            output.decision_events.push(memory_budget_event(
                budget.pid,
                &budget.name,
                cycle,
                ActuatorDecisionOutcome::Applied,
                format!("inactive_limit_mb={}", budget.inactive_limit_mb),
            ));

            // Strangler-fig (phase-2): also record the memlimit in the
            // unified EffectLedger so the periodic reconcile pass provides a
            // TTL-based safety-net reversal (set_memlimit(pid, 0, 0)). The
            // bespoke recovered-pid sweep below is the fast revert; the
            // ledger catches the slow path where it never runs (daemon
            // restart, the pid never re-evaluated under budget). Re-applying
            // refreshes the TTL, so a continuously-over-budget process is
            // never spuriously cleared. last_applied_limits stays the source
            // of truth for the significant-change dedup above.
            let (start_sec, _) = apollo_engine::engine::daemon_helpers::pid_start_time(budget.pid);
            apollo_engine::engine::effect_ledger::record_global(
                apollo_engine::engine::effect_ledger::AppliedEffect::Memlimit { pid: budget.pid },
                apollo_engine::engine::effect_ledger::DEFAULT_TTL,
                start_sec,
                "memory-budget: jetsam inactive limit",
            );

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
        let name = budget_inputs
            .iter()
            .find(|input| input.pid == pid)
            .map_or("unknown", |input| input.name.as_str());
        if jetsam_control::set_memlimit(pid, 0, 0).is_ok() {
            budget_state.last_applied_limits.remove(&pid);
            // We reverted it ourselves — drop the ledger entry without a
            // second (redundant) undo on the next reconcile.
            apollo_engine::engine::effect_ledger::forget_global(
                &apollo_engine::engine::effect_ledger::AppliedEffect::Memlimit { pid },
            );
            tracing::info!(
                target: "apollo.memory_budget",
                pid,
                "memlimit_cleared_recovered"
            );
            output.decision_events.push(memory_budget_event(
                pid,
                name,
                cycle,
                ActuatorDecisionOutcome::Reverted,
                "inactive limit cleared",
            ));
        } else {
            output.decision_events.push(memory_budget_event(
                pid,
                name,
                cycle,
                ActuatorDecisionOutcome::Failed,
                "inactive limit clear failed",
            ));
        }
    }
    output
}

/// Fight-hunt fix (2026-06-10): pids holding a kernel memlimit that are no
/// longer over budget this evaluation — their limit must be cleared or a
/// later legitimate growth gets jetsam-killed in the background.
fn recovered_pids(
    last_applied: &std::collections::HashMap<u32, u64>,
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
}

//! # Daemon Action Pipeline — Filter Stage
//!
//! Pre-execution filter pipeline extracted from the daemon main loop as
//! part of the V1.1.0 Strangler Fig Wave 9 (Pass 1) [Fowler 2004].
//!
//! ## Scope (Pass 1)
//!
//! This module handles the **filter pipeline** that sits between
//! Phase 1 (budget-filtered action computation) and Phase 2 (action
//! execution).  It does NOT execute actions; it only reshapes the
//! `final_actions` vector according to:
//!
//! 1. **Circuit-breaker snapshot** (read-only) — samples the current
//!    breaker state so Phase 2 can skip execution when Open.
//! 2. **Degradation tier** — [Nygard 2018] Release It! circuit-breaker
//!    plus degradation composition. Updates the degradation controller
//!    with `new_failures = 0` at cycle start; new failures from
//!    execution are folded in *after* Phase 2 by the caller.
//! 3. **Cognitive gates** — [Lakshminarayanan 2017] + [Sutton 2018 §13]
//!    epistemic uncertainty gates downgrade the operation mode:
//!    - `observe_only` (uncertainty > 0.85) → `Observe`
//!    - `block_aggressive` (uncertainty > 0.70) → `Conservative`
//!
//!    Evaluated in this order (observe_only takes precedence).
//! 4. **Mode filter** — `Emergency`/`Observe`/`Conservative`/`Full`
//!    each keep a specific allowed-action set.
//! 5. **Causal QoS upgrade** — [Pearl 2009 §3] FreezeProcess →
//!    ThrottleProcess(aggressive) for CPU-dominant processes evidenced
//!    by the causal graph.
//! 6. **Throttle dedup** — skip `ThrottleProcess` for PIDs already
//!    throttled last cycle (prevents journal I/O saturation). This runs
//!    after causal upgrades so rewritten freezes cannot bypass it.
//!
//! ## Lock invariant
//!
//! The only mutex this helper touches is `state.policy`, which it
//! acquires briefly three times (breaker read, degradation update,
//! causal QoS is pure).  It does NOT touch `metrics`, `frozen_state`,
//! or `mach_qos` — those belong to the Phase 2 execution path the
//! caller still owns.
//!
//! ## Circuit-breaker attribution
//!
//! The breaker snapshot is read BEFORE the cognitive gates so the
//! breaker's degradation-tier input reflects the real cycle state,
//! but **no record_success / record_failure calls** are made here.
//! Those stay in Phase 2 where the breaker sees actual execution
//! outcomes — preserving attribution semantics [Nygard 2018].

use std::collections::HashSet;

use apollo_engine::collector::SystemSnapshot;
use apollo_engine::engine::circuit_breaker::CircuitState;
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::degradation::{DegradationInputs, OperationMode};
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::swap_reclaim::SwapRisk;
use apollo_engine::engine::types::RootAction;

use crate::cognitive_tick::CognitiveDecision;

/// Outcome of the filter pipeline.
///
/// Phase 2 consumes `filtered_actions` and uses `cb_is_open` / `op_mode`
/// to decide whether to skip execution or restrict it.
pub struct FilterOutcome {
    /// Actions surviving all filters, ready for Phase 2 execution.
    pub filtered_actions: Vec<RootAction>,
    /// Circuit-breaker open snapshot — Phase 2 skips execution when true.
    pub cb_is_open: bool,
    /// Effective degradation tier after cognitive-gate downgrade.
    pub op_mode: OperationMode,
    /// Count of FreezeProcess actions rewritten to ThrottleProcess this cycle.
    pub causal_qos_upgrades: u32,
    /// Root proposals suppressed before dispatch, retained for exact blocked
    /// or no-op decision receipts.
    pub blocked_actions: Vec<(RootAction, &'static str)>,
}

/// Previous-cycle throttled PIDs (dedup across cycles).
///
/// Static Mutex preserves the original single-instance semantics when
/// the dedup logic lived inline in `main.rs`.  The daemon only has one
/// hot loop, so there's no contention — the Mutex is just for
/// static-init safety.
static PREV_THROTTLED: std::sync::Mutex<Option<HashSet<u32>>> = std::sync::Mutex::new(None);

fn upgrade_causal_qos_actions(
    actions: Vec<RootAction>,
    causal_qos_names: &HashSet<String>,
    cognitively_authorized_freezes: &HashSet<(u32, u64, u64)>,
) -> (Vec<RootAction>, u32) {
    if causal_qos_names.is_empty() {
        return (actions, 0);
    }

    let mut upgrades = 0u32;
    let actions = actions
        .into_iter()
        .map(|action| match action {
            RootAction::FreezeProcess {
                pid,
                name,
                reason,
                start_sec,
                start_usec,
                decision_reason,
            } if causal_qos_names.contains(name.as_str())
                && !cognitively_authorized_freezes.contains(&(pid, start_sec, start_usec)) =>
            {
                upgrades += 1;
                RootAction::ThrottleProcess {
                    pid,
                    name,
                    aggressive: true,
                    reason: format!("{reason} [causal:qos]"),
                    start_sec,
                    start_usec,
                    decision_reason,
                }
            }
            other => other,
        })
        .collect();

    (actions, upgrades)
}

fn dedup_throttle_actions(
    actions: Vec<RootAction>,
    previous: &HashSet<u32>,
) -> (Vec<RootAction>, HashSet<u32>, Vec<RootAction>) {
    let mut this_cycle = HashSet::new();
    let mut allowed = Vec::with_capacity(actions.len());
    let mut blocked = Vec::new();
    for action in actions {
        if let RootAction::ThrottleProcess { pid, .. } = &action {
            this_cycle.insert(*pid);
            if previous.contains(pid) {
                blocked.push(action);
                continue;
            }
        }
        allowed.push(action);
    }
    (allowed, this_cycle, blocked)
}

fn filter_actions_for_mode(
    actions: Vec<RootAction>,
    op_mode: OperationMode,
) -> (Vec<RootAction>, Vec<(RootAction, &'static str)>) {
    let reason = match op_mode {
        OperationMode::Emergency => "operation-mode-emergency",
        OperationMode::Observe => "operation-mode-observe",
        OperationMode::Conservative => "operation-mode-conservative",
        OperationMode::Full => return (actions, Vec::new()),
    };
    let mut allowed = Vec::with_capacity(actions.len());
    let mut blocked = Vec::new();
    for action in actions {
        // Delegates to OperationMode so the tier policy lives in one place.
        // This used to be a second, inline copy that had already drifted from
        // the predicates in degradation.rs.
        let admitted = op_mode.admits(&action);
        if admitted {
            allowed.push(action);
        } else {
            blocked.push((action, reason));
        }
    }
    (allowed, blocked)
}

/// Run the filter pipeline.
///
/// Must be called after Phase 1 (which produces `final_actions`) and
/// before Phase 2 (which consumes `FilterOutcome.filtered_actions`).
///
/// # Parameters
/// - `final_actions` — actions surviving Phase 1 budget enforcement.
/// - `state` — for the `policy` mutex (circuit breaker + degradation).
/// - `snapshot` — used to read `kernel_task` CPU for degradation input.
/// - `prev_cog_decision` — last-cycle cognitive decision; gates current cycle.
/// - `causal_qos_names` — process names flagged as CPU-dominant by the
///   causal graph; their freezes are upgraded to QoS throttles.
/// - `swap_risk` — ODE physical model risk level; Critical/Overflow overrides
///   `observe_only` gate from Observe to Conservative so swap-pressure actions
///   are never fully suppressed by epistemic uncertainty alone.
pub fn run_filter_pipeline(
    final_actions: Vec<RootAction>,
    state: &SharedState,
    snapshot: &SystemSnapshot,
    prev_cog_decision: Option<&CognitiveDecision>,
    causal_qos_names: &HashSet<String>,
    cognitively_authorized_freezes: &HashSet<(u32, u64, u64)>,
    swap_risk: SwapRisk,
) -> FilterOutcome {
    // ── Circuit breaker snapshot ─────────────────────────────────
    let (cb_is_open, cb_open_duration) = {
        let pg = state.policy.lock_recover();
        let is_open = *pg.circuit_breaker.state() == CircuitState::Open;
        let dur = pg.circuit_breaker.open_duration();
        (is_open, dur)
    };

    // ── Degradation pre-check ────────────────────────────────────
    // new_failures = 0 at cycle start; execution failures get folded
    // in by the caller AFTER Phase 2.
    let op_mode = {
        let kernel_cpu = snapshot
            .top_processes
            .iter()
            .find(|p| p.name == "kernel_task")
            .map(|p| p.cpu_usage as f64)
            .unwrap_or(0.0);
        let mut pg = state.policy.lock_recover();
        let inp = DegradationInputs {
            new_failures: 0,
            kernel_task_cpu_pct: kernel_cpu,
            circuit_open: cb_is_open,
            circuit_open_duration: cb_open_duration,
        };
        pg.degradation.update(&inp).clone()
    };

    // ── Cognitive gates ──────────────────────────────────────────
    // Order matters: observe_only is evaluated before block_aggressive
    // because "no actions" strictly dominates "no aggressive actions".
    // [Lakshminarayanan 2017] predictive-uncertainty action inhibition
    // [Sutton 2018 §13] reduce action scope under high policy uncertainty
    //
    // ODE arbiter: when the physical swap model signals Critical or Overflow,
    // epistemic uncertainty may not suppress all actions — the ODE provides
    // physical certainty that overrides behavioral uncertainty.
    //
    // Inaction Death Spiral defense (NotebookLM round-2 finding 2026-05-10):
    // After commit 5e39c97 added W_GUARD=0.20 to the composite, the
    // guard tower's own over-protection signal can drive composite past
    // observe_only (0.85) even when SwapRisk is still Safe — the ODE
    // hasn't yet caught up to slow-growing raw pressure. Add raw pressure
    // ≥0.80 as a second physical override so a high-pressure / low-velocity
    // scenario can't lock the system into pure-observation mode.
    // [Garcia & Fernandez 2015] safe RL — constraint violations bypass uncertainty gates.
    let raw_pressure_critical = snapshot.pressure.memory_pressure >= 0.80;
    let ode_physical_critical =
        matches!(swap_risk, SwapRisk::Critical | SwapRisk::Overflow) || raw_pressure_critical;
    let op_mode =
        if prev_cog_decision.is_some_and(|d| d.observe_only) && op_mode == OperationMode::Full {
            if ode_physical_critical {
                // ODE override: floor at Conservative so freeze/throttle survive.
                tracing::debug!(
                    "cognitive gate: observe_only overridden by ODE physical Critical \
                 → OperationMode::Conservative"
                );
                OperationMode::Conservative
            } else {
                tracing::debug!("cognitive gate: observe_only → OperationMode::Observe");
                OperationMode::Observe
            }
        } else if prev_cog_decision.is_some_and(|d| d.block_aggressive)
            && op_mode == OperationMode::Full
        {
            tracing::debug!("cognitive gate: block_aggressive → OperationMode::Conservative");
            OperationMode::Conservative
        } else {
            op_mode
        };

    // ── Mode filter ──────────────────────────────────────────────
    let (filtered_actions, mut blocked_actions) =
        filter_actions_for_mode(final_actions, op_mode.clone());

    // ── Causal QoS upgrade ───────────────────────────────────────
    // FreezeProcess → ThrottleProcess for CPU-dominant processes.
    // This must precede throttle dedup: otherwise every converted freeze is
    // invisible to PREV_THROTTLED and repeats its Mach calls and journal entry.
    // No-op when `causal_qos_names` is empty (cold start or no
    // CPU-dominant evidence yet — defaults to the safe SIGSTOP path).
    // [Pearl 2009 §3] mediation analysis
    // [Nygard 2018] bulkhead: least-invasive first
    let (filtered_actions, causal_qos_upgrades) = upgrade_causal_qos_actions(
        filtered_actions,
        causal_qos_names,
        cognitively_authorized_freezes,
    );

    // Throttle dedup must see both native and causally upgraded throttles.
    // Without this, recurring proposals repeat Mach calls and journal writes.
    let filtered_actions = {
        let previous = PREV_THROTTLED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default();
        let (deduped, this_cycle, dropped) = dedup_throttle_actions(filtered_actions, &previous);
        *PREV_THROTTLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(this_cycle);
        blocked_actions.extend(
            dropped
                .into_iter()
                .map(|action| (action, "previous-cycle-throttle-dedup")),
        );
        deduped
    };

    FilterOutcome {
        filtered_actions,
        cb_is_open,
        op_mode,
        causal_qos_upgrades,
        blocked_actions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::audit_types::DecisionReason;

    fn freeze(pid: u32, name: &str) -> RootAction {
        RootAction::freeze_full(
            pid,
            name.to_string(),
            "pressure candidate",
            10,
            20,
            DecisionReason::PressureContext,
        )
    }

    #[test]
    fn causal_qos_upgrade_runs_before_throttle_dedup() {
        let names = HashSet::from(["background-worker".to_string()]);
        let (upgraded, count) = upgrade_causal_qos_actions(
            vec![freeze(42, "background-worker")],
            &names,
            &HashSet::new(),
        );

        assert_eq!(count, 1);
        assert!(matches!(
            upgraded.as_slice(),
            [RootAction::ThrottleProcess {
                pid: 42,
                aggressive: true,
                ..
            }]
        ));

        let previous = HashSet::from([42]);
        let (deduped, proposed_this_cycle, blocked) = dedup_throttle_actions(upgraded, &previous);
        assert!(deduped.is_empty(), "converted throttle must respect dedup");
        assert_eq!(blocked.len(), 1);
        assert!(
            proposed_this_cycle.contains(&42),
            "dedup state must remember recurring proposals"
        );
    }

    #[test]
    fn causal_qos_upgrade_leaves_unmatched_freeze_unchanged() {
        let names = HashSet::from(["other-worker".to_string()]);
        let (actions, count) = upgrade_causal_qos_actions(
            vec![freeze(7, "background-worker")],
            &names,
            &HashSet::new(),
        );

        assert_eq!(count, 0);
        assert!(matches!(
            actions.as_slice(),
            [RootAction::FreezeProcess { pid: 7, .. }]
        ));
    }

    #[test]
    fn causal_qos_upgrade_preserves_cognitively_authorized_freeze_family() {
        let names = HashSet::from(["background-worker".to_string()]);
        let protected = HashSet::from([(42, 10, 20)]);
        let (actions, count) =
            upgrade_causal_qos_actions(vec![freeze(42, "background-worker")], &names, &protected);

        assert_eq!(count, 0);
        assert!(matches!(
            actions.as_slice(),
            [RootAction::FreezeProcess { pid: 42, .. }]
        ));
    }

    #[test]
    fn causal_qos_upgrade_then_host_regression_withholds_the_throttle() {
        use apollo_engine::engine::learning_pipeline::ActionKind;
        use apollo_engine::engine::outcome_tracker::{ExperienceMemory, ExperienceRecord};

        let harmful = ExperienceRecord {
            process_name: "Notes".into(),
            pressure_at_action: 0.50,
            pressure_drop: 0.05,
            effective: true,
            action_type: Some(ActionKind::Throttle),
            fluidity_delta: -0.40,
            ..Default::default()
        };
        let mut regressing = ExperienceMemory::new(8);
        let mut clean_memory = ExperienceMemory::new(8);
        for _ in 0..3 {
            regressing.push(harmful.clone());
            clean_memory.push(ExperienceRecord {
                fluidity_delta: 0.0,
                stall_fraction_delta: 0.0,
                ..harmful.clone()
            });
        }
        let names = HashSet::from(["Notes".to_string()]);
        let (upgraded, count) =
            upgrade_causal_qos_actions(vec![freeze(9, "Notes")], &names, &HashSet::new());
        assert_eq!(count, 1);
        let (kept, dropped) = crate::daemon_action_safety::partition_host_regressed_throttles(
            upgraded.clone(),
            &regressing,
            0.50,
        );
        assert!(kept.is_empty());
        assert_eq!(
            dropped[0].1,
            crate::daemon_action_safety::HOST_UX_REGRESSION
        );
        let (kept_clean, dropped_clean) =
            crate::daemon_action_safety::partition_host_regressed_throttles(
                upgraded,
                &clean_memory,
                0.50,
            );
        assert_eq!(kept_clean.len(), 1);
        assert!(dropped_clean.is_empty());
    }

    #[test]
    fn mode_filter_retains_blocked_actions_for_receipts() {
        let (allowed, blocked) = filter_actions_for_mode(
            vec![
                freeze(7, "background-worker"),
                RootAction::unfreeze(
                    8,
                    "foreground-worker",
                    "recovery",
                    DecisionReason::PressureContext,
                ),
            ],
            OperationMode::Emergency,
        );

        assert!(matches!(
            allowed.as_slice(),
            [RootAction::UnfreezeProcess { pid: 8, .. }]
        ));
        assert!(matches!(
            blocked.as_slice(),
            [(
                RootAction::FreezeProcess { pid: 7, .. },
                "operation-mode-emergency"
            )]
        ));
    }

    #[test]
    fn throttle_dedup_returns_the_suppressed_action() {
        let previous = HashSet::from([42]);
        let action = RootAction::throttle(
            42,
            "worker",
            false,
            "repeat",
            DecisionReason::PressureContext,
        );

        let (allowed, proposed, blocked) = dedup_throttle_actions(vec![action], &previous);

        assert!(allowed.is_empty());
        assert!(proposed.contains(&42));
        assert!(matches!(
            blocked.as_slice(),
            [RootAction::ThrottleProcess { pid: 42, .. }]
        ));
    }
}

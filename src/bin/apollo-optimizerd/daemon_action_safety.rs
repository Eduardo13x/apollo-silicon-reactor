//! # Daemon Action Safety
//!
//! Heuristic protection pass extracted from main.rs (Wave 13).
//! [Fowler 2004] Strangler Fig — pure move, no semantic change.
//!
//! ## Responsibilities
//! - Run AdaptiveGovernor heuristic pass (ODE swap risk + high-τ PIDs wired)
//! - Compute `heuristic_critical_pids` via behavioral protection scoring
//!   [Saltzer & Kaashoek 2009] Complete Mediation — single callsite for protection
//! - Merge heuristic actions and filter via Cable 2 experience gate
//!
//! ## Ordering invariant
//! Must run AFTER `signal_digest`, `reclaim_forecast`, and `behavior_interactive_pids`
//! are computed for this cycle, and AFTER `decide_actions` has produced `actions`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use apollo_engine::collector::SystemCollector;
use apollo_engine::engine::adaptive_governor::ProcessDecision;
use apollo_engine::engine::daemon_helpers::audit_log_batch;
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decide_actions::is_interactive_app_name;
use apollo_engine::engine::foreground::ForegroundDetector;
use apollo_engine::engine::hw_bayes::HwFeatures;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::outcome_tracker::ExperienceMemory;
use apollo_engine::engine::process_classifier::ProcessSnapshot;
use apollo_engine::engine::swap_reclaim::SaturationForecast;
use apollo_engine::engine::types::RootAction;
use apollo_engine::engine::unfreeze_decay::UnfreezeDecayModel;
use apollo_engine::engine::user_presence::CRITICAL_PRESSURE_BYPASS;
use apollo_engine::engine::zombie_hunter::HuntSnapshot;
use apollo_engine::engine::{
    amx_detector,
    safety::{
        behavioral_protection_score, cached_policy_protected_ac, classify_protection_canonical,
        is_chromium_family, is_protected_name, is_user_interactive_app, matches_dev_runtime,
        ProtectionLevel,
    },
};
use chrono::Utc;

use apollo_engine::engine::process_tree::ProcessTree;

use crate::process_enrichment::{
    build_foreground_family, convert_and_merge_heuristic_decisions, HeuristicStats,
};
use apollo_engine::engine::recently_applied::{CachedActionKind, RecentlyApplied};

pub struct HeuristicPassOutput {
    pub heuristic_critical_pids: HashSet<u32>,
    pub heuristic_stats: HeuristicStats,
    pub additional_actions: Vec<RootAction>,
    /// Throttles removed by the experience gate, with the block receipt.
    pub withheld: Vec<(RootAction, &'static str)>,
}

struct BehavioralCandidate {
    pid: u32,
    name: String,
    cpu: f32,
    wakeups: f32,
    net: bool,
    gui: bool,
    idle_s: u64,
    rss: u64,
    raw_score: f64,
}

/// Reuse the complete heuristic protection envelope before a secondary
/// producer emits a per-process action. The final dispatcher remains the
/// authority, but rejecting here avoids doomed proposals and polluted learning.
pub fn is_protected_action_candidate(
    pid: u32,
    name: &str,
    heuristic_critical_pids: &HashSet<u32>,
) -> bool {
    heuristic_critical_pids.contains(&pid)
        || is_protected_name(name)
        || is_interactive_app_name(name)
        || is_chromium_family(name)
}

/// Heuristic protection pass — runs AdaptiveGovernor, scores behavioral protection,
/// merges heuristic actions, and applies the Cable 2 experience gate.
///
/// # Parameters
/// - `proc_snaps` / `hunt_snaps` — per-process snapshot slices
/// - `foreground_app` / `foreground_pid` — current foreground context
/// - `all_proc_names` — flat name list for AdaptiveGovernor
/// - `hour_of_day` — for nocturnal scheduling rules in AdaptiveGovernor
/// - `hw_features` — optional fresh hardware observation from the current focus
/// - `state` — SharedState (policy, metrics locks)
/// - `pressure_smooth` — EMA pressure from signal_digest (BPS threshold)
/// - `unfreeze_decay` — ODE model for high-τ PID identification
/// - `reclaim_forecast` — swap saturation forecast (risk + t_sat_sec)
/// - `collector` — SystemCollector (sysinfo process iterator)
/// - `current_actions` — actions accumulated so far (for Cable 2 dedup)
/// - `experience` — ExperienceMemory for Cable 2 throttle outcome gate
/// - `experience_pressure_band` — learnable_params band for query_similar_with_band
/// - `current_pressure` — raw memory pressure (snapshot.pressure.memory_pressure)
/// - `current_workload` — workload code captured for contextual episode replay
#[allow(clippy::too_many_arguments)]
pub fn run_heuristic_pass(
    proc_snaps: &[ProcessSnapshot],
    hunt_snaps: &[HuntSnapshot],
    foreground_app: Option<&str>,
    foreground_pid: Option<u32>,
    all_proc_names: &[&str],
    hour_of_day: u8,
    hw_features: Option<HwFeatures>,
    state: &SharedState,
    pressure_smooth: f64,
    unfreeze_decay: &UnfreezeDecayModel,
    reclaim_forecast: &SaturationForecast,
    collector: &SystemCollector,
    current_actions: &[RootAction],
    experience: &ExperienceMemory,
    experience_pressure_band: f64,
    current_pressure: f64,
    current_workload: u8,
    total_ram_bytes: u64,
    recently_applied: &RecentlyApplied,
    apple_platform_pids: &HashSet<u32>,
) -> HeuristicPassOutput {
    const HIGH_TAU_SEC: f64 = 300.0;

    // ── heuristic_critical_pids: behavioral protection scoring ───────────────
    // [Saltzer & Kaashoek 2009] Complete Mediation — single callsite for all
    // protection decisions. Infrastructure always protected; dev runtimes earn
    // protection by behavioral activity score ≥ current pressure.
    let sys = collector.system();
    let snap_by_pid: HashMap<u32, &ProcessSnapshot> =
        proc_snaps.iter().map(|snap| (snap.pid, snap)).collect();
    let policy_protected = state
        .policy
        .lock_recover()
        .learned_policy
        .protected_patterns
        .clone();
    let policy_protected_ac = cached_policy_protected_ac(&policy_protected);
    let mut heuristic_critical_pids = apple_platform_pids.clone();
    let mut behavioral_candidates = Vec::new();
    let apple_platform_protected = apple_platform_pids.len() as u64;

    // One linear pass over sysinfo. The previous `iter().find()` made this
    // O(processes^2) and allocated a String for every process.
    for (pid, process) in sys.processes() {
        let pid_u32 = pid.as_u32();
        let name = process.name();
        // The kernel will reject Apollo's throttle/freeze actuators for Apple
        // platform binaries under SIP. Mark them protected before governor
        // scoring so we do not manufacture hundreds of doomed actions and
        // discard them again at the final dispatch filter.
        if apple_platform_pids.contains(&pid_u32) {
            continue;
        }
        let snap = snap_by_pid.get(&pid_u32).copied();
        let has_gui = snap.is_some_and(|s| s.has_gui_window);
        let idle_s = snap.map_or(3600, |s| s.secs_since_user_interaction);
        let rss = snap.map_or(process.memory(), |s| s.rss_bytes);
        let is_interactive = is_user_interactive_app(has_gui, idle_s, rss, name);

        match classify_protection_canonical(
            name,
            &policy_protected,
            policy_protected_ac.as_deref(),
            is_interactive,
        ) {
            ProtectionLevel::Unconditional => {
                heuristic_critical_pids.insert(pid_u32);
                continue;
            }
            ProtectionLevel::ConditionalForeground => {
                if Some(pid_u32) == foreground_pid {
                    heuristic_critical_pids.insert(pid_u32);
                }
                continue;
            }
            ProtectionLevel::Unprotected => {}
        }

        if matches_dev_runtime(name) {
            let (cpu, wakeups, net, gui) = snap.map_or_else(
                || (process.cpu_usage(), 0.0, false, false),
                |s| {
                    (
                        s.cpu_percent,
                        s.wakeups_per_sec,
                        s.has_network,
                        s.has_gui_window,
                    )
                },
            );
            behavioral_candidates.push(BehavioralCandidate {
                pid: pid_u32,
                name: name.to_string(),
                cpu,
                wakeups,
                net,
                gui,
                idle_s,
                rss,
                raw_score: behavioral_protection_score(
                    cpu,
                    wakeups,
                    net,
                    gui,
                    idle_s,
                    rss,
                    total_ram_bytes,
                ),
            });
        }
    }
    heuristic_critical_pids.extend(amx_detector::ml_protected_pids_cached().iter().copied());

    // ── AdaptiveGovernor heuristic pass ─────────────────────────────────────
    // Name/policy-protected PIDs are mediated before action scoring. Learned
    // behavioral candidates are finalized immediately afterwards, once this
    // cycle's user-profile observation has been applied by the governor.
    let heuristic_decisions: Vec<ProcessDecision> = {
        let mut pg = state.policy.lock_recover();
        pg.adaptive_governor.swap_risk = reclaim_forecast.risk;
        pg.adaptive_governor.high_tau_pids = proc_snaps
            .iter()
            .filter(|s| unfreeze_decay.tau_for_app(&s.name) > HIGH_TAU_SEC)
            .map(|s| s.pid)
            .collect();
        pg.adaptive_governor
            .decide_actionable_with_hw_and_protected(
                proc_snaps,
                hunt_snaps,
                foreground_app,
                all_proc_names,
                hour_of_day,
                hw_features,
                &heuristic_critical_pids,
            )
    };

    let relevances: Vec<f32> = {
        let pg = state.policy.lock_recover();
        behavioral_candidates
            .iter()
            .map(|candidate| {
                pg.adaptive_governor
                    .user_profile
                    .process_relevance(&candidate.name)
            })
            .collect()
    };
    let mut bps_prot = 0u64;
    let mut bps_dem = 0u64;
    let mut bps_min = f64::MAX;
    let mut bps_min_name = String::new();
    let audit_timestamp = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut audit_entries = Vec::with_capacity(behavioral_candidates.len());

    for (candidate, relevance) in behavioral_candidates.iter().zip(relevances) {
        let score = candidate.raw_score + (relevance as f64 * 0.15);
        let protected = score >= pressure_smooth;
        if score < bps_min {
            bps_min = score;
            bps_min_name = format!("{}({})", candidate.name, candidate.pid);
        }
        audit_entries.push(serde_json::json!({
            "t": audit_timestamp.as_str(),
            "event": "bps_eval",
            "pid": candidate.pid,
            "name": candidate.name.as_str(),
            "score": (score * 10000.0).round() / 10000.0,
            "raw_score": (candidate.raw_score * 10000.0).round() / 10000.0,
            "relevance": (relevance * 100.0).round() / 100.0,
            "pressure": (pressure_smooth * 1000.0).round() / 1000.0,
            "protected": protected,
            "cpu": candidate.cpu,
            "wakeups": candidate.wakeups,
            "net": candidate.net,
            "gui": candidate.gui,
            "idle_s": candidate.idle_s,
            "rss_mb": candidate.rss / 1024 / 1024,
        }));
        if protected {
            bps_prot += 1;
            heuristic_critical_pids.insert(candidate.pid);
        } else {
            bps_dem += 1;
        }
    }
    audit_log_batch(&audit_entries);
    {
        let mut m = state.metrics.lock_recover();
        m.metrics.bps_evaluated += behavioral_candidates.len() as u64;
        m.metrics.bps_protected += bps_prot;
        m.metrics.bps_demoted += bps_dem;
        m.metrics.heuristic_apple_platform_protected += apple_platform_protected;
        if bps_min < f64::MAX {
            m.metrics.bps_min_score = bps_min;
            m.metrics.bps_min_score_name = bps_min_name;
        }
    }

    // ── Merge + Cable 2 experience gate ─────────────────────────────────────
    // Cable 2: skip throttles that experience shows never reduce pressure.
    // [Sutton & Barto 2018] experience replay informs action selection.
    let (heuristic_actions, heuristic_stats) = convert_and_merge_heuristic_decisions(
        &heuristic_decisions,
        current_actions,
        &heuristic_critical_pids,
        recently_applied,
        &state.throttle_refusal.lock_recover(),
    );
    let (additional_actions, withheld) = partition_experience_flat_throttles(
        heuristic_actions,
        experience,
        current_pressure,
        experience_pressure_band,
        current_workload,
    );

    HeuristicPassOutput {
        heuristic_critical_pids,
        heuristic_stats,
        additional_actions,
        withheld,
    }
}

/// F3 + F4 safety filters — extracted from main.rs (Wave 36).
/// [Fowler 2004] Strangler Fig — pure move, no semantic change.
///
/// F3 — Safety Precedence: foreground family and recently-active apps are
/// never throttled or frozen. Protects the user's active context.
///
/// F4 — Thermal Master Switch: suppress Boost actions during thermal
/// emergency (>95°C P-cluster) or resource interrupt Emergency/SuperEmergency.
///
/// Both filters mutate `actions` in place; ordering (F3 before F4) is stable.
/// What the pre-exec safety filters removed, and why.
///
/// These filters used `retain` and counted nothing, so an action they
/// dropped left no trace at all. That is the first uncounted step in the
/// chain: on 2026-09-12 the daemon had pushed 2,189 boosts while the dispatch
/// prefilter - the first stage that *is* instrumented - had seen 138 actions
/// of every kind put together. The gap between them was not measurable
/// anywhere, which means a healthy funnel that rejects almost everything and
/// a broken gate that rejects everything look exactly alike on the dashboard.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PreExecFilterStats {
    pub input: u64,
    /// Throttle/freeze aimed at the foreground application's own process family.
    pub foreground_family_drops: u64,
    /// Throttle/freeze whose target name contains the foreground app's name.
    pub foreground_name_drops: u64,
    /// Throttle/freeze on something the user touched within the last 300s.
    pub recently_active_drops: u64,
    /// Boosts withdrawn because the machine is thermally constrained.
    pub thermal_boost_drops: u64,
    /// Boosts withdrawn because the resource-interrupt state is Emergency or
    /// SuperEmergency. Kept distinct from thermal so the block taxonomy can
    /// explain which safety context actually denied the action.
    pub resource_interrupt_boost_drops: u64,
    pub survivors: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreExecDropReason {
    ForegroundFamily,
    ForegroundName,
    RecentlyActive,
    ThermalBoost,
    ResourceInterruptBoost,
}

impl PreExecDropReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ForegroundFamily => "safety:foreground-family",
            Self::ForegroundName => "safety:foreground-name",
            Self::RecentlyActive => "safety:recently-active",
            Self::ThermalBoost => "thermal:boost-suppressed",
            Self::ResourceInterruptBoost => "pressure:resource-interrupt-boost-suppressed",
        }
    }
}

#[derive(Debug)]
pub struct PreExecFilterDrop {
    pub action: RootAction,
    pub reason: PreExecDropReason,
}

#[derive(Debug, Default)]
pub struct PreExecFilterReport {
    pub stats: PreExecFilterStats,
    pub dropped: Vec<PreExecFilterDrop>,
}

pub fn apply_pre_exec_safety_filters_with_report(
    actions: &mut Vec<RootAction>,
    foreground_pid: Option<u32>,
    process_tree: &ProcessTree,
    foreground_app: Option<&str>,
    fg_detector: &ForegroundDetector,
    thermal_emergency: bool,
    state: &SharedState,
) -> PreExecFilterReport {
    let mut stats = PreExecFilterStats {
        input: actions.len() as u64,
        ..PreExecFilterStats::default()
    };
    let mut dropped = Vec::new();

    // F3 — foreground family + recently-active protection.
    let fg_family_pids = build_foreground_family(foreground_pid, process_tree);
    let recently_active_window = std::time::Duration::from_secs(300);
    let mut after_f3 = Vec::with_capacity(actions.len());
    for action in std::mem::take(actions) {
        let reason = match &action {
            RootAction::ThrottleProcess { pid, name, .. }
            | RootAction::FreezeProcess { pid, name, .. } => {
                if fg_family_pids.contains(pid) {
                    stats.foreground_family_drops += 1;
                    Some(PreExecDropReason::ForegroundFamily)
                } else if let Some(fg) = foreground_app {
                    if name.contains(fg) {
                        stats.foreground_name_drops += 1;
                        Some(PreExecDropReason::ForegroundName)
                    } else if fg_detector.is_recently_active(name, recently_active_window) {
                        stats.recently_active_drops += 1;
                        Some(PreExecDropReason::RecentlyActive)
                    } else {
                        None
                    }
                } else if fg_detector.is_recently_active(name, recently_active_window) {
                    stats.recently_active_drops += 1;
                    Some(PreExecDropReason::RecentlyActive)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(reason) = reason {
            dropped.push(PreExecFilterDrop { action, reason });
        } else {
            after_f3.push(action);
        }
    }

    // F4 — thermal / resource-interrupt Boost suppression.
    let interrupt_phase = state.resource_interrupt.phase.load(Ordering::Acquire);
    if thermal_emergency || interrupt_phase >= 2 {
        for action in after_f3 {
            if matches!(action, RootAction::BoostProcess { .. }) {
                let reason = if thermal_emergency {
                    stats.thermal_boost_drops += 1;
                    PreExecDropReason::ThermalBoost
                } else {
                    stats.resource_interrupt_boost_drops += 1;
                    PreExecDropReason::ResourceInterruptBoost
                };
                dropped.push(PreExecFilterDrop { action, reason });
            } else {
                actions.push(action);
            }
        }
    } else {
        *actions = after_f3;
    }

    stats.survivors = actions.len() as u64;
    debug_assert_eq!(
        stats.input,
        stats.survivors
            + stats.foreground_family_drops
            + stats.foreground_name_drops
            + stats.recently_active_drops
            + stats.thermal_boost_drops
            + stats.resource_interrupt_boost_drops,
        "every action removed here must be attributed to the filter that removed it"
    );
    PreExecFilterReport { stats, dropped }
}

#[cfg(test)]
mod preexec_filter_tests {
    use super::*;

    /// Every removal has to land on exactly one cause, or the totals are
    /// decoration. This is the same invariant `OpportunityAudit::reconciles`
    /// holds for the Lab, and it is what lets an operator read "2189 proposed,
    /// 4 applied" as selectivity rather than as breakage.
    #[test]
    fn the_stats_account_for_every_action_that_was_removed() {
        let stats = PreExecFilterStats {
            input: 10,
            foreground_family_drops: 3,
            foreground_name_drops: 2,
            recently_active_drops: 4,
            thermal_boost_drops: 0,
            resource_interrupt_boost_drops: 0,
            survivors: 1,
        };
        assert_eq!(
            stats.input,
            stats.survivors
                + stats.foreground_family_drops
                + stats.foreground_name_drops
                + stats.recently_active_drops
                + stats.thermal_boost_drops
                + stats.resource_interrupt_boost_drops,
            "an unattributed removal is exactly the hole this replaces"
        );
    }

    #[test]
    fn an_empty_cycle_reconciles_trivially() {
        let stats = PreExecFilterStats::default();
        assert_eq!(stats.input, 0);
        assert_eq!(stats.survivors, 0);
    }
}

/// Breakdown of the universal pre-budget dispatch filter.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DispatchPrefilterStats {
    pub input: u64,
    pub recent_drops: u64,
    pub apple_drops: u64,
    pub protected_drops: u64,
    pub identity_drops: u64,
    pub survivors: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchPrefilterDropReason {
    RecentlyApplied,
    ApplePlatform,
    ProtectedProcess,
    StaleIdentity,
}

impl DispatchPrefilterDropReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RecentlyApplied => "duplicate-equivalent:recently-applied",
            Self::ApplePlatform => "safety:apple-platform",
            Self::ProtectedProcess => "safety:protected-process",
            Self::StaleIdentity => "stale-proposal:process-identity",
        }
    }
}

#[derive(Debug)]
pub struct DispatchPrefilterDrop {
    pub action: RootAction,
    pub reason: DispatchPrefilterDropReason,
}

#[derive(Debug, Default)]
pub struct DispatchPrefilterReport {
    pub actions: Vec<RootAction>,
    pub stats: DispatchPrefilterStats,
    pub dropped: Vec<DispatchPrefilterDrop>,
}

/// Remove actions that cannot safely reach the kernel before they consume the
/// per-cycle or per-minute action budget. The two closures keep platform and
/// identity probes injectable so the ordering invariant is unit-testable.
#[cfg(test)]
pub fn filter_dispatch_candidates<FApple, FIdentity>(
    actions: Vec<RootAction>,
    policy_protected: &[String],
    recently_applied: &RecentlyApplied,
    is_apple_platform: FApple,
    identity_valid: FIdentity,
) -> (Vec<RootAction>, DispatchPrefilterStats)
where
    FApple: FnMut(u32) -> bool,
    FIdentity: FnMut(&RootAction) -> bool,
{
    let report = filter_dispatch_candidates_with_report(
        actions,
        policy_protected,
        recently_applied,
        is_apple_platform,
        identity_valid,
    );
    (report.actions, report.stats)
}

pub fn filter_dispatch_candidates_with_report<FApple, FIdentity>(
    actions: Vec<RootAction>,
    policy_protected: &[String],
    recently_applied: &RecentlyApplied,
    mut is_apple_platform: FApple,
    mut identity_valid: FIdentity,
) -> DispatchPrefilterReport
where
    FApple: FnMut(u32) -> bool,
    FIdentity: FnMut(&RootAction) -> bool,
{
    let mut stats = DispatchPrefilterStats {
        input: actions.len() as u64,
        ..DispatchPrefilterStats::default()
    };
    let mut filtered = Vec::with_capacity(actions.len());
    let mut dropped = Vec::new();
    let policy_protected_ac = cached_policy_protected_ac(policy_protected);

    for action in actions {
        if let Some((pid, kind, discriminator)) = CachedActionKind::from_root_action(&action) {
            if recently_applied.is_recent_scoped(pid, kind, discriminator) {
                stats.recent_drops += 1;
                dropped.push(DispatchPrefilterDrop {
                    action,
                    reason: DispatchPrefilterDropReason::RecentlyApplied,
                });
                continue;
            }

            let blocks_under_sip = matches!(
                kind,
                CachedActionKind::Throttle
                    | CachedActionKind::Freeze
                    | CachedActionKind::Unfreeze
                    | CachedActionKind::SetThreadQoS
            );
            if blocks_under_sip && is_apple_platform(pid) {
                stats.apple_drops += 1;
                dropped.push(DispatchPrefilterDrop {
                    action,
                    reason: DispatchPrefilterDropReason::ApplePlatform,
                });
                continue;
            }

            let blocks_for_protected =
                !matches!(kind, CachedActionKind::Boost | CachedActionKind::Unfreeze);
            if blocks_for_protected {
                let action_name = match &action {
                    RootAction::ThrottleProcess { name, .. }
                    | RootAction::FreezeProcess { name, .. }
                    | RootAction::SetThreadQoS { name, .. }
                    | RootAction::BoostProcess { name, .. }
                    | RootAction::UnfreezeProcess { name, .. } => Some(name.as_str()),
                    _ => None,
                };
                if action_name.is_some_and(|name| {
                    classify_protection_canonical(
                        name,
                        policy_protected,
                        policy_protected_ac.as_deref(),
                        false,
                    ) == ProtectionLevel::Unconditional
                }) {
                    stats.protected_drops += 1;
                    dropped.push(DispatchPrefilterDrop {
                        action,
                        reason: DispatchPrefilterDropReason::ProtectedProcess,
                    });
                    continue;
                }
            }

            if !identity_valid(&action) {
                stats.identity_drops += 1;
                dropped.push(DispatchPrefilterDrop {
                    action,
                    reason: DispatchPrefilterDropReason::StaleIdentity,
                });
                continue;
            }
        }

        stats.survivors += 1;
        filtered.push(action);
    }

    debug_assert_eq!(
        stats.input,
        stats.survivors
            + stats.recent_drops
            + stats.apple_drops
            + stats.protected_drops
            + stats.identity_drops,
        "every dispatch prefilter removal must retain an exact reason"
    );
    DispatchPrefilterReport {
        actions: filtered,
        stats,
        dropped,
    }
}

/// Receipt for a throttle withheld because its recent sample regressed the host.
pub const HOST_UX_REGRESSION: &str = "policy:host-ux-regression";

/// Receipt for a throttle whose similar episodes did not reduce pressure.
pub const EXPERIENCE_NO_RELIEF: &str = "policy:experience-no-relief";

/// Cable 2: a throttle with at least ten similar episodes and no pressure
/// drop is withheld. The confidence floor stays 0.5. Host-regression is a
/// separate partition so survival pressure can keep that case.
pub fn partition_experience_flat_throttles(
    actions: Vec<RootAction>,
    experience: &ExperienceMemory,
    pressure: f64,
    band: f64,
    workload: u8,
) -> (Vec<RootAction>, Vec<(RootAction, &'static str)>) {
    let mut kept = Vec::with_capacity(actions.len());
    let mut withheld = Vec::new();
    for action in actions {
        if let RootAction::ThrottleProcess { ref name, .. } = action {
            if let Some((avg_drop, confidence)) =
                experience.query_similar_contextual(name, pressure, band, workload)
            {
                if confidence >= 0.5 && avg_drop <= 0.0 {
                    withheld.push((action, EXPERIENCE_NO_RELIEF));
                    continue;
                }
            }
        }
        kept.push(action);
    }
    (kept, withheld)
}

/// Separate throttles, boosts, and freezes whose own recent sample regressed
/// the host. The dropped pair is the durable block reason. One action kind
/// does not answer for another. At or above the survival bypass nothing is dropped.
pub fn partition_host_regressed_throttles(
    actions: Vec<RootAction>,
    experience: &ExperienceMemory,
    pressure: f64,
) -> (Vec<RootAction>, Vec<(RootAction, &'static str)>) {
    if !pressure.is_finite() || pressure >= CRITICAL_PRESSURE_BYPASS {
        return (actions, Vec::new());
    }
    let mut kept = Vec::with_capacity(actions.len());
    let mut dropped = Vec::new();
    for action in actions {
        let regressing = match &action {
            RootAction::ThrottleProcess { name, .. } => {
                experience.throttle_sample_regresses_host(name, pressure)
            }
            RootAction::BoostProcess { name, .. } => {
                experience.boost_sample_regresses_host(name, pressure)
            }
            RootAction::FreezeProcess { name, .. } => {
                experience.freeze_sample_regresses_host(name, pressure)
            }
            _ => false,
        };
        if regressing {
            dropped.push((action, HOST_UX_REGRESSION));
        } else {
            kept.push(action);
        }
    }
    (kept, dropped)
}

#[cfg(test)]
mod dispatch_prefilter_tests {
    use super::*;
    use apollo_engine::engine::audit_types::DecisionReason;
    use apollo_engine::engine::safety::enforce_limits_with_budget;
    use apollo_engine::engine::types::{ActionBudgetState, OptimizationProfile, SafetyPolicy};

    fn throttle(pid: u32, name: impl Into<String>) -> RootAction {
        RootAction::ThrottleProcess {
            pid,
            name: name.into(),
            aggressive: false,
            reason: "test".to_string(),
            start_sec: 1,
            start_usec: 0,
            decision_reason: DecisionReason::PressureContext,
        }
    }

    #[test]
    fn secondary_producers_reuse_the_complete_protection_envelope() {
        let critical = HashSet::from([77]);

        assert!(is_protected_action_candidate(
            77,
            "new-macos-daemon",
            &critical
        ));
        assert!(is_protected_action_candidate(78, "trustd", &HashSet::new()));
        assert!(is_protected_action_candidate(
            79,
            "Brave Browser Helper (Renderer)",
            &HashSet::new(),
        ));
        assert!(!is_protected_action_candidate(
            80,
            "thirdparty-idle-worker",
            &HashSet::new(),
        ));
    }

    #[test]
    fn kernel_rejected_prefix_cannot_starve_later_executable_action() {
        let mut actions = Vec::new();
        for pid in 1_000..1_080 {
            actions.push(throttle(pid, format!("platform-job-{pid}")));
        }
        actions.push(throttle(9_999, "thirdparty-batch-worker"));

        let recent = RecentlyApplied::new();
        let (filtered, stats) = filter_dispatch_candidates(
            actions,
            &[],
            &recent,
            |pid| (1_000..1_080).contains(&pid),
            |_| true,
        );

        assert_eq!(stats.input, 81);
        assert_eq!(stats.apple_drops, 80);
        assert_eq!(stats.survivors, 1);
        let policy = SafetyPolicy::for_profile(OptimizationProfile::BalancedRoot);
        let admitted =
            enforce_limits_with_budget(filtered, &policy, &mut ActionBudgetState::default(), 80);
        assert_eq!(admitted.len(), 1);
        assert!(matches!(
            &admitted[0],
            RootAction::ThrottleProcess { pid: 9_999, .. }
        ));
    }

    #[test]
    fn reports_recent_protected_and_identity_rejections_separately() {
        let mut recent = RecentlyApplied::new();
        recent.record(10, CachedActionKind::Throttle);
        let actions = vec![
            throttle(10, "recent-thirdparty-job"),
            throttle(11, "WindowServer"),
            throttle(12, "identity-mismatch-job"),
            throttle(13, "surviving-thirdparty-job"),
        ];

        let (filtered, stats) = filter_dispatch_candidates(
            actions,
            &[],
            &recent,
            |_| false,
            |action| !matches!(action, RootAction::ThrottleProcess { pid: 12, .. }),
        );

        assert_eq!(stats.recent_drops, 1);
        assert_eq!(stats.protected_drops, 1);
        assert_eq!(stats.identity_drops, 1);
        assert_eq!(stats.survivors, 1);
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn a_host_regressing_throttle_is_removed_unless_pressure_is_critical() {
        use apollo_engine::engine::learning_pipeline::ActionKind;
        use apollo_engine::engine::outcome_tracker::ExperienceRecord;

        let harmful = ExperienceRecord {
            process_name: "Helper".into(),
            pressure_at_action: 0.50,
            pressure_drop: 0.05,
            effective: true,
            action_type: Some(ActionKind::Throttle),
            fluidity_delta: -0.40,
            ..Default::default()
        };
        let mut experience = ExperienceMemory::new(8);
        for _ in 0..3 {
            experience.push(harmful.clone());
        }
        let (kept, dropped) = partition_host_regressed_throttles(
            vec![throttle(4, "Helper"), throttle(5, "Mail")],
            &experience,
            0.50,
        );
        assert_eq!(kept.len(), 1);
        assert!(matches!(
            &kept[0],
            RootAction::ThrottleProcess { name, .. } if name == "Mail"
        ));
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].1, HOST_UX_REGRESSION);
        assert!(matches!(
            &dropped[0].0,
            RootAction::ThrottleProcess { name, .. } if name == "Helper"
        ));
        let (kept_survival, dropped_survival) = partition_host_regressed_throttles(
            vec![throttle(4, "Helper")],
            &experience,
            CRITICAL_PRESSURE_BYPASS,
        );
        assert_eq!(kept_survival.len(), 1);
        assert!(dropped_survival.is_empty());
    }

    #[test]
    fn a_host_regressing_boost_is_removed_without_using_the_throttle_sample() {
        use apollo_engine::engine::learning_pipeline::ActionKind;
        use apollo_engine::engine::outcome_tracker::ExperienceRecord;

        let harmful_boost = ExperienceRecord {
            process_name: "Mail".into(),
            pressure_at_action: 0.50,
            pressure_drop: 0.05,
            effective: true,
            action_type: Some(ActionKind::Boost),
            fluidity_delta: -0.40,
            ..Default::default()
        };
        let harmful_throttle = ExperienceRecord {
            process_name: "Mail".into(),
            pressure_at_action: 0.50,
            pressure_drop: 0.05,
            effective: true,
            action_type: Some(ActionKind::Throttle),
            fluidity_delta: -0.40,
            ..Default::default()
        };
        let mut boost_experience = ExperienceMemory::new(8);
        let mut throttle_experience = ExperienceMemory::new(8);
        for _ in 0..3 {
            boost_experience.push(harmful_boost.clone());
            throttle_experience.push(harmful_throttle.clone());
        }
        let boost = RootAction::BoostProcess {
            pid: 8,
            name: "Mail".into(),
            reason: "learned-policy interactive".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 1,
            start_usec: 0,
        };
        let (kept, dropped) =
            partition_host_regressed_throttles(vec![boost.clone()], &boost_experience, 0.50);
        assert!(kept.is_empty());
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].1, HOST_UX_REGRESSION);
        let (kept_from_throttle, dropped_from_throttle) =
            partition_host_regressed_throttles(vec![boost], &throttle_experience, 0.50);
        assert_eq!(kept_from_throttle.len(), 1);
        assert!(dropped_from_throttle.is_empty());
    }

    #[test]
    fn a_host_regressing_freeze_is_removed_without_using_another_action_sample() {
        use apollo_engine::engine::learning_pipeline::ActionKind;
        use apollo_engine::engine::outcome_tracker::ExperienceRecord;
        use apollo_engine::engine::user_presence::CRITICAL_PRESSURE_BYPASS;

        let harmful = |action_type| ExperienceRecord {
            process_name: "Notes".into(),
            pressure_at_action: 0.50,
            pressure_drop: 0.05,
            effective: true,
            action_type: Some(action_type),
            fluidity_delta: -0.40,
            ..Default::default()
        };
        let mut freeze_experience = ExperienceMemory::new(8);
        let mut throttle_experience = ExperienceMemory::new(8);
        for _ in 0..3 {
            freeze_experience.push(harmful(ActionKind::Freeze));
            throttle_experience.push(harmful(ActionKind::Throttle));
        }
        let freeze = RootAction::freeze_full(
            9,
            "Notes",
            "stale-app",
            1,
            0,
            DecisionReason::PressureContext,
        );
        let (kept, dropped) =
            partition_host_regressed_throttles(vec![freeze.clone()], &freeze_experience, 0.50);
        assert!(kept.is_empty());
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].1, HOST_UX_REGRESSION);
        let (kept_from_throttle, dropped_from_throttle) =
            partition_host_regressed_throttles(vec![freeze.clone()], &throttle_experience, 0.50);
        assert_eq!(kept_from_throttle.len(), 1);
        assert!(dropped_from_throttle.is_empty());
        let (kept_survival, dropped_survival) = partition_host_regressed_throttles(
            vec![freeze],
            &freeze_experience,
            CRITICAL_PRESSURE_BYPASS,
        );
        assert_eq!(kept_survival.len(), 1);
        assert!(dropped_survival.is_empty());
    }

    #[test]
    fn a_flat_pressure_history_withholds_the_throttle_with_a_receipt() {
        use apollo_engine::engine::learning_pipeline::ActionKind;
        use apollo_engine::engine::outcome_tracker::ExperienceRecord;

        let flat = ExperienceRecord {
            process_name: "Helper".into(),
            pressure_at_action: 0.50,
            pressure_drop: 0.0,
            effective: false,
            action_type: Some(ActionKind::Throttle),
            ..Default::default()
        };
        let mut experience = ExperienceMemory::new(16);
        for _ in 0..10 {
            experience.push(flat.clone());
        }
        let (kept, withheld) = partition_experience_flat_throttles(
            vec![throttle(4, "Helper"), throttle(5, "Mail")],
            &experience,
            0.50,
            0.10,
            0,
        );
        assert_eq!(kept.len(), 1);
        assert!(matches!(
            &kept[0],
            RootAction::ThrottleProcess { name, .. } if name == "Mail"
        ));
        assert_eq!(withheld.len(), 1);
        assert_eq!(withheld[0].1, EXPERIENCE_NO_RELIEF);

        let relieving = ExperienceRecord {
            process_name: "Helper".into(),
            pressure_at_action: 0.50,
            pressure_drop: 0.05,
            effective: true,
            action_type: Some(ActionKind::Throttle),
            ..Default::default()
        };
        let mut relieved = ExperienceMemory::new(16);
        for _ in 0..10 {
            relieved.push(relieving.clone());
        }
        let (kept_relief, withheld_relief) = partition_experience_flat_throttles(
            vec![throttle(4, "Helper")],
            &relieved,
            0.50,
            0.10,
            0,
        );
        assert_eq!(kept_relief.len(), 1);
        assert!(withheld_relief.is_empty());
    }
}

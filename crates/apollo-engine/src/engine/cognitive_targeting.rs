//! Targeting owned by [`crate::engine::cognitive_model::CognitiveCore`].
//!
//! `decide_actions` packs [`AdaptivePerception`] (candidates + features).
//! Only [`rank`] selects whom to Boost/Throttle/Freeze/ThreadQoS. Teachers
//! may nominate; they do not emit RootAction.

use crate::engine::audit_types::DecisionReason;
use crate::engine::cognitive_contract::{
    ActionNomination, BoundedProbability, CognitiveIdentity, CognitiveProcessTarget,
    EvidenceOrigin, ExpectedOutcome, ExpertId, IntentRationale, NominationSource, OutcomeDirection,
    ProcessIntent, SignalFamily, ThreadQosIntent, ThrottleIntent, UnifiedIntent,
};
use crate::engine::mach_qos::ThreadPattern;
use crate::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier, BOOST_HORIZON_CYCLES};
use crate::engine::thread_selfcounts::IpcClass;
use crate::engine::types::{BlockerScore, InteractiveContext, LatencyTarget, OptimizationProfile};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoostTarget {
    pub pid: u32,
    pub name: String,
    pub reason: String,
    pub decision_reason: DecisionReason,
    pub start_sec: u64,
    pub start_usec: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThrottleTarget {
    pub pid: u32,
    pub name: String,
    pub aggressive: bool,
    pub reason: String,
    pub decision_reason: DecisionReason,
    pub start_sec: u64,
    pub start_usec: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreezeTarget {
    pub pid: u32,
    pub name: String,
    pub reason: String,
    pub decision_reason: DecisionReason,
    pub start_sec: u64,
    pub start_usec: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadQosTarget {
    pub pid: u32,
    pub name: String,
    pub thread_id: u64,
    pub tier: String,
    pub affinity_tag: Option<u32>,
    pub reason: String,
    pub decision_reason: DecisionReason,
    pub start_sec: u64,
    pub start_usec: u64,
}

/// Internal ranked set. Not a RootAction and not executable.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AdaptiveIntent {
    pub boosts: Vec<BoostTarget>,
    pub throttles: Vec<ThrottleTarget>,
    pub freezes: Vec<FreezeTarget>,
    pub thread_qos: Vec<ThreadQosTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeacherProposal {
    pub pid: u32,
    pub name: String,
    pub start_sec: u64,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JetsamHint {
    pub pid: u32,
    pub name: String,
    pub rss: u64,
    pub freeze_gate: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadObservation {
    pub birth_usec: u64,
    pub pattern: ThreadPattern,
    pub hot: Vec<u64>,
    pub cold: Vec<u64>,
    pub thread_count: u32,
    pub active_count: u32,
}

pub(crate) struct ThreadProbeBudget(usize);

impl ThreadProbeBudget {
    pub(crate) fn new(profile: OptimizationProfile) -> Self {
        Self(match profile {
            OptimizationProfile::AggressiveRoot => 20,
            OptimizationProfile::SafeRoot => 4,
            OptimizationProfile::BalancedRoot => 10,
        })
    }

    pub(crate) fn can_probe(&self, obs: &ProcessObservation) -> bool {
        self.0 > 0 && !obs.critical && !obs.interactive && obs.cpu >= 15.0
    }

    pub(crate) fn account(&mut self, observation: Option<&ThreadObservation>) {
        let Some(t) = observation.filter(|t| t.thread_count >= 2) else {
            return;
        };
        let usable = match t.pattern {
            ThreadPattern::Runaway => t.hot.len(),
            ThreadPattern::Saturated | ThreadPattern::IoBound => t.cold.len(),
            ThreadPattern::Normal => t.hot.len().saturating_add(t.cold.len()),
        };
        self.0 = self.0.saturating_sub(usable);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessObservation {
    pub pid: u32,
    pub name: String,
    pub cpu: f32,
    pub rss: u64,
    pub start_sec: u64,
    pub critical: bool,
    pub habituated: bool,
    pub interactive: bool,
    pub background_noise: bool,
    pub acceleration_permitted: bool,
    pub can_hard_throttle: bool,
    pub can_freeze: bool,
    pub hard_protected: bool,
    pub softly_protected: bool,
    pub display_pipeline: bool,
    pub window_server: bool,
    pub ml_protected: bool,
    pub ipc: f64,
    pub wakeup_rate: f64,
    pub footprint_mb: f64,
    pub disk_mbps: f64,
    pub anomaly_score: f64,
    pub pattern_low_value: bool,
    pub hop_known: bool,
    pub hop_throttle_count: u32,
    pub hop_effectiveness: f64,
    pub hop_predicted_effectiveness: f64,
    pub hop_needs_exploration: bool,
    pub causal_throttle_conf: Option<f32>,
    pub world_throttle_do_nothing: bool,
    pub world_freeze_do_nothing: bool,
    pub freeze_cooldown: bool,
    pub learned_yield: Option<f64>,
    pub thread: Option<ThreadObservation>,
}

impl Default for ProcessObservation {
    fn default() -> Self {
        Self {
            pid: 0,
            name: String::new(),
            cpu: 0.0,
            rss: 0,
            start_sec: 0,
            critical: false,
            habituated: false,
            interactive: false,
            background_noise: false,
            acceleration_permitted: true,
            can_hard_throttle: true,
            can_freeze: true,
            hard_protected: false,
            softly_protected: false,
            display_pipeline: false,
            window_server: false,
            ml_protected: false,
            ipc: 0.0,
            wakeup_rate: 0.0,
            footprint_mb: 0.0,
            disk_mbps: 0.0,
            anomaly_score: 0.0,
            pattern_low_value: false,
            hop_known: false,
            hop_throttle_count: 0,
            hop_effectiveness: 0.0,
            hop_predicted_effectiveness: 0.0,
            hop_needs_exploration: false,
            causal_throttle_conf: None,
            world_throttle_do_nothing: false,
            world_freeze_do_nothing: false,
            freeze_cooldown: false,
            learned_yield: None,
            thread: None,
        }
    }
}

/// Candidates + features. Ranking is not representable here.
#[derive(Debug, Clone)]
pub struct AdaptivePerception {
    pub processes: Vec<ProcessObservation>,
    pub blockers: Vec<BlockerScore>,
    pub teacher_throttles: Vec<TeacherProposal>,
    pub context: InteractiveContext,
    pub effective_context: InteractiveContext,
    pub latency_target: LatencyTarget,
    pub profile: OptimizationProfile,
    pub skip_bg_throttle_user_active: bool,
    pub freeze_skip_by_user: bool,
    pub macos_handling: bool,
    pub macos_emit_jetsam_hints: bool,
    pub memory_pressure: f64,
    pub extreme_pressure: f64,
    pub swap_delta_bps: f64,
    pub swap_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub ram_total: u64,
    pub thrashing_score: f64,
    pub compressor_pressure: f64,
    pub dram_bandwidth_pct: f64,
    pub system_cpu_stalled: bool,
    pub gate_offset: f64,
    pub p_oom_30s: Option<f64>,
    pub memory_regime_corroborated: Option<bool>,
    pub survival_mode: bool,
}

impl AdaptivePerception {
    pub fn empty() -> Self {
        Self {
            processes: Vec::new(),
            blockers: Vec::new(),
            teacher_throttles: Vec::new(),
            context: InteractiveContext::InteractiveFocus,
            effective_context: InteractiveContext::InteractiveFocus,
            latency_target: LatencyTarget::Normal,
            profile: OptimizationProfile::BalancedRoot,
            skip_bg_throttle_user_active: false,
            freeze_skip_by_user: false,
            macos_handling: false,
            macos_emit_jetsam_hints: false,
            memory_pressure: 0.0,
            extreme_pressure: 0.78,
            swap_delta_bps: 0.0,
            swap_used_bytes: 0,
            swap_total_bytes: 0,
            ram_total: 0,
            thrashing_score: 0.0,
            compressor_pressure: 0.0,
            dram_bandwidth_pct: 0.0,
            system_cpu_stalled: false,
            gate_offset: 0.0,
            p_oom_30s: None,
            memory_regime_corroborated: None,
            survival_mode: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TargetingTrace {
    pub freeze_gate: String,
    pub low_value_skipped: Vec<String>,
    pub display_boosts_emitted: usize,
    pub jetsam_hints: Vec<JetsamHint>,
    pub janelia_opportunities_seen: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RankedSelection {
    pub intent: AdaptiveIntent,
    pub trace: TargetingTrace,
}

/// Deterministic native candidate features for the Unified planner. This is
/// deliberately not executable: it preserves the existing targeting rules as
/// teacher-quality nominations while one planner owns final admission.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetingFactors {
    pub selection: RankedSelection,
    pub candidate_count: usize,
}

impl TargetingFactors {
    /// Convert native targeting candidates into attributable inputs for the
    /// Unified planner. This is intentionally one-way: no executable
    /// `RootAction` can be constructed on this path.
    pub fn native_nominations(
        &self,
        identity: CognitiveIdentity,
        episode: u64,
    ) -> Result<Vec<ActionNomination>, &'static str> {
        let mut nominations = Vec::new();
        for target in &self.selection.intent.boosts {
            push_native_nomination(
                &mut nominations,
                identity,
                episode,
                target.pid,
                UnifiedIntent::ProcessBoost(process_intent(
                    target.pid,
                    &target.name,
                    target.start_sec,
                    target.start_usec,
                    &target.reason,
                    &target.decision_reason,
                )?),
                ActuatorObjective::Responsiveness,
            )?;
        }
        for target in &self.selection.intent.throttles {
            let process = process_intent(
                target.pid,
                &target.name,
                target.start_sec,
                target.start_usec,
                &target.reason,
                &target.decision_reason,
            )?;
            push_native_nomination(
                &mut nominations,
                identity,
                episode,
                target.pid,
                UnifiedIntent::ProcessThrottle(ThrottleIntent {
                    process,
                    aggressive: target.aggressive,
                }),
                ActuatorObjective::PressureRelief,
            )?;
        }
        for target in &self.selection.intent.freezes {
            push_native_nomination(
                &mut nominations,
                identity,
                episode,
                target.pid,
                UnifiedIntent::ProcessFreeze(process_intent(
                    target.pid,
                    &target.name,
                    target.start_sec,
                    target.start_usec,
                    &target.reason,
                    &target.decision_reason,
                )?),
                ActuatorObjective::Recovery,
            )?;
        }
        for target in &self.selection.intent.thread_qos {
            let process = process_intent(
                target.pid,
                &target.name,
                target.start_sec,
                target.start_usec,
                &target.reason,
                &target.decision_reason,
            )?;
            push_native_nomination(
                &mut nominations,
                identity,
                episode,
                target.pid,
                UnifiedIntent::ThreadQos(ThreadQosIntent {
                    process,
                    thread_id: target.thread_id,
                    tier: target.tier.clone(),
                    affinity_tag: target.affinity_tag,
                }),
                ActuatorObjective::Responsiveness,
            )?;
        }
        Ok(nominations)
    }
}

fn process_intent(
    pid: u32,
    name: &str,
    start_sec: u64,
    start_usec: u64,
    reason: &str,
    decision_reason: &DecisionReason,
) -> Result<ProcessIntent, &'static str> {
    Ok(ProcessIntent {
        target: CognitiveProcessTarget::try_new(pid, name.to_string(), start_sec, start_usec)?,
        rationale: IntentRationale {
            reason: reason.to_string(),
            decision_reason: decision_reason.clone(),
        },
    })
}

fn push_native_nomination(
    nominations: &mut Vec<ActionNomination>,
    identity: CognitiveIdentity,
    episode: u64,
    pid: u32,
    intent: UnifiedIntent,
    objective: ActuatorObjective,
) -> Result<(), &'static str> {
    let correlation_group = episode
        .checked_shl(32)
        .unwrap_or(u64::MAX)
        .saturating_add(pid as u64);
    let horizon_cycles = if matches!(&intent, UnifiedIntent::ProcessBoost(_)) {
        BOOST_HORIZON_CYCLES
    } else {
        2
    };
    nominations.push(ActionNomination::try_new(
        identity,
        NominationSource::NativeTargeting,
        EvidenceOrigin::try_new(
            episode,
            SignalFamily::Planning,
            ExpertId::Native,
            correlation_group,
        )?,
        intent,
        ExpectedOutcome {
            objective,
            direction: OutcomeDirection::Improve,
            horizon_cycles,
        },
        BoundedProbability::try_new(0.2)?,
        EvidenceTier::Bronze,
    )?);
    Ok(())
}

fn gate_e(swap_used: u64, swap_total: u64, memory_pressure: f64) -> bool {
    let swap_pct = if swap_total > 0 {
        swap_used as f64 / swap_total as f64
    } else {
        0.0
    };
    swap_pct >= 0.85 && memory_pressure >= 0.70
}

fn corroborate(gates_fired: bool, corroborated: Option<bool>) -> bool {
    gates_fired && corroborated.unwrap_or(true)
}

fn hrpo_throttle_skip(obs: &ProcessObservation, thermal: bool) -> Option<&'static str> {
    if !obs.hop_known || obs.hop_needs_exploration {
        return None;
    }
    if obs.hop_throttle_count >= 15 && obs.hop_effectiveness < 0.12 && !thermal {
        return Some("hrpo-skip");
    }
    if obs.hop_throttle_count >= 15 && !thermal {
        let mult =
            (0.5 * obs.hop_effectiveness + 0.5 * obs.hop_predicted_effectiveness).clamp(0.50, 1.0);
        if mult < 1.0 {
            let hash = obs
                .name
                .bytes()
                .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
            let admit_threshold = (mult * 1024.0) as u32;
            if (hash % 1024) >= admit_threshold {
                return Some("hrpo-graded");
            }
        }
    }
    None
}

fn hrpo_freeze_admits(obs: &ProcessObservation) -> bool {
    if obs.hop_needs_exploration {
        return true;
    }
    if !obs.hop_known || obs.hop_throttle_count < 15 {
        return true;
    }
    if obs.hop_effectiveness < 0.12 {
        return false;
    }
    let mult =
        (0.5 * obs.hop_effectiveness + 0.5 * obs.hop_predicted_effectiveness).clamp(0.50, 1.0);
    if mult >= 1.0 {
        return true;
    }
    let hash = obs
        .name
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    (hash % 1024) < (mult * 1024.0) as u32
}

/// Produce bounded native targeting factors. No [`RootAction`] is created.
pub fn rank_factors(perception: &AdaptivePerception) -> TargetingFactors {
    rank_with_veto(perception, &perception.teacher_throttles, |_, _| false)
}

#[derive(Clone, Copy)]
pub(crate) enum WorldVeto {
    Throttle,
    Freeze,
}

pub(crate) fn rank_with_veto(
    perception: &AdaptivePerception,
    teacher_throttles: &[TeacherProposal],
    mut consult: impl FnMut(WorldVeto, &ProcessObservation) -> bool,
) -> TargetingFactors {
    let mut intent = AdaptiveIntent::default();
    let mut trace = TargetingTrace {
        freeze_gate: "none".to_string(),
        ..TargetingTrace::default()
    };
    let thermal = matches!(perception.context, InteractiveContext::ThermalConstrained);
    let effective_thermal = matches!(
        perception.effective_context,
        InteractiveContext::ThermalConstrained
    );

    let blocker_boost_count = match perception.latency_target {
        LatencyTarget::Max => 3,
        LatencyTarget::Low => 1,
        LatencyTarget::Normal => 2,
    };
    for blocker in perception.blockers.iter().take(blocker_boost_count) {
        if !crate::engine::safety::acceleration_permitted(&blocker.name) {
            crate::engine::lse_counters::LSE_COUNTERS.inc_hard_protected_boost_skipped();
            trace
                .low_value_skipped
                .push(format!("hard-protected-boost-skip:{}", blocker.name));
            continue;
        }
        let (start_sec, start_usec) = crate::engine::daemon_helpers::pid_start_time(blocker.pid);
        intent.boosts.push(BoostTarget {
            pid: blocker.pid,
            name: blocker.name.clone(),
            reason: format!("wait-graph blocker score {:.2}", blocker.score),
            decision_reason: DecisionReason::WaitGraphBlocker,
            start_sec,
            start_usec,
        });
    }

    for obs in &perception.processes {
        if obs.critical || obs.habituated {
            continue;
        }
        if obs.interactive {
            if !obs.acceleration_permitted {
                crate::engine::lse_counters::LSE_COUNTERS.inc_hard_protected_boost_skipped();
                trace
                    .low_value_skipped
                    .push(format!("hard-protected-boost-skip:{}", obs.name));
                continue;
            }
            intent.boosts.push(BoostTarget {
                pid: obs.pid,
                name: obs.name.clone(),
                reason: "interactive focus boost".to_string(),
                decision_reason: DecisionReason::InteractiveFocus,
                start_sec: obs.start_sec,
                start_usec: 0,
            });
            continue;
        }
        if !obs.background_noise {
            continue;
        }
        if perception.skip_bg_throttle_user_active {
            trace
                .low_value_skipped
                .push(format!("user-active-skip:{}", obs.name));
            continue;
        }
        if obs.pattern_low_value {
            trace.low_value_skipped.push(obs.name.clone());
            continue;
        }
        if let Some(tag) = hrpo_throttle_skip(obs, thermal) {
            trace.low_value_skipped.push(format!("{tag}:{}", obs.name));
            continue;
        }
        if !thermal {
            if obs.causal_throttle_conf.is_some_and(|conf| conf < 0.20) {
                trace
                    .low_value_skipped
                    .push(format!("causal-skip:{}", obs.name));
                continue;
            }
            if obs.world_throttle_do_nothing || consult(WorldVeto::Throttle, obs) {
                crate::engine::lse_counters::LSE_COUNTERS.inc_world_model_dominance_skip();
                trace
                    .low_value_skipped
                    .push(format!("world-model-skip:{}", obs.name));
                continue;
            }
        }
        let ipc_class = IpcClass::from_ipc(obs.ipc);
        let system_memory_stressed = perception.dram_bandwidth_pct >= 0.80;
        if !ipc_class.safe_to_throttle() && !effective_thermal && !system_memory_stressed {
            trace
                .low_value_skipped
                .push(format!("ipc-protected:{}", obs.name));
            continue;
        }
        if !obs.can_hard_throttle {
            trace
                .low_value_skipped
                .push(format!("chromium-no-throttle:{}", obs.name));
            continue;
        }
        if perception.macos_handling {
            trace
                .low_value_skipped
                .push(format!("macos-handling-skip:{}", obs.name));
            continue;
        }
        let mut aggressive = match perception.effective_context {
            InteractiveContext::ThermalConstrained => true,
            InteractiveContext::BackgroundPressure => {
                ipc_class.safe_to_throttle_aggressive()
                    || matches!(perception.profile, OptimizationProfile::AggressiveRoot)
            }
            InteractiveContext::InteractiveFocus => {
                ipc_class.safe_to_throttle_aggressive()
                    && matches!(perception.profile, OptimizationProfile::AggressiveRoot)
            }
        };
        let is_wakeup_vampire = obs.wakeup_rate >= 100.0;
        let is_io_burst = obs.disk_mbps >= 5.0;
        let is_anomalous = obs.anomaly_score >= crate::engine::process_baseline::ANOMALY_THRESHOLD;
        let bandwidth_priority = perception.dram_bandwidth_pct >= 0.80 && obs.footprint_mb > 100.0;
        aggressive = aggressive
            || perception.system_cpu_stalled
            || is_wakeup_vampire
            || is_io_burst
            || is_anomalous;
        let (reason, decision_reason) = if is_anomalous {
            (
                format!(
                    "anomaly throttle (score={:.1}x baseline, ipc={:.2})",
                    obs.anomaly_score, obs.ipc
                ),
                DecisionReason::AnomalyDetected,
            )
        } else if is_io_burst {
            (
                format!(
                    "io-burst throttle ({:.1} MB/s writes, ipc={:.2})",
                    obs.disk_mbps, obs.ipc
                ),
                DecisionReason::IoBurst,
            )
        } else if is_wakeup_vampire {
            (
                format!(
                    "wakeup-vampire throttle ({:.0}/s wakeups, ipc={:.2})",
                    obs.wakeup_rate, obs.ipc
                ),
                DecisionReason::WakeupVampire,
            )
        } else if bandwidth_priority {
            (
                format!(
                    "dram-bw throttle (bw={:.0}%, footprint={:.0}MB, ipc={:.2})",
                    perception.dram_bandwidth_pct * 100.0,
                    obs.footprint_mb,
                    obs.ipc
                ),
                DecisionReason::DramBandwidth,
            )
        } else {
            (
                format!(
                    "ipc-aware throttle ({:?}, ipc={:.2})",
                    perception.context, obs.ipc
                ),
                DecisionReason::PressureContext,
            )
        };
        intent.throttles.push(ThrottleTarget {
            pid: obs.pid,
            name: obs.name.clone(),
            aggressive,
            reason,
            decision_reason,
            start_sec: obs.start_sec,
            start_usec: 0,
        });
    }

    for obs in perception.processes.iter().filter(|p| p.ml_protected) {
        if !obs.acceleration_permitted {
            crate::engine::lse_counters::LSE_COUNTERS.inc_hard_protected_boost_skipped();
            trace
                .low_value_skipped
                .push(format!("hard-protected-boost-skip:{}", obs.name));
            continue;
        }
        intent.boosts.push(BoostTarget {
            pid: obs.pid,
            name: obs.name.clone(),
            reason: "ML/AMX workload — P-core routing".to_string(),
            decision_reason: DecisionReason::MLWorkload,
            start_sec: obs.start_sec,
            start_usec: 0,
        });
    }

    let swap_delta_mb = perception.swap_delta_bps / (1024.0 * 1024.0);
    if swap_delta_mb >= 0.5 {
        let mut display_boosts: Vec<BoostTarget> = Vec::new();
        for obs in &perception.processes {
            if obs.display_pipeline {
                display_boosts.push(BoostTarget {
                    pid: obs.pid,
                    name: obs.name.clone(),
                    reason: format!("display pipeline — swap +{swap_delta_mb:.1} MB/s"),
                    decision_reason: DecisionReason::DisplayPipeline,
                    start_sec: obs.start_sec,
                    start_usec: 0,
                });
            }
        }
        trace.display_boosts_emitted = display_boosts.len();
        display_boosts.append(&mut intent.boosts);
        intent.boosts = display_boosts;
    }

    // Compositor CPU is workload, not proof of a scheduling bottleneck.
    // A real wait-graph blocker can still nominate it through the path above.

    let max_thread_actions = ThreadProbeBudget::new(perception.profile).0;
    let mut thread_actions_emitted = 0usize;
    for obs in &perception.processes {
        if thread_actions_emitted >= max_thread_actions {
            break;
        }
        let Some(thread) = obs.thread.as_ref() else {
            continue;
        };
        if obs.critical || obs.cpu < 15.0 || obs.interactive || thread.thread_count < 2 {
            continue;
        }
        match thread.pattern {
            ThreadPattern::Runaway => {
                for &idx in &thread.hot {
                    if thread_actions_emitted >= max_thread_actions {
                        break;
                    }
                    intent.thread_qos.push(ThreadQosTarget {
                        pid: obs.pid,
                        name: obs.name.clone(),
                        thread_id: idx,
                        tier: "utility".to_string(),
                        affinity_tag: None,
                        reason: format!(
                            "runaway thread #{} in {} (1 hot / {} threads)",
                            idx, obs.name, thread.thread_count
                        ),
                        decision_reason: DecisionReason::AnomalyDetected,
                        start_sec: obs.start_sec,
                        start_usec: thread.birth_usec,
                    });
                    thread_actions_emitted += 1;
                }
            }
            ThreadPattern::Saturated => {
                for &idx in &thread.cold {
                    if thread_actions_emitted >= max_thread_actions {
                        break;
                    }
                    intent.thread_qos.push(ThreadQosTarget {
                        pid: obs.pid,
                        name: obs.name.clone(),
                        thread_id: idx,
                        tier: "background".to_string(),
                        affinity_tag: None,
                        reason: format!(
                            "cold thread #{} in saturated {} ({}/{} active)",
                            idx, obs.name, thread.active_count, thread.thread_count
                        ),
                        decision_reason: DecisionReason::ThreadQoSRouting,
                        start_sec: obs.start_sec,
                        start_usec: thread.birth_usec,
                    });
                    thread_actions_emitted += 1;
                }
            }
            ThreadPattern::IoBound => {
                for &idx in &thread.cold {
                    if thread_actions_emitted >= max_thread_actions {
                        break;
                    }
                    intent.thread_qos.push(ThreadQosTarget {
                        pid: obs.pid,
                        name: obs.name.clone(),
                        thread_id: idx,
                        tier: "background".to_string(),
                        affinity_tag: None,
                        reason: format!(
                            "I/O-bound thread #{} in {} ({}/{} waiting)",
                            idx,
                            obs.name,
                            thread.cold.len(),
                            thread.thread_count,
                        ),
                        decision_reason: DecisionReason::ThreadQoSRouting,
                        start_sec: obs.start_sec,
                        start_usec: thread.birth_usec,
                    });
                    thread_actions_emitted += 1;
                }
            }
            ThreadPattern::Normal => {
                for &idx in &thread.hot {
                    if thread_actions_emitted >= max_thread_actions {
                        break;
                    }
                    intent.thread_qos.push(ThreadQosTarget {
                        pid: obs.pid,
                        name: obs.name.clone(),
                        thread_id: idx,
                        tier: "interactive".to_string(),
                        affinity_tag: None,
                        reason: format!(
                            "hot thread #{} in {} (cpu={:.1}%)",
                            idx, obs.name, obs.cpu
                        ),
                        decision_reason: DecisionReason::ThreadQoSRouting,
                        start_sec: obs.start_sec,
                        start_usec: thread.birth_usec,
                    });
                    thread_actions_emitted += 1;
                }
                for &idx in &thread.cold {
                    if thread_actions_emitted >= max_thread_actions {
                        break;
                    }
                    intent.thread_qos.push(ThreadQosTarget {
                        pid: obs.pid,
                        name: obs.name.clone(),
                        thread_id: idx,
                        tier: "background".to_string(),
                        affinity_tag: None,
                        reason: format!("cold thread #{} in {} (waiting)", idx, obs.name),
                        decision_reason: DecisionReason::ThreadQoSRouting,
                        start_sec: obs.start_sec,
                        start_usec: thread.birth_usec,
                    });
                    thread_actions_emitted += 1;
                }
            }
        }
    }

    match perception.context {
        InteractiveContext::BackgroundPressure | InteractiveContext::ThermalConstrained => {
            if perception.freeze_skip_by_user {
                trace.freeze_gate = "user-protected".to_string();
            }
            let swap_committed_gb = perception.swap_used_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            let gate_b_pressure = 0.75 + perception.gate_offset;
            let gate_b_swap_gb = if perception.gate_offset < 0.0 {
                0.7
            } else if perception.gate_offset > 0.0 {
                1.3
            } else {
                1.0
            };
            let gate_a = perception.memory_pressure >= perception.extreme_pressure
                && perception.swap_delta_bps > (2.0 * 1024.0 * 1024.0);
            let gate_b = perception.memory_pressure >= gate_b_pressure
                && swap_committed_gb >= gate_b_swap_gb;
            let gate_c = perception.thrashing_score > 5_000.0 && perception.memory_pressure >= 0.55;
            let swap_ratio_d = if perception.swap_total_bytes > 0 {
                perception.swap_used_bytes as f64 / perception.swap_total_bytes as f64
            } else {
                0.0
            };
            let gate_d = swap_ratio_d >= 0.70
                && perception.p_oom_30s.is_some_and(|risk| risk >= 0.35)
                && perception.memory_pressure >= 0.60;
            let gate_e = gate_e(
                perception.swap_used_bytes,
                perception.swap_total_bytes,
                perception.memory_pressure,
            );
            let gates_fired = corroborate(
                gate_a || gate_b || gate_c || gate_d || gate_e,
                perception.memory_regime_corroborated,
            );
            let mut extreme_freeze_ok = gates_fired && !perception.freeze_skip_by_user;
            let emit_jetsam_hints_instead = perception.macos_emit_jetsam_hints
                && gates_fired
                && !perception.freeze_skip_by_user;
            if perception.macos_handling {
                extreme_freeze_ok = false;
            }
            if extreme_freeze_ok || emit_jetsam_hints_instead {
                trace.freeze_gate = if gate_a {
                    "delta".to_string()
                } else if gate_b {
                    "committed".to_string()
                } else if gate_c {
                    "thrashing".to_string()
                } else if gate_d {
                    "swap-oom".to_string()
                } else {
                    "swap-pct".to_string()
                };
                let mut freeze_candidates: Vec<&ProcessObservation> = perception
                    .processes
                    .iter()
                    .filter(|obs| {
                        if obs.critical || obs.hard_protected {
                            return false;
                        }
                        if !perception.survival_mode && obs.softly_protected {
                            return false;
                        }
                        if !obs.can_freeze || obs.interactive {
                            return false;
                        }
                        if !perception.survival_mode {
                            if !hrpo_freeze_admits(obs) {
                                trace
                                    .low_value_skipped
                                    .push(format!("hrpo-freeze-skip:{}", obs.name));
                                return false;
                            }
                            if obs.world_freeze_do_nothing || consult(WorldVeto::Freeze, obs) {
                                crate::engine::lse_counters::LSE_COUNTERS
                                    .inc_world_model_dominance_skip();
                                trace
                                    .low_value_skipped
                                    .push(format!("world-model-skip:{}", obs.name));
                                return false;
                            }
                        }
                        true
                    })
                    .collect();
                freeze_candidates.sort_unstable_by(|a, b| {
                    let fa = if a.footprint_mb > 0.0 {
                        a.footprint_mb
                    } else {
                        a.rss as f64 / (1024.0 * 1024.0)
                    };
                    let fb = if b.footprint_mb > 0.0 {
                        b.footprint_mb
                    } else {
                        b.rss as f64 / (1024.0 * 1024.0)
                    };
                    fb.partial_cmp(&fa).unwrap_or(std::cmp::Ordering::Equal)
                });
                if trace.freeze_gate == "swap-pct" {
                    freeze_candidates.retain(|obs| !obs.freeze_cooldown);
                }
                for obs in freeze_candidates.into_iter().take(3) {
                    if emit_jetsam_hints_instead {
                        crate::engine::lse_counters::LSE_COUNTERS.inc_cooperation_jetsam_hint();
                        trace.jetsam_hints.push(JetsamHint {
                            pid: obs.pid,
                            name: obs.name.clone(),
                            rss: obs.rss,
                            freeze_gate: trace.freeze_gate.clone(),
                        });
                        continue;
                    }
                    let force_freeze_under_thrashing = gate_c;
                    if obs.cpu > 10.0 && !force_freeze_under_thrashing {
                        intent.throttles.push(ThrottleTarget {
                            pid: obs.pid,
                            name: obs.name.clone(),
                            aggressive: true,
                            reason: format!(
                                "extreme pressure RSS-rank cpu-active ({:.0}%) — throttle",
                                obs.cpu
                            ),
                            decision_reason: DecisionReason::PressureContext,
                            start_sec: obs.start_sec,
                            start_usec: 0,
                        });
                    } else {
                        let reason = if gate_c && obs.cpu > 10.0 {
                            format!(
                                "thrashing-flow freeze (cpu-active {:.0}%) under {:?}",
                                obs.cpu, perception.context
                            )
                        } else {
                            format!("extreme pressure RSS-rank under {:?}", perception.context)
                        };
                        intent.freezes.push(FreezeTarget {
                            pid: obs.pid,
                            name: obs.name.clone(),
                            reason,
                            decision_reason: DecisionReason::PressureContext,
                            start_sec: obs.start_sec,
                            start_usec: 0,
                        });
                    }
                }
            }
        }
        InteractiveContext::InteractiveFocus => {}
    }

    for proposal in teacher_throttles {
        if intent
            .throttles
            .iter()
            .any(|t| t.pid == proposal.pid && t.name == proposal.name)
        {
            continue;
        }
        let obs = perception.processes.iter().find(|p| p.pid == proposal.pid);
        if let Some(obs) = obs {
            if obs.critical || obs.interactive || !obs.can_hard_throttle {
                continue;
            }
        }
        intent.throttles.push(ThrottleTarget {
            pid: proposal.pid,
            name: proposal.name.clone(),
            aggressive: false,
            reason: format!("teacher:{}", proposal.source),
            decision_reason: DecisionReason::MLWorkload,
            start_sec: proposal.start_sec,
            start_usec: 0,
        });
    }

    trace.janelia_opportunities_seen = (intent.freezes.len() + intent.throttles.len()) as u64;
    TargetingFactors {
        selection: RankedSelection { intent, trace },
        candidate_count: perception.processes.len() + perception.blockers.len(),
    }
}

/// Compatibility projection for the legacy Core during the ownership
/// migration. New callers should consume [`rank_factors`] directly.
pub fn rank(perception: &AdaptivePerception) -> RankedSelection {
    rank_factors(perception).selection
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrity_compositor_load_alone_is_not_a_responsiveness_opportunity() {
        for cpu in [0.0, 21.0, 80.0, 200.0] {
            let mut perception = AdaptivePerception::empty();
            perception.processes.push(ProcessObservation {
                pid: 42,
                name: "WindowServer".into(),
                window_server: true,
                cpu,
                start_sec: 1,
                ..ProcessObservation::default()
            });
            assert!(
                rank(&perception).intent.boosts.is_empty(),
                "CPU {cpu} is not measured backlog"
            );
        }
    }

    #[test]
    fn integrity_pressure_display_support_and_foreground_remain_available() {
        let mut perception = AdaptivePerception::empty();
        perception.swap_delta_bps = 1024.0 * 1024.0;
        perception.processes.push(ProcessObservation {
            pid: 42,
            name: "Dock".into(),
            display_pipeline: true,
            start_sec: 1,
            ..ProcessObservation::default()
        });
        perception.processes.push(ProcessObservation {
            pid: 43,
            name: "Editor".into(),
            interactive: true,
            start_sec: 1,
            ..ProcessObservation::default()
        });
        let ranked = rank(&perception);
        assert!(ranked.intent.boosts.iter().any(|target| target.pid == 42));
        assert!(ranked.intent.boosts.iter().any(|target| target.pid == 43));
    }

    #[test]
    fn bounded_thread_probes_preserve_rank_in_every_profile() {
        for profile in [
            OptimizationProfile::SafeRoot,
            OptimizationProfile::BalancedRoot,
            OptimizationProfile::AggressiveRoot,
        ] {
            let mut eager = AdaptivePerception::empty();
            eager.profile = profile;
            for pid in 1..=80 {
                let pattern = [
                    ThreadPattern::Normal,
                    ThreadPattern::Saturated,
                    ThreadPattern::IoBound,
                    ThreadPattern::Runaway,
                ][pid as usize % 4];
                eager.processes.push(ProcessObservation {
                    pid,
                    cpu: 20.0,
                    thread: (pid % 7 != 0).then(|| ThreadObservation {
                        birth_usec: 0,
                        pattern,
                        hot: vec![0],
                        cold: if pid % 5 == 0 { vec![] } else { vec![1, 2] },
                        thread_count: if pid == 2 { 1 } else { 3 },
                        active_count: 1,
                    }),
                    ..ProcessObservation::default()
                });
            }
            let expected = rank(&eager).intent.thread_qos;
            let mut budget = ThreadProbeBudget::new(profile);
            let mut probes = 0;
            for row in &mut eager.processes {
                if budget.can_probe(row) {
                    probes += 1;
                    budget.account(row.thread.as_ref());
                } else {
                    row.thread = None;
                }
            }
            assert_eq!(expected.last().unwrap().pid, probes);
            assert!(probes < 80);
            assert_eq!(rank(&eager).intent.thread_qos, expected);
        }
    }

    #[test]
    fn empty_perception_ranks_nothing() {
        let ranked = rank(&AdaptivePerception::empty());
        assert!(ranked.intent.boosts.is_empty());
        assert!(ranked.intent.throttles.is_empty());
        assert!(ranked.intent.freezes.is_empty());
    }

    #[test]
    fn interactive_observation_becomes_boost() {
        let mut perception = AdaptivePerception::empty();
        perception.processes.push(ProcessObservation {
            pid: 11,
            name: "Editor".into(),
            interactive: true,
            acceleration_permitted: true,
            start_sec: 1,
            ..ProcessObservation::default()
        });
        let ranked = rank(&perception);
        assert_eq!(ranked.intent.boosts.len(), 1);
        assert_eq!(ranked.intent.boosts[0].pid, 11);
        assert!(ranked.intent.throttles.is_empty());
    }

    #[test]
    fn lazy_veto_matches_eager_trace_in_all_regimes() {
        for context in [
            InteractiveContext::InteractiveFocus,
            InteractiveContext::BackgroundPressure,
            InteractiveContext::ThermalConstrained,
        ] {
            for mode in 0..8 {
                let mut p = AdaptivePerception::empty();
                p.context = context;
                p.effective_context = context;
                p.memory_pressure = 0.95;
                p.swap_delta_bps = 4e6;
                p.memory_regime_corroborated = Some(true);
                p.survival_mode = mode & 1 != 0;
                p.macos_handling = mode & 2 != 0;
                p.freeze_skip_by_user = mode & 4 != 0;
                for pid in 1..25 {
                    p.processes.push(ProcessObservation {
                        pid,
                        name: format!("helper-{pid}"),
                        start_sec: 1,
                        critical: pid % 6 == 0,
                        interactive: pid % 5 == 0,
                        background_noise: pid % 3 != 0,
                        can_freeze: true,
                        can_hard_throttle: true,
                        world_throttle_do_nothing: pid % 2 == 0,
                        world_freeze_do_nothing: pid % 3 == 0,
                        ..Default::default()
                    });
                }
                let expected = rank(&p);
                for obs in &mut p.processes {
                    obs.world_throttle_do_nothing = false;
                    obs.world_freeze_do_nothing = false;
                }
                let mut calls = [0; 2];
                let actual = rank_with_veto(&p, &p.teacher_throttles, |family, obs| {
                    assert!(!obs.critical && !obs.interactive);
                    match family {
                        WorldVeto::Throttle => {
                            calls[0] += 1;
                            obs.pid % 2 == 0
                        }
                        WorldVeto::Freeze => {
                            calls[1] += 1;
                            obs.pid % 3 == 0
                        }
                    }
                })
                .selection;
                assert_eq!(actual, expected);
                if matches!(context, InteractiveContext::ThermalConstrained) {
                    assert_eq!(calls[0], 0);
                } else {
                    assert!(calls[0] > 0);
                }
                if matches!(context, InteractiveContext::InteractiveFocus) || mode != 0 {
                    assert_eq!(calls[1], 0);
                } else {
                    assert!(calls[1] > 0);
                }
            }
        }
    }

    #[test]
    #[ignore = "manual deterministic comparison; no kernel probes or actuation"]
    fn bench_demand_driven_veto() {
        use std::{hint::black_box, time::Instant};
        let wm = crate::engine::world_model::WorldModel::default();
        let mut p = AdaptivePerception::empty();
        for pid in 1..=640 {
            p.processes.push(ProcessObservation {
                pid,
                name: format!("app-{pid}"),
                start_sec: 1,
                critical: pid % 4 == 0,
                background_noise: pid % 10 == 1,
                can_hard_throttle: true,
                ..Default::default()
            });
        }
        let mut eager_p = p.clone();
        let query = |family: &str, name: &str| {
            black_box(&wm)
                .plan_action_against_no_action(&format!("{family}:{name}"), "coding")
                .is_some_and(|(s, authority)| authority && s.expected_gain <= 0.0)
        };
        let mut times = [vec![], vec![]];
        for round in 0..11 {
            for kind in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                for _ in 0..16 {
                    if kind == 0 {
                        for obs in &mut eager_p.processes {
                            obs.world_throttle_do_nothing = query("throttle", &obs.name);
                            obs.world_freeze_do_nothing = query("freeze", &obs.name);
                        }
                        black_box(rank(&eager_p));
                    } else {
                        let mut calls = 0;
                        black_box(rank_with_veto(&p, &[], |family, obs| {
                            calls += 1;
                            query(
                                match family {
                                    WorldVeto::Freeze => "freeze",
                                    WorldVeto::Throttle => "throttle",
                                },
                                &obs.name,
                            )
                        }));
                        assert_eq!(calls, 64);
                    }
                }
                times[kind].push(start.elapsed().as_micros() as f64 / 16.0);
            }
        }
        for samples in &mut times {
            samples.sort_by(f64::total_cmp);
        }
        eprintln!("640 process fixture, cold model, median us/rank eager {:.1} lazy {:.1}; queries 1280 -> 64", times[0][5], times[1][5]);
    }

    #[test]
    fn teacher_nomination_is_ranked_by_core_not_executed() {
        let mut perception = AdaptivePerception::empty();
        perception.teacher_throttles.push(TeacherProposal {
            pid: 22,
            name: "Helper".into(),
            start_sec: 1,
            source: "skill:noise".into(),
        });
        let ranked = rank(&perception);
        assert_eq!(ranked.intent.throttles.len(), 1);
        assert_eq!(ranked.intent.throttles[0].pid, 22);
        assert!(ranked.intent.throttles[0].reason.contains("teacher:"));
    }

    #[test]
    fn targeting_factors_keep_native_candidates_non_executable() {
        let mut perception = AdaptivePerception::empty();
        perception.processes.push(ProcessObservation {
            pid: 11,
            name: "Editor".into(),
            interactive: true,
            acceleration_permitted: true,
            start_sec: 1,
            ..ProcessObservation::default()
        });
        let factors = rank_factors(&perception);
        assert_eq!(factors.candidate_count, 1);
        assert_eq!(factors.selection.intent.boosts.len(), 1);
    }

    #[test]
    fn targeting_factors_create_attributable_native_nominations() {
        let mut perception = AdaptivePerception::empty();
        perception.processes.push(ProcessObservation {
            pid: 11,
            name: "Editor".into(),
            interactive: true,
            acceleration_permitted: true,
            start_sec: 1,
            ..ProcessObservation::default()
        });
        let identity = CognitiveIdentity::try_new(
            crate::engine::world_state::WorldIdentity {
                daemon_epoch: 1,
                revision: 2,
                capability_revision: 3,
                ..crate::engine::world_state::WorldIdentity::default()
            },
            crate::engine::rsi::GenerationId(4),
        )
        .unwrap();

        let nominations = rank_factors(&perception)
            .native_nominations(identity, 5)
            .unwrap();
        assert_eq!(nominations.len(), 1);
        assert_eq!(nominations[0].source, NominationSource::NativeTargeting);
        assert!(matches!(
            nominations[0].intent,
            UnifiedIntent::ProcessBoost(_)
        ));
        let action = crate::engine::types::RootAction::BoostProcess {
            pid: 11,
            name: "Editor".into(),
            reason: String::new(),
            decision_reason: DecisionReason::InteractiveFocus,
            start_sec: 1,
            start_usec: 0,
        };
        assert_eq!(
            Some(u64::from(nominations[0].expected.horizon_cycles)),
            crate::engine::telemetry_medallion::actuator_horizon_cycles(&action),
            "native boost and dispatch forecast must share the observation horizon"
        );
    }
}

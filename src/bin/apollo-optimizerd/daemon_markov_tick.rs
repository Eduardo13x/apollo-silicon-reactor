//! # Daemon Markov Tick
//!
//! FocusMarkov prediction + temporal predictor per-cycle tick extracted from
//! main.rs (Wave 29). [Fowler 2004] Strangler Fig — pure move, no semantic change.
//!
//! ## Responsibilities
//! - FocusMarkov miss check: score last high-confidence prediction
//! - Markov observe + predicted-app pre-warm (unfreeze + QoS + cache)
//! - Universal pre-thaw: categories matching predicted next app
//! - Temporal predictor: observe fg transitions, blend Markov + temporal, cache-warm
//!
//! ## Ordering invariant
//! Must run AFTER foreground detection (fg_state → foreground_app/pid) and BEFORE
//! the context-switch burst detector (which updates last_fg_name).

use std::path::Path;
use std::time::{Duration, Instant};

use apollo_engine::collector::SystemCollector;
use apollo_engine::engine::cache_warmer::CacheWarmer;
use apollo_engine::engine::coalition::CoalitionTracker;
use apollo_engine::engine::cognitive_contract::{
    CognitiveDecisionContext, CognitiveProcessTarget, EvidenceOrigin, ExpectedOutcome, ExpertId,
    OutcomeDirection, PrewarmIntent, SignalFamily, UnifiedIntent,
};
use apollo_engine::engine::continuity::{
    ActionRisk, AuthorityPurpose, ContinuityGuardian, DirectActionTarget,
};
use apollo_engine::engine::daemon_helpers::write_frozen_state;
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, PredictionRecord,
};
use apollo_engine::engine::exploration_scheduler::{
    ActionClass, CommitEvidence, ExplorationArm, ExplorationCandidate, ExplorationContext,
    ExplorationGates, ExplorationMetadata, ExplorationMode, ExplorationScheduler, TimePoint,
};
use apollo_engine::engine::focus_markov::{FocusMarkov, PrewarmAdmission, PrewarmContext};
use apollo_engine::engine::jetsam_control;
use apollo_engine::engine::lab_pair_proof::LabArmIssue;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::mach_qos::{
    LatencyTier, QoSAuditDisposition, QoSOutcome, SchedulingTier, ThroughputTier,
};
use apollo_engine::engine::micro_canary::{ArmDecision, MicroCanary};
use apollo_engine::engine::microexperiment_lab::ArmKind;
use apollo_engine::engine::pair_receipt_journal::CanaryArmIssue;
use apollo_engine::engine::process_identity::ProcessIdentity;
use apollo_engine::engine::process_tree::ProcessTree;
use apollo_engine::engine::reflex::{
    ReflexActionKind, ReflexAdvice, ReflexDecision, ReflexIntent, ReflexSafetyContext,
    ReflexSource, ReflexTarget, ReflexTrigger,
};
use apollo_engine::engine::telemetry_medallion::{ActuatorFamily, ActuatorObjective, EvidenceTier};
use apollo_engine::engine::temporal_predictor::TemporalPredictor;
use apollo_engine::engine::types::CapabilityReport;
use apollo_engine::engine::unified_cognitive_heads::TeacherIntent;
use apollo_engine::engine::world_model::{ContextualActionBias, WorldModel};
use chrono::{Timelike, Utc};

use crate::daemon_cycle_tail::ReflexBroker;

const TEMPORAL_PREWARM_COOLDOWN_SECS: u64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkovResourceGateBlocker {
    /// The pressure sample is missing or stale. Fail closed, but do not claim
    /// the host is actually under memory pressure.
    PressureStale,
    Pressure,
    Continuity,
    Overhead,
    Ready,
}

impl MarkovResourceGateBlocker {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PressureStale => "resource-unknown",
            Self::Pressure => "resource-pressure",
            Self::Continuity => "continuity",
            Self::Overhead => "overhead-budget",
            Self::Ready => "ready",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkovResourceGateStatus {
    sample_fresh: bool,
    pressure_allowed: bool,
    continuity_allowed: bool,
    overhead_allowed: bool,
}

impl MarkovResourceGateStatus {
    /// `pressure_allowed` already combines freshness and the pressure limit.
    /// A false value here is a measured pressure block, not a missing sample.
    #[cfg(test)]
    pub const fn evaluate(
        pressure_allowed: bool,
        continuity_allowed: bool,
        overhead_allowed: bool,
    ) -> Self {
        Self::evaluate_observed(true, pressure_allowed, continuity_allowed, overhead_allowed)
    }

    pub const fn evaluate_observed(
        sample_fresh: bool,
        pressure_allowed: bool,
        continuity_allowed: bool,
        overhead_allowed: bool,
    ) -> Self {
        Self {
            sample_fresh,
            pressure_allowed,
            continuity_allowed,
            overhead_allowed,
        }
    }

    pub const fn blocker(self) -> MarkovResourceGateBlocker {
        if !self.sample_fresh {
            MarkovResourceGateBlocker::PressureStale
        } else if !self.pressure_allowed {
            MarkovResourceGateBlocker::Pressure
        } else if !self.continuity_allowed {
            MarkovResourceGateBlocker::Continuity
        } else if !self.overhead_allowed {
            MarkovResourceGateBlocker::Overhead
        } else {
            MarkovResourceGateBlocker::Ready
        }
    }

    pub const fn allowed(self) -> bool {
        matches!(self.blocker(), MarkovResourceGateBlocker::Ready)
    }
}

pub struct MarkovTickOutput {
    pub temporal_hour: u8,
    pub temporal_weekday: u8,
    pub decision_events: CycleDecisionEvents,
    /// Numeric-only evidence from the prediction already computed in this
    /// tick. It deliberately omits applications and transition fingerprints.
    pub survival_evidence: MarkovSurvivalEvidence,
    /// The utility window for the arm the micro-canary served this cycle.
    /// Returned rather than opened here, because the medallion lives in the
    /// daemon loop and widening a fourteen-parameter signature to reach it
    /// would be the worse trade.
    ///
    /// One window, not two: the other arm gets its own window at its own
    /// opportunity. Opening both here would measure a single interval twice.
    pub canary_utility_windows: Option<CanaryWindowRequest>,
    /// Predicted prewarm that passed Markov gates this cycle. Not applied
    /// until CognitiveCore proposes `Decision<PrewarmTarget>`.
    pub pending_prewarm: Option<PendingMarkovPrewarm>,
}

/// Teacher/actuator handoff. Markov observed a candidate; the Core decides.
#[derive(Debug, Clone)]
pub struct PendingMarkovPrewarm {
    pub predicted_pid: u32,
    pub predicted_app: String,
    /// Exact scope at nomination, not looked up again after Core admission.
    pub source_app: String,
    pub calibration_context: PrewarmContext,
    pub lease_secs: f64,
    pub nomination_cycle: u64,
    /// Filled only after CognitiveRuntime admission and final actuator gates.
    /// A nomination is not evidence that an experiment was served.
    pub canary_issuer: Option<CanaryArmIssue>,
    /// Frozen nomination stratum. An actual arm can be drawn only after the
    /// Core admits this precise intent and the pre-application checks pass.
    pub canary_stratum_hash: Option<u64>,
    pub calibration_probe: bool,
    pub predicted_identity: ProcessIdentity,
    pub allow_kernel_acceleration: bool,
    pub temporal_cache_only: bool,
    pub probability: f32,
    /// Forecasts captured with the teacher. They ride the later actuator
    /// receipt. A `Pending` event without a correlation id is closed as an
    /// execution failure before CognitiveCore has decided.
    pub forecasts: Vec<PredictionRecord>,
}

impl PendingMarkovPrewarm {
    pub fn teacher_intent(&self, cycle: u64) -> Option<TeacherIntent> {
        let target = CognitiveProcessTarget::try_new(
            self.predicted_identity.pid,
            self.predicted_identity.name.clone(),
            self.predicted_identity.start_sec,
            self.predicted_identity.start_usec,
        )
        .ok()?;
        let probability = self.probability.clamp(0.0, 1.0);
        TeacherIntent::try_new(
            EvidenceOrigin::try_new(
                cycle.max(1),
                SignalFamily::Temporal,
                ExpertId::Markov,
                cycle.max(1),
            )
            .ok()?,
            UnifiedIntent::Prewarm(PrewarmIntent {
                application_class: self.predicted_app.clone(),
                target: Some(target),
                ttl_cycles: 12,
            }),
            ExpectedOutcome {
                objective: ActuatorObjective::Prediction,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 12,
            },
            probability,
            probability,
            1.0 - probability,
            EvidenceTier::Bronze,
        )
        .ok()
    }

    fn matches_intent(&self, intent: &PrewarmIntent) -> bool {
        let Some(target) = intent.target.as_ref() else {
            return false;
        };
        intent
            .application_class
            .eq_ignore_ascii_case(&self.predicted_app)
            && target.pid == self.predicted_identity.pid
            && target.start_sec == self.predicted_identity.start_sec
            && target.start_usec == self.predicted_identity.start_usec
            && target
                .name
                .eq_ignore_ascii_case(&self.predicted_identity.name)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MarkovSurvivalEvidence {
    pub available: bool,
    pub probability_q: u16,
    pub confidence_within_30s_q: u16,
    pub timing_window_open: bool,
    pub admission_allowed: bool,
    pub acceleration_allowed: bool,
}

impl MarkovSurvivalEvidence {
    pub fn from_prediction_window(
        available: bool,
        probability: f64,
        confidence_within_30s: f64,
        timing_window_open: bool,
        admission_allowed: bool,
        acceleration_allowed: bool,
    ) -> Self {
        if !available {
            return Self::default();
        }
        Self {
            available: true,
            probability_q: quantize_markov_unit(probability),
            confidence_within_30s_q: quantize_markov_unit(confidence_within_30s),
            timing_window_open,
            admission_allowed,
            acceleration_allowed,
        }
    }
}

fn quantize_markov_unit(value: f64) -> u16 {
    if value.is_finite() {
        (value.clamp(0.0, 1.0) * 10_000.0).round() as u16
    } else {
        0
    }
}

#[derive(Debug, Clone)]
pub struct CanaryWindowRequest {
    pub experiment_id: apollo_engine::engine::exploration_pair::ExperimentId,
    /// Ledger key of the arm that was actually served at this opportunity.
    pub served_ledger_id: u64,
    pub horizon_cycles: u64,
    /// Actual immutable MicroCanary issuer; never infer from the correlation.
    pub issue: CanaryArmIssue,
}

fn reverify_member_identity(identity: &ProcessIdentity) -> bool {
    ProcessIdentity::from_pid(identity.pid).is_some_and(|current| {
        current.matches_exact(
            Some(&identity.name),
            identity.start_sec,
            identity.start_usec,
        )
    })
}

fn markov_target_gates(
    mut gates: ExplorationGates,
    pid: Option<u32>,
    name: &str,
    identity: Option<&ProcessIdentity>,
    quarantined: bool,
) -> ExplorationGates {
    gates.markov_quarantined = quarantined;
    gates.identity_present = identity.is_some();
    gates.identity_start_nonzero =
        identity.is_some_and(|identity| identity.start_sec > 0 || identity.start_usec > 0);
    gates.identity_recheck_ok = pid.zip(identity).is_some_and(|(pid, identity)| {
        ProcessIdentity::verify(pid, Some(name), identity.start_sec, identity.start_usec)
    });
    gates.identity_recycled = !gates.identity_recheck_ok;
    gates.target_protected =
        pid.is_none_or(|_| apollo_engine::engine::safety::damage_forbidden(name));
    gates.target_apple_owned = pid.is_none_or(apollo_engine::engine::apple_owned::is_apple_owned);
    gates
}

fn temporal_reflex_safety(
    gates: &ExplorationGates,
    identity: &ProcessIdentity,
    capability_available: bool,
    identity_recheck_ok: bool,
) -> ReflexSafetyContext {
    ReflexSafetyContext {
        identity_present: gates.identity_present,
        identity_start_nonzero: gates.identity_start_nonzero,
        identity_recheck_ok: gates.identity_recheck_ok && identity_recheck_ok,
        target_protected: gates.target_protected
            || apollo_engine::engine::safety::damage_forbidden(&identity.name),
        target_apple_owned: gates.target_apple_owned,
        capability_available,
        kill_switch: gates.kill_switch || gates.daemon_shutdown,
        thermal_force_ecores: !gates.thermal_available || !gates.thermal_nominal,
        existing_conflict: gates.effect_owner_conflict || gates.coalition_conflict,
    }
}

/// Policy version stamped on every micro-canary pair. Bump it when a change
/// would make pairs from before and after incomparable.
const MICRO_CANARY_POLICY_VERSION: u32 = 1;

/// Withhold a prewarm only when the lab's control arm passes the same gates
/// as the treatment. Returns true when the prewarm was withheld.
fn withhold_markov_prewarm_for_control(
    exploration_scheduler: &mut apollo_engine::engine::exploration_scheduler::ExplorationScheduler,
    gates: &apollo_engine::engine::exploration_scheduler::ExplorationGates,
    now: apollo_engine::engine::exploration_scheduler::TimePoint,
    predicted_app: &str,
    cycle: u64,
    decision_events: &mut CycleDecisionEvents,
) -> bool {
    use apollo_engine::engine::microexperiment_actions::parse_action_key;
    use apollo_engine::engine::microexperiment_endpoints::{
        control_withhold_requested, record_control_withhold,
    };

    let Ok(action) = parse_action_key("markov_prewarm:predicted_app") else {
        return false;
    };
    if !control_withhold_requested(action) {
        return false;
    }
    let Ok(candidate) = ExplorationCandidate::new(
        ActuatorFamily::MarkovPrewarm,
        ExplorationMode::Control,
        ExplorationArm::MarkovCacheOnly,
        ActionClass::MarkovPredictedApp,
        ExplorationContext::Background,
        exploration_scheduler.origin(),
    ) else {
        return false;
    };
    let Ok(approval) = exploration_scheduler.request(&candidate, gates, now) else {
        return false;
    };
    let Some(metadata) = exploration_scheduler.commit_metadata(
        approval.metadata.correlation,
        now,
        CommitEvidence::OmissionEndpointOpened,
    ) else {
        return false;
    };
    record_control_withhold();
    decision_events.push(
        markov_event(
            predicted_app.to_string(),
            cycle,
            ActuatorDecisionOutcome::NoOp,
            "control arm: cache-only pre-warm deliberately withheld",
        )
        .with_exploration(metadata),
    );
    true
}

fn markov_event(
    target: impl Into<String>,
    cycle: u64,
    outcome: ActuatorDecisionOutcome,
    detail: impl Into<String>,
) -> ActuatorDecisionEvent {
    ActuatorDecisionEvent::local(
        "markov_prewarm:predicted_app",
        target,
        cycle,
        outcome,
        "focus-markov",
        detail,
    )
}

/// One speculative acceleration lease. A prediction is evaluated on an
/// actual foreground transition or a wall-clock deadline, never merely on
/// the next daemon cycle.
#[derive(Debug)]
pub struct MarkovPrewarmLease {
    source_app: String,
    predicted_app: String,
    acquired_at: Instant,
    members: Vec<PrewarmedMember>,
    cache_bytes: u64,
    expires_at: Instant,
    activated: bool,
    activated_at: Option<Instant>,
    settle_recorded: bool,
    calibration_probe: bool,
    calibration_context: PrewarmContext,
    exploration: Option<ExplorationMetadata>,
}

/// Passive prediction tracking. It never owns an actuator or kernel resource;
/// it only scores the next foreground transition against one Markov forecast.
/// `sampled_pair` prevents repeated timeout samples while the user remains in
/// the same foreground episode.
#[derive(Debug, Default)]
pub struct MarkovShadowTracker {
    active: Option<MarkovShadowLease>,
    sampled_pair: Option<(String, String)>,
    temporal_last_app: Option<String>,
    temporal_last_at: Option<Instant>,
    /// Predictions that timed out, kept just long enough to notice the switch
    /// arriving late. A timeout only proves no transition happened inside the
    /// horizon; whether the prediction was *correct* is a different question,
    /// and answering it needs someone to still be watching afterwards.
    tombstones: Vec<ShadowTombstone>,
}

/// The minimum needed to recognise a late arrival. Deliberately not the whole
/// lease: this is a memory of a closed prediction, not an open one.
#[derive(Debug, Clone)]
struct ShadowTombstone {
    source_app: String,
    predicted_app: String,
    opened_at: Instant,
    expires_at: Instant,
    grace_until: Instant,
    blocker_at_open: &'static str,
}

#[derive(Debug)]
struct MarkovShadowLease {
    source_app: String,
    predicted_app: String,
    expires_at: Instant,
    #[allow(dead_code)]
    calibration_context: PrewarmContext,
    /// When the prediction was made. Without it a shadow arm has no lead time,
    /// so "the prediction was right but too late to act on" is indistinguishable
    /// from "the prediction was wrong" — the very split this investigation needs.
    opened_at: Instant,
    /// The gate that was blocking a real pre-warm when this prediction was
    /// made. Answers "would it have been actionable?" without re-deriving it.
    blocker_at_open: &'static str,
}

#[derive(Debug)]
struct PrewarmedMember {
    pid: u32,
    name: String,
    start_sec: u64,
    start_usec: u64,
    prior_jetsam: i32,
    jetsam_applied: bool,
    tier_applied: bool,
    task_qos_applied: bool,
}

fn markov_member_matches_identity(member: &PrewarmedMember, current: &ProcessIdentity) -> bool {
    current.pid == member.pid
        && current.matches_exact(Some(&member.name), member.start_sec, member.start_usec)
}

// A failed proc_pidinfo lookup is NOT proof of process exit or PID reuse.
// Keep rollback ownership until an identity is positively found to differ.
fn confirmed_prewarm_pid_reuse(
    member: &PrewarmedMember,
    observed: Option<&ProcessIdentity>,
) -> bool {
    observed.is_some_and(|current| {
        current.pid == member.pid
            && (current.start_sec != member.start_sec || current.start_usec != member.start_usec)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkovMemberEffect {
    Jetsam,
    MachTier,
    TaskQos,
    Cache,
}

fn markov_member_effect_event(
    pid: u32,
    name: &str,
    effect: MarkovMemberEffect,
    cycle: u64,
    outcome: ActuatorDecisionOutcome,
    detail: impl Into<String>,
) -> ActuatorDecisionEvent {
    let suffix = match effect {
        MarkovMemberEffect::Jetsam => "jetsam",
        MarkovMemberEffect::MachTier => "mach_tier",
        MarkovMemberEffect::TaskQos => "task_qos",
        MarkovMemberEffect::Cache => "cache",
    };
    ActuatorDecisionEvent::local(
        format!("markov_prewarm:{suffix}"),
        format!("{name}:pid:{pid}"),
        cycle,
        outcome,
        "focus-markov",
        detail,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseResolution {
    Pending,
    Hit,
    Completed,
    Miss,
}

fn markov_exploration_admission(
    admission: PrewarmAdmission,
    scheduler_approved: bool,
) -> (bool, bool) {
    match admission {
        PrewarmAdmission::Probe => (scheduler_approved, false),
        PrewarmAdmission::Ready => (true, true),
        PrewarmAdmission::Quarantined => (false, false),
    }
}

fn markov_reflex_intent(
    identity: &ProcessIdentity,
    cycle: u64,
    lease_secs: f64,
    bias: ContextualActionBias,
) -> Option<ReflexIntent> {
    let observations = bias
        .model_observations
        .saturating_add(bias.episodic_observations);
    let confidence = if observations == 0 {
        0.0
    } else {
        f64::from(observations) / (f64::from(observations) + 10.0)
    };
    let mut sources = vec![ReflexSource::Markov];
    if bias.is_informative() {
        sources.push(ReflexSource::WorldModel);
    }
    if bias.has_gpu_influence() {
        sources.push(ReflexSource::Gpu);
    }
    let ttl_ms = (lease_secs.clamp(0.1, 12.0) * 1_000.0).round() as u64;
    ReflexIntent::new(
        ReflexActionKind::MarkovPrewarm,
        Some(ReflexTarget {
            pid: identity.pid,
            start_sec: identity.start_sec,
            start_usec: identity.start_usec,
            name: identity.name.clone(),
        }),
        ReflexTrigger::Prediction,
        ReflexSource::Markov,
        cycle,
        ttl_ms,
    )
    .ok()
    .map(|intent| {
        intent.with_advice(ReflexAdvice {
            score: bias.score,
            lower_bound: (bias.score - 0.05).clamp(-1.0, 1.0),
            upper_bound: (bias.score + 0.05).clamp(-1.0, 1.0),
            confidence,
            authoritative: bias.authoritative,
            sources,
        })
    })
}

fn reflex_blocker(decision: ReflexDecision) -> Option<&'static str> {
    match decision {
        ReflexDecision::Veto(blocker) | ReflexDecision::Skipped(blocker) => Some(blocker.as_str()),
        ReflexDecision::Shadow | ReflexDecision::Admit => None,
    }
}

/// Run FocusMarkov + temporal predictor for this cycle.
///
/// # Parameters
/// - `foreground_app` — current foreground app name (from ForegroundDetector)
/// - `foreground_pid` — current foreground PID
/// - `last_fg_name` — fg name from previous cycle (for transition detection)
/// - `cycle_count` — current cycle index
/// - `focus_markov` — mutable FocusMarkov (observe + predict)
/// - `temporal_predictor` — mutable TemporalPredictor (observe + predict)
/// - `markov_prewarm` — active prediction lease being tracked for resolution
/// - `markov_hit_count` — cumulative hit counter for accuracy audit
/// - `markov_miss_count` — cumulative miss counter for accuracy audit
/// - `state` — SharedState (frozen_state, mach_qos, metrics)
/// - `collector` — SystemCollector (process table for PID lookup)
/// - `process_tree` — current-cycle hierarchy used to bound coalition candidates
/// - `coalition_tracker` — XNU resource-coalition identity verifier
/// - `cache_warmer` — for cache pre-warming predicted apps
#[allow(clippy::too_many_arguments)]
pub fn run_markov_tick(
    foreground_app: Option<&str>,
    foreground_pid: Option<u32>,
    last_fg_name: Option<&str>,
    cycle_count: u64,
    focus_markov: &mut FocusMarkov,
    temporal_predictor: &mut TemporalPredictor,
    markov_prewarm: &mut Option<MarkovPrewarmLease>,
    markov_shadow: &mut MarkovShadowTracker,
    markov_hit_count: &mut u32,
    markov_miss_count: &mut u32,
    state: &SharedState,
    collector: &SystemCollector,
    _process_tree: &ProcessTree,
    _coalition_tracker: &CoalitionTracker,
    _cache_warmer: &mut CacheWarmer,
    world_model: &WorldModel,
    reflex_broker: &mut ReflexBroker,
    _continuity_guardian: &mut ContinuityGuardian,
    exploration_scheduler: &mut ExplorationScheduler,
    exploration_environment: &mut dyn FnMut() -> (ExplorationGates, TimePoint),
) -> MarkovTickOutput {
    let canary_utility_windows: Option<CanaryWindowRequest> = None;
    let mut decision_events = CycleDecisionEvents::default();
    let mut survival_evidence = MarkovSurvivalEvidence::default();
    let mut pending_prewarm: Option<PendingMarkovPrewarm> = None;
    // Fight-hunt fix (2026-06-10): prefetch is a luxury. Under pressure the
    // maintenance/survival paths are EVICTING file cache while these
    // warm_pid calls fault pages back in — Apollo fighting itself,
    // amplifying thrashing. Gate all speculative cache warming on pressure.
    let now = Instant::now();
    let (
        resource_gate,
        fluidity_degraded,
        app_launching,
        media_active,
        calibration_context,
        workload,
        overhead_denial,
    ) = {
        let m = state.metrics.lock_recover();
        let pressure = m.metrics.memory_pressure;
        (
            MarkovResourceGateStatus::evaluate_observed(
                m.metrics.memory_pressure_sample_fresh,
                cache_warm_allowed_at(pressure),
                m.metrics.continuity_speculation_allowed,
                m.metrics.apollo_overhead_policy_speculation_allowed,
            ),
            m.metrics.fluidity_degraded,
            m.metrics.app_launching,
            m.metrics.user_call_in_progress || m.metrics.user_audio_active,
            PrewarmContext::new(
                &m.metrics.current_workload,
                Utc::now().hour() as u8,
                pressure,
                m.metrics.app_launching || m.metrics.window_op_active,
            ),
            m.metrics.current_workload.clone(),
            overhead_denial_label(&m.metrics.apollo_overhead_speculation_denial),
        )
    };
    let cache_warm_allowed = resource_gate.allowed();
    // A speculative lease must not outlive a newly unsafe host. This is
    // cancellation, not a failed Markov prediction: no hit/miss calibration.
    if (!cache_warm_allowed || media_active || app_launching) && markov_prewarm.is_some() {
        if let Some(lease) = markov_prewarm.take() {
            decision_events.push(markov_event(
                lease.predicted_app.clone(),
                cycle_count,
                ActuatorDecisionOutcome::Blocked,
                "resource/media/Continuity change cancelled speculative lease",
            ));
            let release = release_markov_prewarm(lease, state, cycle_count);
            decision_events.extend_buffer(&release.decision_events);
        }
    }

    // A foreground transition starts a new sampling episode. Resolve the old
    // passive forecast first, then permit one forecast for the new source app.
    let foreground_changed = foreground_app != last_fg_name;
    let shadow_resolution = markov_shadow
        .active
        .as_ref()
        .map(|lease| shadow_lease_resolution(lease, foreground_app, now))
        .unwrap_or(LeaseResolution::Pending);
    // Late arrivals, every cycle. A timeout only proved no transition happened
    // inside the horizon; if the predicted target shows up during the grace
    // window the prediction was correct and merely late, which is a different
    // finding from the model being wrong. Nothing else may produce a
    // `late_hit`.
    //
    // This used to sit inside the `Hit | Miss` arm below, which needs an active
    // lease resolving on the same cycle — so a late arrival was only counted
    // when a second, unrelated prediction happened to close alongside it.
    if !markov_shadow.tombstones.is_empty() {
        let resolution =
            resolve_shadow_tombstones(&mut markov_shadow.tombstones, foreground_app, now);
        if resolution.late_hits > 0 || resolution.grace_expired > 0 {
            let mut m = state.metrics.lock_recover();
            m.metrics.markov_shadow_late_hits = m
                .metrics
                .markov_shadow_late_hits
                .saturating_add(resolution.late_hits);
            m.metrics.markov_shadow_timeout_unresolved = m
                .metrics
                .markov_shadow_timeout_unresolved
                .saturating_add(resolution.grace_expired);
        }
    }
    if matches!(
        shadow_resolution,
        LeaseResolution::Hit | LeaseResolution::Miss
    ) {
        if let Some(lease) = markov_shadow.active.take() {
            let hit = shadow_resolution == LeaseResolution::Hit;
            // Only an observed transition is destination evidence. A horizon
            // that simply expired says nothing about where the user was going,
            // and feeding it as a miss is what let a quiet hour extend a
            // quarantine over an action that never ran.
            if let Some(observed_hit) =
                passive_forecast_outcome(&lease, foreground_app, now).and_then(destination_evidence)
            {
                // A shadow lease warms nothing. Scoring it against the
                // transition the user made says the model can predict; it
                // says nothing about whether accelerating would have helped.
                // This used to call `record_prewarm_outcome_with_context`,
                // which is the counter `prewarm_admission` reads, so passive
                // evidence was buying permission to actuate.
                focus_markov.record_forecast_outcome(
                    &lease.source_app,
                    &lease.predicted_app,
                    observed_hit,
                );
            }
            let mut metrics = state.metrics.lock_recover();
            metrics.metrics.markov_shadow_active = false;
            metrics.metrics.markov_shadow_resolved_total = metrics
                .metrics
                .markov_shadow_resolved_total
                .saturating_add(1);
            // The gate that matters is the one standing when the prediction
            // resolved, not the one captured when it opened — production showed
            // the blocker moving from `timing` to `resource-gate` during a
            // single observation window. Both are recorded; the causal
            // classification uses the one at resolution.
            let mut timed_out = false;
            let blocker_at_resolution = resource_gate.blocker().as_str();
            let lead_ms = now.duration_since(lease.opened_at).as_millis() as u64;
            let outcome = if hit {
                "hit"
            } else {
                match shadow_miss_reason(&lease, foreground_app, now) {
                    ShadowMissReason::WrongApp => "miss-wrong-app",
                    ShadowMissReason::Timeout => "miss-timeout",
                }
            };
            tracing::info!(
                predicted_target = %lease.predicted_app,
                source_app = %lease.source_app,
                opened_at_ms_ago = now.duration_since(lease.opened_at).as_millis() as u64,
                resolved_at_cycle = cycle_count,
                expires_in_ms = lease
                    .expires_at
                    .checked_duration_since(now)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0),
                actual_foreground = foreground_app.unwrap_or("<none>"),
                outcome,
                blocker_at_open = lease.blocker_at_open,
                blocker_at_resolution,
                lead_ms,
                "markov shadow resolution"
            );

            if hit {
                metrics.metrics.markov_shadow_hits =
                    metrics.metrics.markov_shadow_hits.saturating_add(1);
                metrics.metrics.markov_shadow_hit_lead_ms_total = metrics
                    .metrics
                    .markov_shadow_hit_lead_ms_total
                    .saturating_add(lead_ms);
                // Could a real pre-warm have run, judged by the gate standing
                // at resolution?
                if blocker_at_resolution == "ready" {
                    metrics.metrics.markov_shadow_hits_actionable = metrics
                        .metrics
                        .markov_shadow_hits_actionable
                        .saturating_add(1);
                } else if is_measured_resource_blocker(blocker_at_resolution) {
                    metrics.metrics.markov_shadow_hits_blocked_resources = metrics
                        .metrics
                        .markov_shadow_hits_blocked_resources
                        .saturating_add(1);
                }
                // Timing is a property of the prediction, not of the moment it
                // resolved, so it is read from the opening gate.
                if lease.blocker_at_open == "timing" {
                    metrics.metrics.markov_shadow_hits_blocked_timing = metrics
                        .metrics
                        .markov_shadow_hits_blocked_timing
                        .saturating_add(1);
                }
            } else {
                metrics.metrics.markov_shadow_misses =
                    metrics.metrics.markov_shadow_misses.saturating_add(1);
                match shadow_miss_reason(&lease, foreground_app, now) {
                    ShadowMissReason::WrongApp => {
                        metrics.metrics.markov_shadow_miss_wrong_app = metrics
                            .metrics
                            .markov_shadow_miss_wrong_app
                            .saturating_add(1)
                    }
                    ShadowMissReason::Timeout => {
                        metrics.metrics.markov_shadow_miss_timeout =
                            metrics.metrics.markov_shadow_miss_timeout.saturating_add(1);
                        // Keep watching: a timeout says nothing about whether
                        // the prediction was right, only that it had not come
                        // true yet.
                        timed_out = true;
                    }
                }
            }
            drop(metrics);
            if timed_out {
                push_shadow_tombstone(
                    &mut markov_shadow.tombstones,
                    ShadowTombstone {
                        source_app: lease.source_app.clone(),
                        predicted_app: lease.predicted_app.clone(),
                        opened_at: lease.opened_at,
                        expires_at: lease.expires_at,
                        grace_until: now + SHADOW_LATE_HIT_GRACE,
                        blocker_at_open: lease.blocker_at_open,
                    },
                );
            }
        }
    }
    if foreground_changed {
        markov_shadow.sampled_pair = None;
    }

    if let Some(lease) = markov_prewarm.as_mut() {
        let target_is_foreground = foreground_app
            .map(|app| app_names_match(app, &lease.predicted_app))
            .unwrap_or(false);
        if maybe_record_settle(
            lease,
            target_is_foreground,
            fluidity_degraded,
            app_launching,
            now,
        ) {
            let settle_ms = lease
                .activated_at
                .map(|started| now.duration_since(started).as_millis() as u64)
                .unwrap_or(0);
            let mut metrics = state.metrics.lock_recover();
            metrics.metrics.markov_prewarm_last_settle_ms = settle_ms;
            metrics.metrics.markov_prewarm_settle_observations += 1;
        }
    }

    // ── Resolve the existing lease ──────────────────────────────────────────
    // The old implementation scored every prediction one daemon cycle later.
    // A user who simply stayed in the same app for two seconds produced a
    // false miss, followed by another identical kernel pre-warm. Resolve on
    // actual focus transitions or the prediction's wall-clock deadline.
    let resolution = markov_prewarm
        .as_ref()
        .map(|lease| lease_resolution(lease, foreground_app, now))
        .unwrap_or(LeaseResolution::Pending);
    match resolution {
        LeaseResolution::Hit => {
            if let Some(lease) = markov_prewarm.as_ref() {
                focus_markov.record_prewarm_outcome_with_context(
                    &lease.source_app,
                    &lease.predicted_app,
                    true,
                    lease.calibration_context,
                );
            }
            if let Some(lease) = markov_prewarm.as_mut() {
                lease.activated = true;
                lease.activated_at = Some(now);
                *markov_hit_count += 1;
                let mut metrics = state.metrics.lock_recover();
                metrics.metrics.markov_prewarm_hits += 1;
                metrics.metrics.markov_prewarm_last_lead_ms =
                    now.duration_since(lease.acquired_at).as_millis() as u64;
            }
        }
        LeaseResolution::Completed | LeaseResolution::Miss => {
            if resolution == LeaseResolution::Miss {
                if let Some(lease) = markov_prewarm.as_ref() {
                    let before = focus_markov.prewarm_admission_with_context(
                        &lease.source_app,
                        &lease.predicted_app,
                        lease.calibration_context,
                    );
                    focus_markov.record_prewarm_outcome_with_context(
                        &lease.source_app,
                        &lease.predicted_app,
                        false,
                        lease.calibration_context,
                    );
                    let after = focus_markov.prewarm_admission_with_context(
                        &lease.source_app,
                        &lease.predicted_app,
                        lease.calibration_context,
                    );
                    let mut metrics = state.metrics.lock_recover();
                    if before != PrewarmAdmission::Quarantined
                        && after == PrewarmAdmission::Quarantined
                    {
                        metrics.metrics.markov_prewarm_quarantines_total = metrics
                            .metrics
                            .markov_prewarm_quarantines_total
                            .saturating_add(1);
                    }
                }
                *markov_miss_count += 1;
                state.metrics.lock_recover().metrics.markov_prewarm_misses += 1;
            }
            if let Some(lease) = markov_prewarm.take() {
                let target = lease.predicted_app.clone();
                if now >= lease.expires_at {
                    decision_events.push(markov_event(
                        target.clone(),
                        cycle_count,
                        ActuatorDecisionOutcome::Expired,
                        "prediction lease reached its deadline",
                    ));
                }
                let release = release_markov_prewarm(lease, state, cycle_count);
                decision_events.extend_buffer(&release.decision_events);
            }
        }
        LeaseResolution::Pending => {}
    }

    let total = *markov_hit_count + *markov_miss_count;
    if matches!(resolution, LeaseResolution::Hit | LeaseResolution::Miss)
        && total > 0
        && total.is_multiple_of(50)
    {
        let accuracy = *markov_hit_count as f64 / total as f64;
        apollo_engine::engine::daemon_helpers::audit_log(&serde_json::json!({
            "event": "markov_prediction_accuracy",
            "hits": markov_hit_count,
            "misses": markov_miss_count,
            "accuracy": (accuracy * 1000.0).round() / 1000.0,
        }));
    }

    // ── Markov observe + predicted-app pre-warm ──────────────────────────────
    let markov_prediction = focus_markov.observe(foreground_app);
    if let Some(ref pred) = markov_prediction {
        let elapsed = focus_markov.elapsed_dwell_secs();
        let time_to_switch = pred.avg_dwell_secs - elapsed;
        let (prediction_eta_secs, prediction_overdue_secs) =
            normalize_markov_timing(time_to_switch);
        let horizon_5s = pred.confidence_within(elapsed, 5.0);
        let horizon_30s = pred.confidence_within(elapsed, 30.0);
        let horizon_2m = pred.confidence_within(elapsed, 120.0);
        let horizon_10m = pred.confidence_within(elapsed, 600.0);
        let source_app = foreground_app.unwrap_or_default();
        let admission = focus_markov.prewarm_admission_with_context(
            source_app,
            &pred.app_name,
            calibration_context,
        );
        let contextual_bias =
            world_model.contextual_action_bias("markov_prewarm:predicted_app", &workload);
        let probability_floor = contextual_prewarm_probability_floor(contextual_bias);
        let prediction_eligible = prediction_window_open(pred.probability, time_to_switch);
        let resource_candidate_eligible =
            prewarm_window_open(pred.probability, time_to_switch, true, probability_floor);
        let base_eligible = resource_candidate_eligible && cache_warm_allowed;
        let predicted_pid = find_running_pid(collector, &pred.app_name);
        let identity = predicted_pid.and_then(ProcessIdentity::from_pid);
        let (request_gates, request_now) = exploration_environment();
        let gates = markov_target_gates(
            request_gates,
            predicted_pid,
            &pred.app_name,
            identity.as_ref(),
            admission == PrewarmAdmission::Quarantined,
        );
        let mut exploration_approval = if admission == PrewarmAdmission::Probe && base_eligible {
            ExplorationCandidate::new(
                ActuatorFamily::MarkovPrewarm,
                ExplorationMode::Treatment,
                ExplorationArm::MarkovCacheOnly,
                ActionClass::MarkovPredictedApp,
                ExplorationContext::Background,
                exploration_scheduler.origin(),
            )
            .ok()
            .and_then(|candidate| {
                let matched_natural = world_model
                    .assess_utility("markov_prewarm:predicted_app", &workload)
                    .is_some_and(|assessment| assessment.counterfactual_observations > 0);
                let mut candidates = Vec::with_capacity(2);
                if matched_natural {
                    candidates.push(candidate.natural_observation());
                }
                candidates.push(candidate);
                exploration_scheduler
                    .select(&candidates, &gates, request_now)
                    .ok()
                    .filter(|approval| approval.metadata.arm != ExplorationArm::NaturalObservation)
            })
        } else {
            None
        };
        // Control arm: decline one pre-warm the daemon was about to speculate
        // on, so the lab can observe the withheld outcome. Pre-warm is pure
        // speculation, so withholding it removes work rather than adding any.
        let markov_control_withheld = if base_eligible && exploration_approval.is_none() {
            withhold_markov_prewarm_for_control(
                exploration_scheduler,
                &gates,
                request_now,
                &pred.app_name,
                cycle_count,
                &mut decision_events,
            )
        } else {
            false
        };
        // Both arms are measured on the same yardstick: one call, same family,
        // same horizon, so the objective and its components are identical by
        // construction. The window key is the correlation's ledger id, already
        // namespaced by the scheduler, so it cannot collide with a real
        // decision. Opening both here — before either arm runs — is what makes
        // the only difference between them the actuation itself.

        let (specialist_allowed, allow_kernel_acceleration) =
            markov_exploration_admission(admission, exploration_approval.is_some());
        let mut prewarm_eligible = base_eligible && specialist_allowed && !markov_control_withheld;
        // Cache-only probes may test a cold/new context. Reversible acceleration
        // remains reserved for mature transition evidence.
        let markov_acceleration_allowed = allow_kernel_acceleration && cache_warm_allowed;
        let probe_transitions_remaining = focus_markov.prewarm_probe_transitions_remaining(
            source_app,
            &pred.app_name,
            calibration_context,
        );
        let base_lease_secs = contextual_prewarm_lease_secs(
            (time_to_switch.max(0.0) + 5.0).clamp(5.0, 20.0),
            contextual_bias,
        );
        let mut blocker = prewarm_blocker(
            pred.probability,
            time_to_switch,
            attributed_gate_blocker(resource_gate.blocker(), overhead_denial),
            probability_floor,
            admission,
        );
        if prewarm_eligible {
            if let Some((identity, intent)) = identity.as_ref().and_then(|identity| {
                markov_reflex_intent(identity, cycle_count, base_lease_secs, contextual_bias)
                    .map(|intent| (identity, intent))
            }) {
                let decision = reflex_broker.decide_external(
                    &intent,
                    ReflexSafetyContext {
                        identity_present: gates.identity_present,
                        identity_start_nonzero: gates.identity_start_nonzero,
                        identity_recheck_ok: gates.identity_recheck_ok
                            && reverify_member_identity(identity),
                        target_protected: gates.target_protected,
                        target_apple_owned: gates.target_apple_owned,
                        capability_available: cache_warm_allowed,
                        kill_switch: gates.kill_switch || gates.daemon_shutdown,
                        thermal_force_ecores: !gates.thermal_available || !gates.thermal_nominal,
                        existing_conflict: gates.effect_owner_conflict,
                    },
                );
                if !reflex_broker.allows_current_actuation(decision) {
                    prewarm_eligible = false;
                    blocker = reflex_blocker(decision).unwrap_or("reflex-blocked");
                }
            }
        }
        let mut starvation_started = false;
        {
            let mut metrics = state.metrics.lock_recover();
            metrics.metrics.markov_prediction_app = pred.app_name.clone();
            metrics.metrics.markov_prediction_confidence = pred.probability;
            // The destination probability above says nothing about when. This
            // one asks the question the lease actually poses: will the app
            // arrive while the pre-warm is still alive.
            metrics.metrics.markov_prediction_confidence_within_ttl =
                pred.confidence_within(elapsed, base_lease_secs);
            metrics.metrics.markov_prediction_eta_secs = prediction_eta_secs;
            metrics.metrics.markov_prediction_overdue_secs = prediction_overdue_secs;
            metrics.metrics.markov_prediction_5s = horizon_5s;
            metrics.metrics.markov_prediction_30s = horizon_30s;
            metrics.metrics.markov_prediction_2m = horizon_2m;
            metrics.metrics.markov_prediction_10m = horizon_10m;
            metrics.metrics.markov_prediction_dwell_observations = pred.dwell_observations;
            metrics.metrics.markov_prediction_dwell_deviation_secs = pred.dwell_deviation_secs;
            metrics.metrics.markov_prewarm_eligible = prewarm_eligible;
            metrics.metrics.markov_prewarm_quarantined = admission == PrewarmAdmission::Quarantined;
            metrics.metrics.markov_prewarm_admission = admission.as_str().to_string();
            metrics.metrics.markov_prewarm_blocker = blocker.to_string();
            metrics.metrics.markov_resource_gate_detail = blocker.to_string();
            if resource_candidate_eligible {
                metrics.metrics.markov_resource_last_opportunity_cycle = cycle_count;
                match resource_gate.blocker() {
                    MarkovResourceGateBlocker::Ready => {
                        metrics.metrics.markov_resource_consecutive_blocked = 0;
                        metrics.metrics.markov_resource_last_allowed_cycle = cycle_count;
                        metrics.metrics.markov_resource_starvation_active = false;
                    }
                    MarkovResourceGateBlocker::Pressure => {
                        metrics.metrics.markov_resource_pressure_blocked_total = metrics
                            .metrics
                            .markov_resource_pressure_blocked_total
                            .saturating_add(1);
                    }
                    MarkovResourceGateBlocker::PressureStale => {
                        metrics.metrics.markov_resource_unknown_blocked_total = metrics
                            .metrics
                            .markov_resource_unknown_blocked_total
                            .saturating_add(1);
                    }
                    MarkovResourceGateBlocker::Continuity => {
                        metrics.metrics.markov_resource_continuity_blocked_total = metrics
                            .metrics
                            .markov_resource_continuity_blocked_total
                            .saturating_add(1);
                    }
                    MarkovResourceGateBlocker::Overhead => {
                        metrics.metrics.markov_resource_overhead_blocked_total = metrics
                            .metrics
                            .markov_resource_overhead_blocked_total
                            .saturating_add(1);
                    }
                }
                if !resource_gate.allowed() {
                    metrics.metrics.markov_resource_consecutive_blocked = metrics
                        .metrics
                        .markov_resource_consecutive_blocked
                        .saturating_add(1);
                    starvation_started = metrics.metrics.markov_resource_consecutive_blocked == 500;
                    metrics.metrics.markov_resource_starvation_active =
                        metrics.metrics.markov_resource_consecutive_blocked >= 500;
                }
            }
            metrics.metrics.markov_prewarm_reliability = focus_markov
                .prewarm_reliability_with_context(source_app, &pred.app_name, calibration_context);
            metrics.metrics.markov_prewarm_context_trials = focus_markov.prewarm_context_trials(
                source_app,
                &pred.app_name,
                calibration_context,
            );
            metrics.metrics.markov_prewarm_probe_transitions_remaining =
                probe_transitions_remaining;
            if contextual_bias.is_informative() {
                metrics.metrics.world_model_contextual_markov_total = metrics
                    .metrics
                    .world_model_contextual_markov_total
                    .saturating_add(1);
                metrics.metrics.world_model_contextual_last_action =
                    "markov_prewarm:predicted_app".to_string();
                metrics.metrics.world_model_contextual_last_bias = contextual_bias.score;
                if contextual_bias.has_gpu_influence() {
                    metrics.metrics.record_gpu_contextual_influence(
                        "markov-prewarm",
                        "markov_prewarm:predicted_app",
                        contextual_bias.gpu_context_support,
                    );
                }
            }
            if base_eligible && admission == PrewarmAdmission::Quarantined {
                metrics.metrics.markov_prewarm_quarantine_skips_total = metrics
                    .metrics
                    .markov_prewarm_quarantine_skips_total
                    .saturating_add(1);
            }
        }
        if starvation_started {
            apollo_engine::engine::daemon_helpers::audit_log(&serde_json::json!({
                "event": "markov_resource_gate_starvation",
                "blocker": resource_gate.blocker().as_str(),
                "blocked_candidates": 500,
                "safety_relaxed": false,
            }));
        }

        let late_recheck_failed = exploration_approval.as_ref().is_some_and(|approval| {
            let (fresh_gates, _) = exploration_environment();
            let fresh_gates = markov_target_gates(
                fresh_gates,
                predicted_pid,
                &pred.app_name,
                identity.as_ref(),
                admission == PrewarmAdmission::Quarantined,
            );
            exploration_scheduler
                .recheck(approval, &fresh_gates)
                .is_err()
        });
        if late_recheck_failed {
            if let Some(approval) = exploration_approval.take() {
                exploration_scheduler.cancel(
                    approval.metadata.correlation,
                    apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::Cancelled,
                );
            }
            prewarm_eligible = false;
        }
        // Resource conditions can change while identity and exploration are
        // being checked. Re-read them immediately before a canary can withhold
        // or the warmer can touch the target; the earlier snapshot remains
        // useful telemetry but is not final authority.
        let late_resource_gate = current_markov_resource_gate(state);
        if !late_resource_gate.allowed() {
            if let Some(approval) = exploration_approval.take() {
                exploration_scheduler.cancel(
                    approval.metadata.correlation,
                    apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::Cancelled,
                );
            }
            prewarm_eligible = false;
            let mut metrics = state.metrics.lock_recover();
            blocker = attributed_gate_blocker(
                late_resource_gate.blocker(),
                overhead_denial_label(&metrics.metrics.apollo_overhead_speculation_denial),
            );
            metrics.metrics.markov_prewarm_eligible = false;
            metrics.metrics.markov_prewarm_blocker = blocker.to_string();
            metrics.metrics.markov_resource_gate_detail = blocker.to_string();
        }

        // Nominate an experiment-eligible stratum, but do NOT draw an arm yet.
        // CognitiveRuntime and the actuator's final gates can still reject this
        // prewarm; a control drawn here would never reach a measurement window.
        let pair_gate_ready = {
            let metrics = state.metrics.lock_recover();
            apollo_engine::engine::micro_canary::pair_gate_allows_offer(
                metrics.metrics.microexperiment_endpoint_contract_ready,
                &metrics.metrics.microexperiment_pair_gate_blocker,
            )
        };
        // And the treatment has to be the thing the experiment claims to
        // measure. `markov_prewarm:predicted_app@cache_only` is the label; a
        // pre-warm that also raises kernel QoS is a different intervention
        // wearing it, and comparing arms across two interventions measures
        // neither. A `Probe` admission with no kernel acceleration is the only
        // shape that matches the name.
        let treatment_is_cache_only =
            cache_only_micro_canary_eligible(admission, allow_kernel_acceleration);
        let canary_stratum_hash = if pair_gate_ready
            && markov_prewarm.is_none()
            && prewarm_eligible
            && predicted_pid.is_some()
            && treatment_is_cache_only
        {
            Some(apollo_engine::engine::micro_canary::opaque_stratum_hash(&[
                foreground_app.unwrap_or("idle"),
                pred.app_name.as_str(),
            ]))
        } else {
            None
        };
        if markov_prewarm.is_none() && prewarm_eligible {
            if let (Some(pid), Some(identity)) = (predicted_pid, identity.clone()) {
                if markov_shadow.active.take().is_some() {
                    let mut metrics = state.metrics.lock_recover();
                    metrics.metrics.markov_shadow_active = false;
                    metrics.metrics.markov_shadow_superseded_total = metrics
                        .metrics
                        .markov_shadow_superseded_total
                        .saturating_add(1);
                }
                pending_prewarm = Some(PendingMarkovPrewarm {
                    predicted_pid: pid,
                    predicted_app: pred.app_name.clone(),
                    source_app: source_app.to_string(),
                    calibration_context,
                    lease_secs: base_lease_secs,
                    nomination_cycle: cycle_count,
                    canary_issuer: None,
                    canary_stratum_hash,
                    calibration_probe: admission == PrewarmAdmission::Probe,
                    predicted_identity: identity,
                    allow_kernel_acceleration,
                    temporal_cache_only: false,
                    probability: pred.probability as f32,
                    forecasts: Vec::new(),
                });
                // The nomination is the teacher record. A Pending receipt
                // here has no correlation id, so the ledger would close it
                // as an execution failure before any decision exists.
                let mut metrics = state.metrics.lock_recover();
                metrics.metrics.markov_prewarm_attempts += 1;
            } else {
                blocker = "target-identity-unavailable";
                state.metrics.lock_recover().metrics.markov_prewarm_blocker = blocker.to_string();
                decision_events.push(markov_event(
                    pred.app_name.clone(),
                    cycle_count,
                    ActuatorDecisionOutcome::Blocked,
                    blocker,
                ));
            }
        } else if markov_prewarm.is_none() {
            decision_events.push(markov_event(
                pred.app_name.clone(),
                cycle_count,
                markov_blocker_outcome(blocker),
                blocker,
            ));
        } else if prewarm_eligible {
            decision_events.push(markov_event(
                pred.app_name.clone(),
                cycle_count,
                ActuatorDecisionOutcome::NoOp,
                "matching prewarm lease already active",
            ));
        }

        // Score one passive prediction when no real lease is available. This
        // includes quarantined transitions and targets that are not running;
        // no cache, QoS, jetsam, signal, or process mutation occurs here.
        let pair = (source_app.to_string(), pred.app_name.clone());
        if markov_prewarm.is_none()
            && markov_shadow.active.is_none()
            && prediction_eligible
            && !source_app.is_empty()
            && markov_shadow.sampled_pair.as_ref() != Some(&pair)
        {
            let lease_secs = (time_to_switch.max(0.0) + 5.0).clamp(5.0, 20.0);
            markov_shadow.active = Some(MarkovShadowLease {
                source_app: pair.0.clone(),
                predicted_app: pair.1.clone(),
                expires_at: now + Duration::from_secs_f64(lease_secs),
                calibration_context,
                opened_at: now,
                blocker_at_open: blocker,
            });
            markov_shadow.sampled_pair = Some(pair);
            let mut metrics = state.metrics.lock_recover();
            metrics.metrics.markov_shadow_predictions_total = metrics
                .metrics
                .markov_shadow_predictions_total
                .saturating_add(1);
            metrics.metrics.markov_shadow_active = true;
        }
        survival_evidence = MarkovSurvivalEvidence::from_prediction_window(
            true,
            pred.probability,
            horizon_30s,
            prediction_eligible,
            prewarm_eligible,
            markov_acceleration_allowed,
        );
    } else {
        let mut metrics = state.metrics.lock_recover();
        metrics.metrics.markov_prediction_app.clear();
        metrics.metrics.markov_prediction_confidence = 0.0;
        metrics.metrics.markov_prediction_eta_secs = 0.0;
        metrics.metrics.markov_prediction_overdue_secs = 0.0;
        metrics.metrics.markov_prediction_5s = 0.0;
        metrics.metrics.markov_prediction_30s = 0.0;
        metrics.metrics.markov_prediction_2m = 0.0;
        metrics.metrics.markov_prediction_10m = 0.0;
        metrics.metrics.markov_prediction_dwell_observations = 0;
        metrics.metrics.markov_prediction_dwell_deviation_secs = 0.0;
        metrics.metrics.markov_prewarm_eligible = false;
        metrics.metrics.markov_prewarm_quarantined = false;
        metrics.metrics.markov_prewarm_admission.clear();
        metrics.metrics.markov_prewarm_blocker = "no-prediction".to_string();
        metrics.metrics.markov_resource_gate_detail =
            attributed_gate_blocker(resource_gate.blocker(), overhead_denial).to_string();
        metrics.metrics.markov_prewarm_reliability = 0.5;
        metrics.metrics.markov_prewarm_context_trials = 0;
        metrics.metrics.markov_prewarm_probe_transitions_remaining = 0;
        decision_events.push(markov_event(
            "none",
            cycle_count,
            ActuatorDecisionOutcome::NoOp,
            "no-prediction",
        ));
    }

    // ── Temporal predictor ───────────────────────────────────────────────────
    // Shin et al. 2012 — temporal patterns predict app launches with ~80% accuracy.
    // Update hour/weekday unconditionally every cycle for pressure_headroom_for_incoming().
    let now_chrono = Utc::now();
    let mut temporal_hour = now_chrono.hour() as u8;
    let mut temporal_weekday = chrono::Datelike::weekday(&now_chrono).num_days_from_monday() as u8;

    if let Some(fg_name) = foreground_app {
        let now_chrono = Utc::now();
        let hour = now_chrono.hour() as u8;
        let weekday = chrono::Datelike::weekday(&now_chrono).num_days_from_monday() as u8;
        temporal_hour = hour;
        temporal_weekday = weekday;

        let fg_changed = last_fg_name != Some(fg_name);
        if fg_changed {
            temporal_predictor.observe(fg_name, hour, weekday);
        }

        let markov_probs: std::collections::HashMap<String, f64> = focus_markov
            .predict_top_n(fg_name, 5)
            .into_iter()
            .map(|p| (p.app_name, p.probability))
            .collect();
        let temporal_preds = temporal_predictor.predict(hour, weekday, &markov_probs);

        // Temporal-only warming is cache advisory and bounded to one candidate
        // per focus transition. It consumes the same World Model context as
        // Markov but never mutates QoS/jetsam state or competes for a ledger key.
        if cache_warm_allowed && foreground_changed {
            let contextual_bias =
                world_model.contextual_action_bias("markov_prewarm:predicted_app", &workload);
            let negative_bias = (-contextual_bias.score).clamp(0.0, 1.0);
            let probability_floor = 0.15 + 0.05 * negative_bias;
            let temporal_floor = 0.30 + 0.10 * negative_bias;
            if let Some(tpred) = temporal_preds.iter().find(|tpred| {
                !app_names_match(&tpred.app_name, fg_name)
                    && tpred.temporal_score > temporal_floor
                    && tpred.probability > probability_floor
                    && tpred.markov_score < 0.30
            }) {
                let cooldown_open = markov_shadow
                    .temporal_last_at
                    .is_none_or(|last| last.elapsed().as_secs() >= TEMPORAL_PREWARM_COOLDOWN_SECS);
                let candidate_changed =
                    markov_shadow.temporal_last_app.as_deref() != Some(tpred.app_name.as_str());
                if cooldown_open || candidate_changed {
                    if let Some(pid) = find_running_pid(collector, &tpred.app_name) {
                        let identity = ProcessIdentity::from_pid(pid);
                        let (temporal_environment, _) = exploration_environment();
                        let temporal_gates = markov_target_gates(
                            temporal_environment,
                            Some(pid),
                            &tpred.app_name,
                            identity.as_ref(),
                            false,
                        );
                        let reflex_allowed = match identity.as_ref() {
                            None => {
                                reflex_broker.phase()
                                    == apollo_engine::engine::reflex::ReflexRolloutPhase::Shadow
                                    && !temporal_gates.kill_switch
                                    && !temporal_gates.daemon_shutdown
                                    && temporal_gates.thermal_available
                                    && temporal_gates.thermal_nominal
                                    && !temporal_gates.effect_owner_conflict
                                    && !temporal_gates.coalition_conflict
                            }
                            Some(identity) => {
                                let intent = markov_reflex_intent(
                                    identity,
                                    cycle_count,
                                    12.0,
                                    contextual_bias,
                                );
                                if let Some(intent) = intent {
                                    let decision = reflex_broker.decide_external(
                                        &intent,
                                        temporal_reflex_safety(
                                            &temporal_gates,
                                            identity,
                                            cache_warm_allowed,
                                            reverify_member_identity(identity),
                                        ),
                                    );
                                    reflex_broker.allows_current_actuation(decision)
                                } else {
                                    reflex_broker.phase()
                                        == apollo_engine::engine::reflex::ReflexRolloutPhase::Shadow
                                }
                            }
                        };
                        if !reflex_allowed {
                            decision_events.push(markov_event(
                                tpred.app_name.clone(),
                                cycle_count,
                                ActuatorDecisionOutcome::Blocked,
                                "reflex admission blocked temporal prewarm",
                            ));
                        } else {
                            let created = match (pending_prewarm.as_ref(), identity) {
                                (None, Some(identity)) => {
                                    let forecasts =
                                        crate::daemon_dispatch_tick::decision_time_forecasts(
                                            world_model,
                                            "markov_prewarm:predicted_app",
                                            &workload,
                                            120,
                                        );
                                    pending_prewarm = Some(PendingMarkovPrewarm {
                                        predicted_pid: pid,
                                        predicted_app: tpred.app_name.clone(),
                                        source_app: fg_name.to_string(),
                                        calibration_context,
                                        lease_secs: 12.0,
                                        nomination_cycle: cycle_count,
                                        canary_issuer: None,
                                        canary_stratum_hash: None,
                                        calibration_probe: false,
                                        predicted_identity: identity,
                                        allow_kernel_acceleration: false,
                                        temporal_cache_only: true,
                                        probability: tpred.probability as f32,
                                        forecasts,
                                    });
                                    true
                                }
                                (None, None) => {
                                    decision_events.push(markov_event(
                                        tpred.app_name.clone(),
                                        cycle_count,
                                        ActuatorDecisionOutcome::Blocked,
                                        "temporal target identity unavailable",
                                    ));
                                    false
                                }
                                (Some(_), _) => false,
                            };
                            if created {
                                markov_shadow.temporal_last_app = Some(tpred.app_name.clone());
                                markov_shadow.temporal_last_at = Some(Instant::now());
                                let mut metrics = state.metrics.lock_recover();
                                metrics.metrics.temporal_prewarm_attempts =
                                    metrics.metrics.temporal_prewarm_attempts.saturating_add(1);
                                metrics.metrics.temporal_prewarm_last_app = tpred.app_name.clone();
                            }
                        }
                    }
                }
            }
        }

        // Suppress unused foreground_pid warning when not passed to jetsam paths above.
        let _ = foreground_pid;
    }

    reflex_broker.record_outcomes_for_prefix(&decision_events, "markov_prewarm:");
    MarkovTickOutput {
        temporal_hour,
        temporal_weekday,
        decision_events,
        survival_evidence,
        canary_utility_windows,
        pending_prewarm,
    }
}

fn app_names_match(actual: &str, predicted: &str) -> bool {
    actual.eq_ignore_ascii_case(predicted)
}

fn find_running_pid(collector: &SystemCollector, app_name: &str) -> Option<u32> {
    collector
        .system()
        .processes()
        .iter()
        .find(|(_, process)| process.name().eq_ignore_ascii_case(app_name))
        .map(|(pid, _)| pid.as_u32())
}

/// Apply a Markov-observed prewarm only after CognitiveCore Proposed it.
/// Teachers do not actuate; this is the executor for a Core decision.
pub struct PrewarmApplication {
    pub events: CycleDecisionEvents,
    /// One when this cycle handed the side bridge to the actuator.
    pub admitted: u64,
    /// Set when that handoff was refused before execution.
    pub block: Option<apollo_engine::engine::cognitive_model::AdmissionBlockClass>,
    /// The caller owns the exact lifecycle of an applied speculative lease.
    pub lease: Option<MarkovPrewarmLease>,
    /// The PID+original XNU birth identities verified by the local cache
    /// owner before effects were attempted. Never reconstructed from a
    /// later /proc census or an event's text target.
    pub owner_member_births: Vec<ProcessIdentity>,
}

fn make_prewarm_lease(
    pending: &PendingMarkovPrewarm,
    members: Vec<PrewarmedMember>,
    cache_bytes: u64,
    now: Instant,
) -> Option<MarkovPrewarmLease> {
    if members.is_empty() && cache_bytes == 0 {
        return None;
    }
    if !pending.lease_secs.is_finite()
        || !(5.0..=20.0).contains(&pending.lease_secs)
        || pending.source_app.is_empty()
    {
        return None;
    }
    Some(MarkovPrewarmLease {
        source_app: pending.source_app.clone(),
        predicted_app: pending.predicted_app.clone(),
        acquired_at: now,
        members,
        cache_bytes,
        expires_at: now + Duration::from_secs_f64(pending.lease_secs),
        activated: false,
        activated_at: None,
        settle_recorded: false,
        calibration_probe: pending.calibration_probe,
        calibration_context: pending.calibration_context,
        exploration: None,
    })
}

fn prewarm_execution_gate(
    metrics: &apollo_engine::engine::types::RuntimeMetrics,
) -> Option<(
    apollo_engine::engine::cognitive_model::AdmissionBlockClass,
    &'static str,
)> {
    use apollo_engine::engine::cognitive_model::AdmissionBlockClass as Block;
    if !metrics.memory_pressure_sample_fresh {
        Some((
            Block::Stale,
            "pressure sample became stale before execution",
        ))
    } else if !cache_warm_allowed_at(metrics.memory_pressure) {
        Some((Block::Pressure, "pressure rose before prewarm execution"))
    } else if !metrics.continuity_speculation_allowed {
        Some((
            Block::Continuity,
            "Continuity cancelled optional preparation",
        ))
    } else if !metrics.apollo_overhead_policy_speculation_allowed {
        Some((
            Block::Budget,
            "Apollo overhead cancelled optional preparation",
        ))
    } else if metrics.user_call_in_progress
        || metrics.user_audio_active
        || metrics.app_launching
        || metrics.window_op_active
    {
        Some((
            Block::Interaction,
            "interactive/media workload superseded optional preparation",
        ))
    } else {
        None
    }
}

/// A prewarm the runtime did not admit still belongs to that decision.
/// The receipt carries the context so the later queue fallback cannot
/// invent a second, unnamed block for the same proposal.
fn annotate_prewarm_event(
    mut event: ActuatorDecisionEvent,
    cognitive_context: Option<&CognitiveDecisionContext>,
    forecasts: &[PredictionRecord],
    canary_issuer: Option<&CanaryArmIssue>,
) -> ActuatorDecisionEvent {
    if let Some(issued) = canary_issuer {
        // The event's own proposed cycle must still match the real issued
        // cycle; with_canary_issuer enforces that equality and the correlation.
        event = event
            .with_correlation(issued.correlation.ledger_correlation_id())
            .with_canary_issuer(Some(issued.clone()));
    }
    if let Some(context) = cognitive_context {
        event = event.with_cognitive_context(context.clone());
    }
    for forecast in forecasts {
        event = event.with_prediction(forecast.clone());
    }
    event
}

fn block_if_prewarm_not_admitted(
    pending: &PendingMarkovPrewarm,
    cognitive_context: Option<&CognitiveDecisionContext>,
    cycle: u64,
) -> Option<PrewarmApplication> {
    if cognitive_context.is_some_and(|context| {
        context.materialization_id().is_some()
            && context.materialization_reason() == "materialized"
            && context.proposal_id().is_some_and(|id| id.identity == context.identity)
            && matches!(&context.intent, UnifiedIntent::Prewarm(intent) if pending.matches_intent(intent))
    }) {
        return None;
    }
    let event = annotate_prewarm_event(
        markov_event(
            pending.predicted_app.clone(),
            cycle,
            ActuatorDecisionOutcome::Blocked,
            "CognitiveRuntime did not admit this exact Markov prewarm from a valid projection",
        ),
        cognitive_context,
        &pending.forecasts,
        pending.canary_issuer.as_ref(),
    );
    let mut events = CycleDecisionEvents::default();
    events.push(event);
    Some(PrewarmApplication {
        events,
        admitted: 0,
        block: Some(apollo_engine::engine::cognitive_model::AdmissionBlockClass::Authority),
        lease: None,
        owner_member_births: Vec::new(),
    })
}

/// The only Markov canary issuance seam. The caller must already have checked
/// the exact CognitiveRuntime intent, execution budget, kill switch and native
/// PID+birth. The window callback runs BEFORE any cache operation.
///
/// A failed window prevents control withholding, not the independently
/// authorized prewarm. Neither a refused nomination nor a safety Blocked is
/// allowed to masquerade as an experimental control.
fn serve_admitted_markov_canary(
    canary: &mut MicroCanary,
    pending: &PendingMarkovPrewarm,
    pair_gate_ready: bool,
    cycle: u64,
    mut open_window: impl FnMut(CanaryWindowRequest) -> bool,
) -> Option<(CanaryArmIssue, bool)> {
    let stratum = pending.canary_stratum_hash.filter(|hash| *hash != 0)?;
    if !pair_gate_ready
        || !pending.calibration_probe
        || pending.allow_kernel_acceleration
        || pending.temporal_cache_only
    {
        return None;
    }
    let decision = canary.offer_with_stratum(
        ActuatorFamily::MarkovPrewarm,
        ActionClass::MarkovPredictedApp,
        ExplorationArm::MarkovCacheOnly,
        "markov_prewarm:predicted_app",
        stratum,
        MICRO_CANARY_POLICY_VERSION,
        cycle,
    );
    let (experiment_id, correlation, control) = match decision {
        ArmDecision::Treatment {
            experiment_id,
            correlation,
        } => (experiment_id, correlation, false),
        ArmDecision::WithholdAsControl {
            experiment_id,
            correlation,
        } => (experiment_id, correlation, true),
        ArmDecision::Proceed => return None,
    };
    let Some(issue) = canary.issued_for_arm(&decision, cycle) else {
        canary.abandon_not_comparable(experiment_id);
        return None;
    };
    let request = CanaryWindowRequest {
        experiment_id,
        served_ledger_id: correlation.ledger_correlation_id(),
        horizon_cycles: issue.horizon_cycles,
        issue: issue.clone(),
    };
    if !open_window(request) {
        canary.cancel_unserved_arm(&decision, cycle);
        return None;
    }
    if control {
        canary.confirm_control_honoured();
    }
    Some((issue, control))
}

#[allow(clippy::too_many_arguments)]
pub fn apply_pending_prewarm(
    pending: Option<PendingMarkovPrewarm>,
    cognitive_context: Option<&CognitiveDecisionContext>,
    state: &SharedState,
    collector: &SystemCollector,
    process_tree: &ProcessTree,
    coalition_tracker: &CoalitionTracker,
    cache_warmer: &mut CacheWarmer,
    frozen_state_path: &Path,
    continuity_guardian: &mut ContinuityGuardian,
    cycle: u64,
    existing_lease: bool,
    caps: &CapabilityReport,
    journal_path: &Path,
    dry_run: bool,
    saga_authority: Option<&crate::daemon_durable_unfreeze::SagaAuthority>,
    mut open_canary_window: impl FnMut(CanaryWindowRequest) -> bool,
    lab_issue: Option<LabArmIssue>,
    mut open_lab_window: impl FnMut(&LabArmIssue) -> bool,
) -> PrewarmApplication {
    let mut decision_events = CycleDecisionEvents::default();
    let Some(mut pending) = pending else {
        return PrewarmApplication {
            events: decision_events,
            admitted: 0,
            block: None,
            lease: None,
            owner_member_births: Vec::new(),
        };
    };
    if let Some(blocked) = block_if_prewarm_not_admitted(&pending, cognitive_context, cycle) {
        return blocked;
    }
    let application_block = if existing_lease {
        Some((
            apollo_engine::engine::cognitive_model::AdmissionBlockClass::Concurrency,
            "a previous prewarm lease is still active",
        ))
    } else if pending.nomination_cycle != cycle
        || !pending.lease_secs.is_finite()
        || !(5.0..=20.0).contains(&pending.lease_secs)
    {
        Some((
            apollo_engine::engine::cognitive_model::AdmissionBlockClass::Stale,
            "stale or invalid prewarm nomination",
        ))
    } else if Path::new(apollo_engine::engine::daemon_helpers::kill_switch_path()).exists() {
        Some((
            apollo_engine::engine::cognitive_model::AdmissionBlockClass::Safety,
            "daemon kill switch became active before preparation",
        ))
    } else {
        let metrics = state.metrics.lock_recover();
        prewarm_execution_gate(&metrics.metrics)
    };
    if let Some((class, reason)) = application_block {
        decision_events.push(annotate_prewarm_event(
            markov_event(
                pending.predicted_app.clone(),
                cycle,
                ActuatorDecisionOutcome::Blocked,
                reason,
            ),
            cognitive_context,
            &pending.forecasts,
            pending.canary_issuer.as_ref(),
        ));
        return PrewarmApplication {
            events: decision_events,
            admitted: 0,
            block: Some(class),
            lease: None,
            owner_member_births: Vec::new(),
        };
    }
    if !reverify_member_identity(&pending.predicted_identity) {
        decision_events.push(annotate_prewarm_event(
            markov_event(
                pending.predicted_app.clone(),
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "process identity changed before prewarm execution",
            ),
            cognitive_context,
            &pending.forecasts,
            pending.canary_issuer.as_ref(),
        ));
        return PrewarmApplication {
            events: decision_events,
            admitted: 0,
            block: Some(apollo_engine::engine::cognitive_model::AdmissionBlockClass::Stale),
            lease: None,
            owner_member_births: Vec::new(),
        };
    }
    // A Lab arm is served only after the same admission checks. A failed
    // pre-action window drops the Lab arm and leaves the ordinary prewarm.
    let mut lab_issue = lab_issue.filter(|issue| {
        issue.valid()
            && issue.family
                == apollo_engine::engine::telemetry_medallion::ActuatorFamily::MarkovPrewarm
            && issue.issued_cycle == cycle
            && issue.action_key == "markov_prewarm:predicted_app"
            && !pending.temporal_cache_only
    });
    if let Some(issue) = lab_issue.as_ref() {
        if !open_lab_window(issue) {
            lab_issue = None;
        }
    }
    if let Some(issue) = lab_issue
        .as_ref()
        .filter(|issue| issue.arm == ArmKind::Control)
    {
        let mut event = markov_event(
            pending.predicted_app.clone(),
            cycle,
            ActuatorDecisionOutcome::Blocked,
            "lab deliberate control: admitted prewarm withheld",
        )
        .with_correlation(issue.correlation.ledger_correlation_id())
        .with_lab_issuer(Some(issue.clone()), true);
        if let Some(context) = cognitive_context {
            event = event.with_cognitive_context(context.clone());
        }
        for forecast in &pending.forecasts {
            event = event.with_prediction(forecast.clone());
        }
        decision_events.push(event);
        return PrewarmApplication {
            events: decision_events,
            admitted: 1,
            block: None,
            lease: None,
            owner_member_births: Vec::new(),
        };
    }
    // All pre-application checks (including the exact Core admission) have
    // passed. Randomise here, not in the earlier Markov teacher nomination.
    let pair_gate_ready = {
        let metrics = state.metrics.lock_recover();
        apollo_engine::engine::micro_canary::pair_gate_allows_offer(
            metrics.metrics.microexperiment_endpoint_contract_ready,
            &metrics.metrics.microexperiment_pair_gate_blocker,
        )
    };
    let served = if lab_issue.is_some() {
        None
    } else {
        let mut canary = state.micro_canary.lock_recover();
        // Fail closed under the existing declared window; this is not a
        // modification of policy, lottery, budget or operator authority.
        let serial_pair_fits = canary.can_measure_serial_pair(ActuatorFamily::MarkovPrewarm);
        serve_admitted_markov_canary(
            &mut canary,
            &pending,
            // Frozen standing policy=240 cycles, two independent 120-cycle
            // windows need >=241 given post-action Gold close ordering.
            // Do not withhold a real action for an arithmetically impossible
            // pair; extending policy/TTL would expand effective authority.
            pair_gate_ready && serial_pair_fits,
            cycle,
            &mut open_canary_window,
        )
    };
    if let Some((issuer, true)) = served.as_ref() {
        decision_events.push(annotate_prewarm_event(
            markov_event(
                pending.predicted_app.clone(),
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "micro-canary deliberate control: admitted prewarm withheld",
            ),
            cognitive_context,
            &pending.forecasts,
            Some(issuer),
        ));
        return PrewarmApplication {
            events: decision_events,
            admitted: 1,
            block: None,
            lease: None,
            owner_member_births: Vec::new(),
        };
    }
    pending.canary_issuer = served.and_then(|(issue, control)| (!control).then_some(issue));
    if pending.temporal_cache_only {
        let now = Instant::now();
        let bytes = cache_warmer.warm_pid(pending.predicted_pid);
        decision_events.push(annotate_prewarm_event(
            markov_event(
                pending.predicted_app.clone(),
                cycle,
                if bytes > 0 {
                    ActuatorDecisionOutcome::Applied
                } else {
                    ActuatorDecisionOutcome::NoOp
                },
                format!("temporal_cache_bytes={bytes}"),
            ),
            cognitive_context,
            &pending.forecasts,
            pending.canary_issuer.as_ref(),
        ));
        let mut metrics = state.metrics.lock_recover();
        metrics.metrics.temporal_prewarm_applied = metrics
            .metrics
            .temporal_prewarm_applied
            .saturating_add(u64::from(bytes > 0));
        metrics.metrics.temporal_prewarm_cache_bytes = metrics
            .metrics
            .temporal_prewarm_cache_bytes
            .saturating_add(bytes);
        metrics.metrics.markov_prewarm_applied = metrics
            .metrics
            .markov_prewarm_applied
            .saturating_add(u64::from(bytes > 0));
        metrics.metrics.markov_prewarm_cache_bytes = metrics
            .metrics
            .markov_prewarm_cache_bytes
            .saturating_add(bytes);
        if bytes > 0 {
            metrics.metrics.markov_prewarm_active = true;
            metrics.metrics.markov_prewarm_members = 0;
        }
        return PrewarmApplication {
            events: decision_events,
            admitted: 1,
            block: None,
            lease: make_prewarm_lease(&pending, Vec::new(), bytes, now),
            owner_member_births: Vec::new(),
        };
    }
    let now = Instant::now();
    let (
        members,
        cache_bytes,
        unfrozen_count,
        conflict_skips,
        _identity_recheck_failed,
        member_events,
    ) = acquire_coalition_prewarm(
        pending.predicted_pid,
        state,
        collector,
        process_tree,
        coalition_tracker,
        cache_warmer,
        frozen_state_path,
        // Optional kernel writes cannot survive a daemon crash reliably until
        // each speculative effect has durable pre-apply rollback ownership.
        // The existing safe cache-only preparation remains available.
        markov_kernel_mutation_admitted(pending.allow_kernel_acceleration),
        continuity_guardian,
        cycle,
        caps,
        journal_path,
        dry_run,
        saga_authority,
    );
    decision_events.extend_buffer(&member_events);
    let applied = !members.is_empty();
    let event = markov_event(
        pending.predicted_app.clone(),
        cycle,
        if applied {
            ActuatorDecisionOutcome::Applied
        } else {
            ActuatorDecisionOutcome::NoOp
        },
        format!(
            "coalition_members={} cache_bytes={} conflict_skips={}",
            members.len(),
            cache_bytes,
            conflict_skips
        ),
    );
    let mut event = annotate_prewarm_event(
        event,
        cognitive_context,
        &pending.forecasts,
        pending.canary_issuer.as_ref(),
    );
    if applied {
        if let Some(issue) = lab_issue
            .as_ref()
            .filter(|issue| issue.arm == ArmKind::Treatment)
        {
            event = event
                .with_correlation(issue.correlation.ledger_correlation_id())
                .with_lab_issuer(Some(issue.clone()), false);
        }
    }
    decision_events.push(event);
    let mut metrics = state.metrics.lock_recover();
    metrics.metrics.markov_prewarm_applied += u64::from(applied);
    metrics.metrics.markov_prewarm_members_applied += members.len() as u64;
    metrics.metrics.markov_prewarm_cache_bytes = metrics
        .metrics
        .markov_prewarm_cache_bytes
        .saturating_add(cache_bytes);
    metrics.metrics.unfreezes_applied += unfrozen_count;
    metrics.metrics.markov_prewarm_conflict_skips_total = metrics
        .metrics
        .markov_prewarm_conflict_skips_total
        .saturating_add(conflict_skips);
    if applied {
        metrics.metrics.markov_prewarm_active = true;
        metrics.metrics.markov_prewarm_members = members.len() as u32;
    }
    PrewarmApplication {
        events: decision_events,
        admitted: 1,
        block: None,
        owner_member_births: members
            .iter()
            .map(|member| ProcessIdentity {
                pid: member.pid,
                start_sec: member.start_sec,
                start_usec: member.start_usec,
                name: member.name.clone(),
            })
            .collect(),
        lease: make_prewarm_lease(&pending, members, cache_bytes, now),
    }
}

const MAX_PREWARM_MEMBERS: usize = 6;

// Fail closed: the periodic LearnedState snapshot is not a write-ahead
// journal. Markov can resume kernel acceleration only after a bounded,
// mechanically tested durable rollback protocol exists.
const MARKOV_KERNEL_DURABLE_ROLLBACK_READY: bool = false;

fn markov_kernel_mutation_admitted(requested: bool) -> bool {
    requested && MARKOV_KERNEL_DURABLE_ROLLBACK_READY
}

/// Select a bounded process-tree family and confirm each child against the
/// root's XNU resource coalition. This keeps selection O(k) in the predicted
/// app's family rather than rescanning/probing every process on the host.
fn coalition_candidates(
    root_pid: u32,
    collector: &SystemCollector,
    process_tree: &ProcessTree,
    coalition_tracker: &CoalitionTracker,
) -> Vec<(u32, String, f32)> {
    let root_coalition = coalition_tracker.get_coalition_id(root_pid);
    let mut pids = process_tree.cascade_pids(root_pid);
    if !pids.contains(&root_pid) {
        pids.push(root_pid);
    }

    let candidates: Vec<(u32, String, f32)> = pids
        .into_iter()
        .filter(|pid| {
            *pid == root_pid
                || root_coalition == 0
                || coalition_tracker.get_coalition_id(*pid) == root_coalition
        })
        .filter_map(|pid| {
            collector
                .system()
                .process(sysinfo::Pid::from_u32(pid))
                .map(|process| (pid, process.name().to_string(), process.cpu_usage()))
        })
        .collect();

    rank_and_cap_candidates(candidates, root_pid)
}

fn rank_and_cap_candidates(
    mut candidates: Vec<(u32, String, f32)>,
    root_pid: u32,
) -> Vec<(u32, String, f32)> {
    // Root first for lifecycle/coordination, then hottest helpers. The fixed
    // cap bounds Mach calls and speculative cache footprint for large browsers.
    candidates.sort_by(|a, b| {
        let a_root = a.0 == root_pid;
        let b_root = b.0 == root_pid;
        b_root
            .cmp(&a_root)
            .then_with(|| b.2.total_cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    candidates.truncate(MAX_PREWARM_MEMBERS);
    candidates
}

#[allow(clippy::too_many_arguments)]
fn acquire_coalition_prewarm(
    root_pid: u32,
    state: &SharedState,
    collector: &SystemCollector,
    process_tree: &ProcessTree,
    coalition_tracker: &CoalitionTracker,
    cache_warmer: &mut CacheWarmer,
    frozen_state_path: &Path,
    allow_kernel_acceleration: bool,
    continuity_guardian: &mut ContinuityGuardian,
    cycle: u64,
    caps: &CapabilityReport,
    journal_path: &Path,
    dry_run: bool,
    saga_authority: Option<&crate::daemon_durable_unfreeze::SagaAuthority>,
) -> (
    Vec<PrewarmedMember>,
    u64,
    u64,
    u64,
    bool,
    CycleDecisionEvents,
) {
    let mut decision_events = CycleDecisionEvents::default();
    let candidates = coalition_candidates(root_pid, collector, process_tree, coalition_tracker);
    let eligible: Vec<(u32, String, bool, ProcessIdentity)> = candidates
        .into_iter()
        .filter_map(|(pid, name, _)| {
            let (user_target, kernel_boost_allowed) = prewarm_target_modes(
                pid,
                std::process::id(),
                apollo_engine::engine::process_identity::is_apple_platform_process(pid),
                apollo_engine::engine::safety::is_boost_forbidden(&name),
            );
            let identity = ProcessIdentity::from_pid(pid)?;
            user_target.then_some((pid, name, kernel_boost_allowed, identity))
        })
        .collect();

    // Remove every selected member under one lock and persist once. This avoids
    // one lock + JSON rewrite per helper in a multi-process application.
    let thawed = {
        let mut frozen_guard = state.frozen_state.lock_recover();
        let entries: std::collections::HashMap<u32, apollo_engine::engine::types::FrozenEntry> =
            if allow_kernel_acceleration {
                eligible
                    .iter()
                    .filter_map(|(pid, _, _, _)| {
                        frozen_guard.get(pid).map(|entry| (*pid, entry.clone()))
                    })
                    .collect()
            } else {
                std::collections::HashMap::new()
            };
        let outcome = crate::daemon_durable_unfreeze::unfreeze_entries(
            &entries,
            state,
            caps,
            journal_path,
            dry_run,
            continuity_guardian,
            saga_authority,
        );
        for pid in outcome.forgettable_pids() {
            frozen_guard.remove(&pid);
        }
        if !entries.is_empty() {
            write_frozen_state(frozen_state_path, &frozen_guard);
        }
        decision_events.extend_buffer(
            &apollo_engine::engine::daemon_helpers::unfreeze_outcome_events(
                "unfreeze:markov_prewarm",
                "focus-markov",
                cycle,
                &outcome,
            ),
        );
        outcome
            .applied_pids
            .into_iter()
            .collect::<std::collections::HashSet<_>>()
    };

    let mut members = Vec::with_capacity(eligible.len());
    let mut total_cache_bytes = 0u64;
    let mut conflict_skips = 0u64;
    let mut identity_recheck_failed = false;
    for (pid, name, kernel_boost_allowed, identity) in eligible {
        if !reverify_member_identity(&identity) {
            identity_recheck_failed = true;
            decision_events.push(markov_member_effect_event(
                pid,
                &name,
                MarkovMemberEffect::Cache,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "process identity changed before prewarm mutation",
            ));
            continue;
        }
        let mut kernel_boost_allowed = kernel_boost_allowed && allow_kernel_acceleration;
        if kernel_boost_allowed {
            if let Err(blocker) = continuity_guardian.authorize_direct_effect(
                ActionRisk::SoftReversible,
                DirectActionTarget {
                    pid,
                    start_sec: identity.start_sec,
                    start_usec: identity.start_usec,
                },
                AuthorityPurpose::Normal,
            ) {
                kernel_boost_allowed = false;
                decision_events.push(markov_member_effect_event(
                    pid,
                    &name,
                    MarkovMemberEffect::MachTier,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    blocker.as_str(),
                ));
            }
        }
        let jetsam_effect =
            apollo_engine::engine::effect_ledger::AppliedEffect::JetsamPriority { pid, prior: -1 };
        let tier_effect = apollo_engine::engine::effect_ledger::AppliedEffect::MachTier { pid };
        let task_effect = apollo_engine::engine::effect_ledger::AppliedEffect::TaskQoS { pid };
        let birth = (identity.start_sec, identity.start_usec);
        let jetsam_candidate = kernel_boost_allowed
            && markov_native_slot_available(
                &jetsam_effect,
                birth,
                apollo_engine::engine::effect_ledger::is_global_tracked(&jetsam_effect),
                apollo_engine::engine::effect_ledger::global_actuator_slots_admit_birth,
            );
        let tier_candidate = kernel_boost_allowed
            && markov_native_slot_available(
                &tier_effect,
                birth,
                apollo_engine::engine::effect_ledger::is_global_tracked(&tier_effect),
                apollo_engine::engine::effect_ledger::global_actuator_slots_admit_birth,
            );
        let task_candidate = kernel_boost_allowed
            && markov_native_slot_available(
                &task_effect,
                birth,
                apollo_engine::engine::effect_ledger::is_global_tracked(&task_effect),
                apollo_engine::engine::effect_ledger::global_actuator_slots_admit_birth,
            );
        // These three independent kernel writes need distinct exclusive
        // reservations held until their matching EffectLedger records below.
        // A busy effect kind is withheld; it is never credited as NoOp.
        let _jetsam_slot_guard = jetsam_candidate
            .then(|| {
                apollo_engine::engine::effect_ledger::try_begin_global_actuator_slots(
                    &[jetsam_effect],
                    birth,
                )
            })
            .flatten();
        let _tier_slot_guard = tier_candidate
            .then(|| {
                apollo_engine::engine::effect_ledger::try_begin_global_actuator_slots(
                    &[tier_effect],
                    birth,
                )
            })
            .flatten();
        let _task_slot_guard = task_candidate
            .then(|| {
                apollo_engine::engine::effect_ledger::try_begin_global_actuator_slots(
                    &[task_effect],
                    birth,
                )
            })
            .flatten();
        let jetsam_available = _jetsam_slot_guard.is_some();
        let tier_available = _tier_slot_guard.is_some();
        let task_available = _task_slot_guard.is_some();
        conflict_skips = conflict_skips
            .saturating_add(u64::from(kernel_boost_allowed && !jetsam_available))
            .saturating_add(u64::from(kernel_boost_allowed && !tier_available))
            .saturating_add(u64::from(kernel_boost_allowed && !task_available));

        if kernel_boost_allowed && !jetsam_available {
            decision_events.push(markov_member_effect_event(
                pid,
                &name,
                MarkovMemberEffect::Jetsam,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "effect ownership conflict",
            ));
        }
        if kernel_boost_allowed && !tier_available {
            decision_events.push(markov_member_effect_event(
                pid,
                &name,
                MarkovMemberEffect::MachTier,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "effect ownership conflict",
            ));
        }
        if kernel_boost_allowed && !task_available {
            decision_events.push(markov_member_effect_event(
                pid,
                &name,
                MarkovMemberEffect::TaskQos,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "effect ownership conflict",
            ));
        }

        let prior_jetsam = if jetsam_available {
            jetsam_control::get_priority(pid).unwrap_or(-1)
        } else {
            -1
        };
        // Never apply a speculative jetsam mutation without a recoverable
        // prior. The EffectLedger cannot undo an unknown (-1) prior, so a
        // successful set would otherwise survive the Markov lease release.
        let jetsam_applied =
            if jetsam_available && !prewarm_jetsam_apply_allowed(jetsam_available, prior_jetsam) {
                decision_events.push(markov_member_effect_event(
                    pid,
                    &name,
                    MarkovMemberEffect::Jetsam,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "prior jetsam priority unavailable; reversible pre-warm refused",
                ));
                false
            } else if jetsam_available && identity.is_still_valid() {
                match jetsam_control::set_priority(pid, jetsam_control::priority::FOREGROUND) {
                    Ok(()) => {
                        decision_events.push(markov_member_effect_event(
                            pid,
                            &name,
                            MarkovMemberEffect::Jetsam,
                            cycle,
                            ActuatorDecisionOutcome::Applied,
                            "foreground jetsam band applied",
                        ));
                        true
                    }
                    Err(error) => {
                        let refused =
                            apollo_engine::engine::effect_ledger::memorystatus_permission_refusal(
                                &error,
                            );
                        decision_events.push(markov_member_effect_event(
                            pid,
                            &name,
                            MarkovMemberEffect::Jetsam,
                            cycle,
                            if refused {
                                ActuatorDecisionOutcome::Blocked
                            } else {
                                ActuatorDecisionOutcome::Failed
                            },
                            if refused {
                                format!("protected process: jetsam apply refused: {error}")
                            } else {
                                format!("jetsam apply failed: {error}")
                            },
                        ));
                        false
                    }
                }
            } else {
                false
            };
        let (tier_applied, task_qos_applied) = if tier_available || task_available {
            let mut qos = state.mach_qos.lock_recover();
            let tier = tier_available.then(|| {
                qos.set_tier_audited_if(pid, SchedulingTier::Foreground, || {
                    identity.is_still_valid()
                })
            });
            let task_qos = task_available.then(|| {
                qos.set_latency_and_throughput_for_birth(
                    pid,
                    LatencyTier::Interactive,
                    ThroughputTier::High,
                    (identity.start_sec, identity.start_usec),
                )
            });
            if let Some((outcome, disposition)) = tier.as_ref() {
                let (event_outcome, detail) = mach_tier_receipt(
                    outcome,
                    *disposition,
                    "Mach tier applied",
                    "Mach tier already set",
                    "Mach tier apply failed",
                );
                decision_events.push(markov_member_effect_event(
                    pid,
                    &name,
                    MarkovMemberEffect::MachTier,
                    cycle,
                    event_outcome,
                    detail,
                ));
            }
            if let Some(outcome) = task_qos.as_ref() {
                let (event_outcome, detail) = task_qos_receipt(
                    outcome,
                    ActuatorDecisionOutcome::Applied,
                    "task QoS applied",
                    "task QoS already set",
                    "task QoS apply failed",
                );
                decision_events.push(markov_member_effect_event(
                    pid,
                    &name,
                    MarkovMemberEffect::TaskQos,
                    cycle,
                    event_outcome,
                    detail,
                ));
            }
            (
                tier.as_ref().is_some_and(|(outcome, _)| outcome.mutated),
                task_qos.is_some_and(|outcome| outcome.mutated),
            )
        } else {
            (false, false)
        };
        let cache_bytes = cache_warmer.warm_coalition_member(pid, total_cache_bytes);
        decision_events.push(markov_member_effect_event(
            pid,
            &name,
            MarkovMemberEffect::Cache,
            cycle,
            if cache_bytes > 0 {
                ActuatorDecisionOutcome::Applied
            } else {
                ActuatorDecisionOutcome::NoOp
            },
            format!("cache_bytes={cache_bytes}"),
        ));
        total_cache_bytes = total_cache_bytes.saturating_add(cache_bytes);
        let unfrozen = thawed.contains(&pid);

        if jetsam_applied {
            apollo_engine::engine::effect_ledger::record_global(
                apollo_engine::engine::effect_ledger::AppliedEffect::JetsamPriority {
                    pid,
                    prior: prior_jetsam,
                },
                Duration::from_secs(20),
                (identity.start_sec, identity.start_usec),
                "markov coalition pre-warm: jetsam FOREGROUND",
            );
        }
        if tier_applied {
            apollo_engine::engine::effect_ledger::record_global(
                apollo_engine::engine::effect_ledger::AppliedEffect::MachTier { pid },
                Duration::from_secs(20),
                (identity.start_sec, identity.start_usec),
                "markov coalition pre-warm: Foreground tier",
            );
        }
        if task_qos_applied {
            apollo_engine::engine::effect_ledger::record_global(
                apollo_engine::engine::effect_ledger::AppliedEffect::TaskQoS { pid },
                Duration::from_secs(20),
                (identity.start_sec, identity.start_usec),
                "markov coalition pre-warm: interactive task QoS",
            );
        }

        if unfrozen || jetsam_applied || tier_applied || task_qos_applied || cache_bytes > 0 {
            members.push(PrewarmedMember {
                pid,
                name,
                start_sec: identity.start_sec,
                start_usec: identity.start_usec,
                prior_jetsam,
                jetsam_applied,
                tier_applied,
                task_qos_applied,
            });
        }
    }

    (
        members,
        total_cache_bytes,
        thawed.len() as u64,
        conflict_skips,
        identity_recheck_failed,
        decision_events,
    )
}

fn prewarm_window_open(
    probability: f64,
    time_to_switch: f64,
    resources_healthy: bool,
    probability_floor: f64,
) -> bool {
    resources_healthy
        && probability >= probability_floor.clamp(0.50, 0.54)
        && time_to_switch.is_finite()
        && (-2.0..=12.0).contains(&time_to_switch)
}

fn current_markov_resource_gate(state: &SharedState) -> MarkovResourceGateStatus {
    let metrics = state.metrics.lock_recover();
    MarkovResourceGateStatus::evaluate_observed(
        metrics.metrics.memory_pressure_sample_fresh,
        cache_warm_allowed_at(metrics.metrics.memory_pressure),
        metrics.metrics.continuity_speculation_allowed,
        metrics.metrics.apollo_overhead_policy_speculation_allowed,
    )
}

fn overhead_denial_label(stored: &str) -> &'static str {
    match stored {
        "overhead-budget:realtime-media" => "overhead-budget:realtime-media",
        "overhead-budget:stutter" => "overhead-budget:stutter",
        "overhead-budget:stutter:refault" => "overhead-budget:stutter:refault",
        "overhead-budget:stutter:stall" => "overhead-budget:stutter:stall",
        "overhead-budget:stutter:swap" => "overhead-budget:stutter:swap",
        "overhead-budget:stutter:thrash" => "overhead-budget:stutter:thrash",
        "overhead-budget:stutter:compositor" => "overhead-budget:stutter:compositor",
        "overhead-budget:stutter:fluidity" => "overhead-budget:stutter:fluidity",
        "overhead-budget:memory-flow" => "overhead-budget:memory-flow",
        "overhead-budget:compute" => "overhead-budget:compute",
        "overhead-budget:media-compositor" => "overhead-budget:media-compositor",
        "overhead-budget:level" => "overhead-budget:level",
        "overhead-budget:hold" => "overhead-budget:hold",
        _ => "overhead-budget",
    }
}

fn attributed_gate_blocker(
    blocker: MarkovResourceGateBlocker,
    overhead_denial: &'static str,
) -> &'static str {
    if blocker == MarkovResourceGateBlocker::Overhead {
        overhead_denial
    } else {
        blocker.as_str()
    }
}

fn is_measured_resource_blocker(blocker: &str) -> bool {
    blocker == "resource-pressure" || blocker == "resource-unknown"
}

fn prewarm_blocker(
    probability: f64,
    time_to_switch: f64,
    gate_blocker: &'static str,
    probability_floor: f64,
    admission: PrewarmAdmission,
) -> &'static str {
    if gate_blocker != "ready" {
        gate_blocker
    } else if probability < probability_floor.clamp(0.50, 0.54) {
        "confidence"
    } else if !time_to_switch.is_finite() || !(-2.0..=12.0).contains(&time_to_switch) {
        "timing"
    } else if admission == PrewarmAdmission::Quarantined {
        "quarantine"
    } else {
        "ready"
    }
}

fn markov_blocker_outcome(blocker: &str) -> ActuatorDecisionOutcome {
    if blocker == "quarantine" {
        ActuatorDecisionOutcome::Vetoed
    } else {
        ActuatorDecisionOutcome::Blocked
    }
}

fn contextual_prewarm_probability_floor(bias: ContextualActionBias) -> f64 {
    if !bias.is_informative() {
        return 0.50;
    }
    let score = bias.score.clamp(-1.0, 1.0);
    if score < 0.0 {
        0.50 - 0.04 * score
    } else {
        0.50
    }
}

fn contextual_prewarm_lease_secs(base_secs: f64, bias: ContextualActionBias) -> f64 {
    if !bias.is_informative() {
        return base_secs.clamp(5.0, 20.0);
    }
    (base_secs * (1.0 + 0.15 * bias.score.clamp(-1.0, 1.0))).clamp(5.0, 20.0)
}

fn prediction_window_open(probability: f64, time_to_switch: f64) -> bool {
    probability >= 0.50 && time_to_switch.is_finite() && (-2.0..=12.0).contains(&time_to_switch)
}

fn normalize_markov_timing(time_to_switch: f64) -> (f64, f64) {
    if !time_to_switch.is_finite() {
        return (0.0, 0.0);
    }
    (time_to_switch.max(0.0), (-time_to_switch).max(0.0))
}

/// Why a shadow prediction failed. `markov_shadow_misses` collapses these two
/// into one number, and they mean opposite things: one is the model being
/// wrong, the other is the model being right about an event that had not
/// happened yet when the window closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShadowMissReason {
    /// The user switched to a different application. A prediction error.
    WrongApp,
    /// No transition happened inside the horizon. This is **all** it means:
    /// it is not evidence the prediction was correct-but-late, which needs a
    /// later observation of the predicted target and is counted as `late_hit`.
    Timeout,
}

/// Classify a miss. Kept separate from `shadow_lease_resolution` so the
/// resolution logic that already exists is not disturbed.
/// How long after a timeout the predicted target still counts as a late
/// arrival. Long enough to catch a slow switch, short enough that an unrelated
/// visit to the same app hours later is not mistaken for the prediction coming
/// true.
const SHADOW_LATE_HIT_GRACE: Duration = Duration::from_secs(60);

fn shadow_miss_reason(
    lease: &MarkovShadowLease,
    foreground_app: Option<&str>,
    now: Instant,
) -> ShadowMissReason {
    let left_source = foreground_app
        .map(|app| !app_names_match(app, &lease.source_app))
        .unwrap_or(false);
    if left_source {
        ShadowMissReason::WrongApp
    } else {
        debug_assert!(
            now >= lease.expires_at,
            "a miss is either a switch or an expiry"
        );
        ShadowMissReason::Timeout
    }
}

/// The most late arrivals kept at once.
///
/// Each is a closed prediction waiting to see whether its target shows up
/// during the grace window. Unbounded, a machine that predicts often and
/// switches rarely grows the list without limit; 32 is the same order as the
/// prediction rate over one grace window, so a real late arrival is never
/// evicted before it can be recognised.
const MAX_SHADOW_TOMBSTONES: usize = 32;

/// What a closed passive forecast actually showed.
///
/// `shadow_lease_resolution` collapses two different findings into `Miss`: a
/// different app taking focus, which is an observation that the predicted
/// target was wrong, and the horizon expiring with the user still in the
/// source app, which observed nothing at all. Charging both to the same
/// counter lets a quiet machine look like a bad model, and — because the
/// prewarm quarantine reads that counter — lets it extend a quarantine over
/// an action that never happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassiveForecastOutcome {
    /// The predicted app took focus inside the horizon.
    Hit,
    /// A different app took focus. The destination prediction was wrong, and
    /// this is the only outcome allowed to say so.
    WrongTarget,
    /// The horizon expired with no transition observed. Timing evidence, not
    /// destination evidence: it may lower the timing calibration and must
    /// never mark the target wrong.
    Censored,
}

/// Classify a closed passive forecast. `None` means still open.
fn passive_forecast_outcome(
    lease: &MarkovShadowLease,
    foreground_app: Option<&str>,
    now: Instant,
) -> Option<PassiveForecastOutcome> {
    if foreground_app
        .map(|app| app_names_match(app, &lease.predicted_app))
        .unwrap_or(false)
    {
        return Some(PassiveForecastOutcome::Hit);
    }
    // Order matters. A different app in the foreground is an observation and
    // outranks the clock, so a transition that happens on the same cycle the
    // horizon expires is still read as a wrong target rather than silence.
    if foreground_app
        .map(|app| !app_names_match(app, &lease.source_app))
        .unwrap_or(false)
    {
        return Some(PassiveForecastOutcome::WrongTarget);
    }
    if now >= lease.expires_at {
        return Some(PassiveForecastOutcome::Censored);
    }
    None
}

/// What a closed forecast says about the *destination*, if anything.
///
/// `record_prewarm_outcome_with_context` takes a bare `hit: bool`, so there was
/// no way to say "observed nothing". A timeout went in as `hit = false`,
/// indistinguishable from the user having switched somewhere else, and the
/// prewarm quarantine reads that calibration — so an hour of the user not
/// switching apps could extend a quarantine over an action that never ran.
///
/// `None` means the calibration is left alone. The timing evidence a timeout
/// does carry is recorded elsewhere: the tombstone that may still resolve as a
/// late hit, and `markov_shadow_timeout_unresolved` when it does not.
fn destination_evidence(outcome: PassiveForecastOutcome) -> Option<bool> {
    match outcome {
        PassiveForecastOutcome::Hit => Some(true),
        PassiveForecastOutcome::WrongTarget => Some(false),
        PassiveForecastOutcome::Censored => None,
    }
}

/// Counts from one pass over the late-arrival list.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ShadowTombstoneResolution {
    late_hits: u64,
    grace_expired: u64,
}

/// Resolve late arrivals. Safe to call on every cycle, and it must be.
///
/// This used to run only inside `if matches!(shadow_resolution, Hit | Miss)`,
/// which needs an active lease that resolved on the same cycle. A late arrival
/// was therefore only ever recognised when a second, unrelated prediction
/// happened to close alongside it — so the counter measured how busy the
/// predictor was, not how often it was merely early.
fn resolve_shadow_tombstones(
    tombstones: &mut Vec<ShadowTombstone>,
    foreground_app: Option<&str>,
    now: Instant,
) -> ShadowTombstoneResolution {
    let mut resolution = ShadowTombstoneResolution::default();
    tombstones.retain(|tombstone| {
        if foreground_app
            .map(|app| app_names_match(app, &tombstone.predicted_app))
            .unwrap_or(false)
        {
            resolution.late_hits += 1;
            tracing::info!(
                predicted_target = %tombstone.predicted_app,
                source_app = %tombstone.source_app,
                lead_ms = now.duration_since(tombstone.opened_at).as_millis() as u64,
                overdue_ms = now
                    .checked_duration_since(tombstone.expires_at)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0),
                blocker_at_open = tombstone.blocker_at_open,
                outcome = "late-hit",
                "markov shadow resolution"
            );
            return false;
        }
        if now >= tombstone.grace_until {
            resolution.grace_expired += 1;
            return false;
        }
        true
    });
    resolution
}

/// Record a closed prediction, evicting the oldest once at capacity.
fn push_shadow_tombstone(tombstones: &mut Vec<ShadowTombstone>, tombstone: ShadowTombstone) {
    if tombstones.len() >= MAX_SHADOW_TOMBSTONES {
        tombstones.remove(0);
    }
    tombstones.push(tombstone);
}

/// Whether this opportunity may be offered to the micro-canary as a
/// cache-only treatment.
///
/// The experiment compares arms, so the treatment has to be the thing it
/// claims to be. `Probe` is the cache-only admission — `Ready` permits kernel
/// acceleration and `Quarantined` permits nothing — and an actuation that also
/// moves QoS is a different intervention wearing the same label. Either one
/// alone disqualifies the sample; measuring a mislabelled arm is worse than
/// measuring nothing, because the result reads as evidence.
fn cache_only_micro_canary_eligible(
    admission: PrewarmAdmission,
    actuation_changes_qos: bool,
) -> bool {
    matches!(admission, PrewarmAdmission::Probe) && !actuation_changes_qos
}

fn shadow_lease_resolution(
    lease: &MarkovShadowLease,
    foreground_app: Option<&str>,
    now: Instant,
) -> LeaseResolution {
    if foreground_app
        .map(|app| app_names_match(app, &lease.predicted_app))
        .unwrap_or(false)
    {
        LeaseResolution::Hit
    } else if foreground_app
        .map(|app| !app_names_match(app, &lease.source_app))
        .unwrap_or(false)
        || now >= lease.expires_at
    {
        LeaseResolution::Miss
    } else {
        LeaseResolution::Pending
    }
}

fn maybe_record_settle(
    lease: &mut MarkovPrewarmLease,
    target_is_foreground: bool,
    fluidity_degraded: bool,
    app_launching: bool,
    now: Instant,
) -> bool {
    if !lease.activated
        || !target_is_foreground
        || lease.settle_recorded
        || lease.activated_at == Some(now)
    {
        return false;
    }
    if !fluidity_degraded && !app_launching {
        lease.settle_recorded = true;
        return true;
    }
    false
}

fn prewarm_target_modes(
    pid: u32,
    own_pid: u32,
    apple_platform: bool,
    boost_forbidden: bool,
) -> (bool, bool) {
    let user_target = pid != own_pid && !apple_platform;
    (user_target, user_target && !boost_forbidden)
}

fn lease_resolution(
    lease: &MarkovPrewarmLease,
    foreground_app: Option<&str>,
    now: Instant,
) -> LeaseResolution {
    let target_is_foreground = foreground_app
        .map(|app| app_names_match(app, &lease.predicted_app))
        .unwrap_or(false);
    if lease.activated {
        // A hit does not turn a speculative lease into permanent priority.
        // Keep only the short launch/transition window, then restore every
        // reversible kernel mutation even if the app remains foreground.
        if now >= lease.expires_at {
            LeaseResolution::Completed
        } else if target_is_foreground || foreground_app.is_none() {
            LeaseResolution::Pending
        } else {
            LeaseResolution::Completed
        }
    } else if target_is_foreground {
        LeaseResolution::Hit
    } else if foreground_app
        .map(|app| !app_names_match(app, &lease.source_app))
        .unwrap_or(false)
    {
        // A next-app prediction is disproven as soon as a different app wins
        // focus. Do not hold speculative priority until the timer expires.
        LeaseResolution::Miss
    } else if now >= lease.expires_at {
        LeaseResolution::Miss
    } else {
        LeaseResolution::Pending
    }
}

/// Release all reversible kernel state associated with one prediction.
/// Also used on clean daemon shutdown so a pre-warm cannot ratchet across a
/// service restart.
#[derive(Debug, Default)]
pub struct MarkovReleaseReport {
    #[allow(dead_code)]
    pub reverted_effects: u64,
    #[allow(dead_code)]
    pub deferred_effects: u64,
    pub decision_events: CycleDecisionEvents,
}

pub fn release_markov_prewarm(
    lease: MarkovPrewarmLease,
    state: &SharedState,
    cycle: u64,
) -> MarkovReleaseReport {
    let mut reverted = false;
    let mut reverted_effects = 0u64;
    let mut deferred_effects = 0u64;
    let mut decision_events = CycleDecisionEvents::default();
    let member_count = lease.members.len();
    let cache_bytes = lease.cache_bytes;
    let calibration_probe = lease.calibration_probe;
    let exploration = lease.exploration.clone();
    let exploration_target = lease.predicted_app.clone();
    for member in lease.members {
        let observed_identity = ProcessIdentity::from_pid(member.pid);
        if !observed_identity
            .as_ref()
            .is_some_and(|current| markov_member_matches_identity(&member, current))
        {
            let recycled = confirmed_prewarm_pid_reuse(&member, observed_identity.as_ref());
            if member.jetsam_applied {
                if recycled {
                    apollo_engine::engine::effect_ledger::forget_global_if_justification_and_birth(
                        &apollo_engine::engine::effect_ledger::AppliedEffect::JetsamPriority {
                            pid: member.pid,
                            prior: member.prior_jetsam,
                        },
                        "markov coalition pre-warm: jetsam FOREGROUND",
                        (member.start_sec, member.start_usec),
                    );
                } else {
                    deferred_effects = deferred_effects.saturating_add(1);
                }
                decision_events.push(markov_member_effect_event(
                    member.pid,
                    &member.name,
                    MarkovMemberEffect::Jetsam,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "identity not verified; rollback retained unless PID reuse confirmed",
                ));
            }
            if member.tier_applied {
                if recycled {
                    apollo_engine::engine::effect_ledger::forget_global_if_justification_and_birth(
                        &apollo_engine::engine::effect_ledger::AppliedEffect::MachTier {
                            pid: member.pid,
                        },
                        "markov coalition pre-warm: Foreground tier",
                        (member.start_sec, member.start_usec),
                    );
                } else {
                    deferred_effects = deferred_effects.saturating_add(1);
                }
                decision_events.push(markov_member_effect_event(
                    member.pid,
                    &member.name,
                    MarkovMemberEffect::MachTier,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "identity not verified; rollback retained unless PID reuse confirmed",
                ));
            }
            if member.task_qos_applied {
                if recycled {
                    apollo_engine::engine::effect_ledger::forget_global_if_justification_and_birth(
                        &apollo_engine::engine::effect_ledger::AppliedEffect::TaskQoS {
                            pid: member.pid,
                        },
                        "markov coalition pre-warm: interactive task QoS",
                        (member.start_sec, member.start_usec),
                    );
                } else {
                    deferred_effects = deferred_effects.saturating_add(1);
                }
                decision_events.push(markov_member_effect_event(
                    member.pid,
                    &member.name,
                    MarkovMemberEffect::TaskQos,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "identity not verified; rollback retained unless PID reuse confirmed",
                ));
            }
            if recycled {
                // The old Markov member's PID may now belong to a different
                // application with an independently recorded tier and undo.
                // Retire only the original cache incarnation; no readback or
                // kernel restore is inferred by cache removal.
                state
                    .mach_qos
                    .lock_recover()
                    .remove_if_birth(member.pid, (member.start_sec, member.start_usec));
            }
            continue;
        }
        if member.jetsam_applied {
            let effect = apollo_engine::engine::effect_ledger::AppliedEffect::JetsamPriority {
                pid: member.pid,
                prior: member.prior_jetsam,
            };
            const OWNER: &str = "markov coalition pre-warm: jetsam FOREGROUND";
            if apollo_engine::engine::effect_ledger::is_global_owner_for_birth(
                &effect,
                OWNER,
                (member.start_sec, member.start_usec),
            ) {
                match prewarm_jetsam_restore(member.prior_jetsam) {
                    Some(restore) => {
                        use apollo_engine::engine::effect_ledger::{
                            is_global_owner_for_birth, restore_pid_only_if_needed,
                            try_begin_global_actuator_slots, ReconcileDisposition,
                        };
                        let birth = (member.start_sec, member.start_usec);
                        let slot = try_begin_global_actuator_slots(&[effect], birth);
                        let disposition = match slot {
                            Some(_held) if is_global_owner_for_birth(&effect, OWNER, birth) => {
                                restore_pid_only_if_needed(
                                    (member.start_sec, member.start_usec),
                                    || {
                                        let birth =
                                            apollo_engine::engine::daemon_helpers::pid_start_time(
                                                member.pid,
                                            );
                                        (birth.0 > 0).then_some(birth)
                                    },
                                    || {
                                        let result =
                                            jetsam_control::set_priority(member.pid, restore);
                                        let errno = result
                                    .as_ref()
                                    .err()
                                    .and_then(|error| {
                                        apollo_engine::engine::effect_ledger::memorystatus_errno(error)
                                    });
                                        (result.is_ok(), errno)
                                    },
                                    || {
                                        jetsam_control::get_priority(member.pid)
                                            .map(|value| value == restore)
                                    },
                                )
                            }
                            _ => ReconcileDisposition::Blocked,
                        };
                        let (outcome, detail) = match disposition {
                            apollo_engine::engine::effect_ledger::ReconcileDisposition::Reverted => {
                                // PID+birth+native readback are corroborated,
                                // but a same-birth reapply may have happened
                                // since the old ledger snapshot. Preserve the
                                // independent undo instead of deleting it by
                                // PID/family/justification alone.
                                reverted_effects += 1;
                                reverted = true;
                                (
                                    ActuatorDecisionOutcome::Reverted,
                                    format!("jetsam priority={restore} independently read back"),
                                )
                            }
                            apollo_engine::engine::effect_ledger::ReconcileDisposition::Blocked => {
                                deferred_effects += 1;
                                (
                                    ActuatorDecisionOutcome::Blocked,
                                    "jetsam restore slot, identity, permission or readback unavailable".to_string(),
                                )
                            }
                            apollo_engine::engine::effect_ledger::ReconcileDisposition::Failed => {
                                deferred_effects += 1;
                                (
                                    ActuatorDecisionOutcome::Failed,
                                    "jetsam restore failed or native readback contradicts write".to_string(),
                                )
                            }
                            apollo_engine::engine::effect_ledger::ReconcileDisposition::NoOp => {
                                // No new physical undo receipt for the arm.
                                deferred_effects += 1;
                                (
                                    ActuatorDecisionOutcome::NoOp,
                                    "jetsam already at verified preimage; no physical mutation".to_string(),
                                )
                            }
                        };
                        decision_events.push(markov_member_effect_event(
                            member.pid,
                            &member.name,
                            MarkovMemberEffect::Jetsam,
                            cycle,
                            outcome,
                            detail,
                        ));
                    }
                    None => {
                        // No saved prior value means no authorized kernel
                        // restoration. Keep the ledger obligation for guarded
                        // reconciliation; an unknown is not a physical NoOp.
                        deferred_effects += 1;
                        decision_events.push(markov_member_effect_event(
                            member.pid,
                            &member.name,
                            MarkovMemberEffect::Jetsam,
                            cycle,
                            ActuatorDecisionOutcome::Blocked,
                            "prior jetsam priority unavailable",
                        ));
                    }
                }
            } else {
                decision_events.push(markov_member_effect_event(
                    member.pid,
                    &member.name,
                    MarkovMemberEffect::Jetsam,
                    cycle,
                    ActuatorDecisionOutcome::NoOp,
                    "effect ownership no longer held",
                ));
            }
        }
        if member.tier_applied || member.task_qos_applied {
            let mut qos = state.mach_qos.lock_recover();
            if member.tier_applied {
                let effect = apollo_engine::engine::effect_ledger::AppliedEffect::MachTier {
                    pid: member.pid,
                };
                const OWNER: &str = "markov coalition pre-warm: Foreground tier";
                if apollo_engine::engine::effect_ledger::is_global_owner_for_birth(
                    &effect,
                    OWNER,
                    (member.start_sec, member.start_usec),
                ) {
                    let (outcome, disposition) =
                        qos.restore_tier_audited_if(member.pid, SchedulingTier::Normal, || {
                            ProcessIdentity::verify(
                                member.pid,
                                None,
                                member.start_sec,
                                member.start_usec,
                            )
                        });
                    let native = (disposition == QoSAuditDisposition::Applied
                        || (disposition == QoSAuditDisposition::NoOp && outcome.success))
                        .then(|| {
                            apollo_engine::engine::mach_qos::MachQoSManager::native_tier_is_normal_for_birth(
                                member.pid,
                                (member.start_sec, member.start_usec),
                            )
                        })
                        .flatten();
                    let (event_outcome, detail) = match (disposition, native) {
                        (QoSAuditDisposition::Applied, Some(true)) => {
                            // Do not erase an independently required
                            // EffectLedger undo: no application-exact witness.
                            reverted_effects += 1;
                            reverted = true;
                            (
                                ActuatorDecisionOutcome::Reverted,
                                "Mach tier restored to native verified Normal".to_string(),
                            )
                        }
                        (QoSAuditDisposition::NoOp, Some(true)) => (
                            ActuatorDecisionOutcome::NoOp,
                            "Mach tier independently read back as Normal".to_string(),
                        ),
                        (QoSAuditDisposition::Applied | QoSAuditDisposition::NoOp, Some(false)) => {
                            deferred_effects += 1;
                            (
                                ActuatorDecisionOutcome::Failed,
                                "Mach tier XNU readback contradicts restore".to_string(),
                            )
                        }
                        (QoSAuditDisposition::Applied | QoSAuditDisposition::NoOp, None) => {
                            deferred_effects += 1;
                            (
                                ActuatorDecisionOutcome::Blocked,
                                "Mach tier XNU readback or stable birth unavailable".to_string(),
                            )
                        }
                        _ => {
                            deferred_effects += 1;
                            mach_tier_receipt(
                                &outcome,
                                disposition,
                                "Mach tier restored to Normal",
                                "Mach tier already Normal",
                                "Mach tier restore failed",
                            )
                        }
                    };
                    decision_events.push(markov_member_effect_event(
                        member.pid,
                        &member.name,
                        MarkovMemberEffect::MachTier,
                        cycle,
                        event_outcome,
                        detail,
                    ));
                } else {
                    decision_events.push(markov_member_effect_event(
                        member.pid,
                        &member.name,
                        MarkovMemberEffect::MachTier,
                        cycle,
                        ActuatorDecisionOutcome::NoOp,
                        "effect ownership no longer held",
                    ));
                }
            }
            if member.task_qos_applied {
                let effect = apollo_engine::engine::effect_ledger::AppliedEffect::TaskQoS {
                    pid: member.pid,
                };
                const OWNER: &str = "markov coalition pre-warm: interactive task QoS";
                if apollo_engine::engine::effect_ledger::is_global_owner_for_birth(
                    &effect,
                    OWNER,
                    (member.start_sec, member.start_usec),
                ) {
                    let outcome = qos.set_latency_and_throughput_for_birth(
                        member.pid,
                        LatencyTier::Default,
                        ThroughputTier::Default,
                        (member.start_sec, member.start_usec),
                    );
                    let native = outcome.success.then(|| {
                        apollo_engine::engine::mach_qos::MachQoSManager::native_task_qos_is_default_for_birth(
                            member.pid,
                            (member.start_sec, member.start_usec),
                        )
                    }).flatten();
                    let (event_outcome, detail) = match (outcome.mutated, native) {
                        (true, Some(true)) => (
                            ActuatorDecisionOutcome::Reverted,
                            "task QoS independently read back as Default".to_string(),
                        ),
                        (false, Some(true)) if outcome.success => (
                            ActuatorDecisionOutcome::NoOp,
                            "task QoS already native Default".to_string(),
                        ),
                        (_, Some(false)) => (
                            ActuatorDecisionOutcome::Failed,
                            "task QoS XNU readback contradicts restore".to_string(),
                        ),
                        (_, None) if outcome.success => (
                            ActuatorDecisionOutcome::Blocked,
                            "task QoS readback or PID birth unavailable".to_string(),
                        ),
                        _ => task_qos_receipt(
                            &outcome,
                            ActuatorDecisionOutcome::Reverted,
                            "task QoS restored to defaults",
                            "task QoS already default",
                            "task QoS restore failed",
                        ),
                    };
                    if event_outcome == ActuatorDecisionOutcome::Reverted {
                        reverted_effects += 1;
                        reverted = true;
                    } else if event_outcome != ActuatorDecisionOutcome::NoOp {
                        deferred_effects += 1;
                    }
                    // A positive readback alone is not an exact physical
                    // application token; keep the ledger backstop, even on
                    // success, rather than forget by PID and justification.
                    decision_events.push(markov_member_effect_event(
                        member.pid,
                        &member.name,
                        MarkovMemberEffect::TaskQos,
                        cycle,
                        event_outcome,
                        detail,
                    ));
                } else {
                    decision_events.push(markov_member_effect_event(
                        member.pid,
                        &member.name,
                        MarkovMemberEffect::TaskQos,
                        cycle,
                        ActuatorDecisionOutcome::NoOp,
                        "effect ownership no longer held",
                    ));
                }
            }
        }
    }
    let mut metrics = state.metrics.lock_recover();
    metrics.metrics.markov_prewarm_active = false;
    metrics.metrics.markov_prewarm_members = 0;
    metrics.metrics.markov_prewarm_reverts += u64::from(reverted);
    metrics.metrics.reverts_applied += reverted_effects;
    drop(metrics);
    if let Some(mut metadata) = exploration {
        if deferred_effects > 0 {
            metadata.cancelled = Some(
                apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::ReleaseFailed,
            );
        }
        let exploration_outcome = if deferred_effects > 0 {
            ActuatorDecisionOutcome::Failed
        } else if reverted_effects > 0 {
            ActuatorDecisionOutcome::Reverted
        } else {
            ActuatorDecisionOutcome::Expired
        };
        let exploration_detail = if exploration_outcome == ActuatorDecisionOutcome::Failed {
            "bounded cache-only exploration release failed"
        } else {
            "bounded cache-only exploration released"
        };
        decision_events.push(
            markov_event(
                exploration_target,
                cycle,
                exploration_outcome,
                exploration_detail,
            )
            .with_exploration(metadata),
        );
    }
    tracing::debug!(
        member_count,
        cache_bytes,
        calibration_probe,
        reverted,
        deferred_effects,
        "markov: released coalition lease"
    );
    MarkovReleaseReport {
        reverted_effects,
        deferred_effects,
        decision_events,
    }
}

pub fn release_markov_prewarm_recorded(
    lease: MarkovPrewarmLease,
    state: &SharedState,
    cycle_count: u64,
    reflex_broker: &mut ReflexBroker,
) -> MarkovReleaseReport {
    let report = release_markov_prewarm(lease, state, cycle_count);
    reflex_broker.record_outcomes_for_prefix(&report.decision_events, "markov_prewarm:");
    report
}

/// Anti-ratchet (2026-06-10): the only jetsam priorities we can restore.
/// An unreadable prior (-1) must also block the initial speculative set;
/// otherwise the lease cannot reverse the mutation.
fn prewarm_jetsam_restore(prior_jetsam: i32) -> Option<i32> {
    (prior_jetsam >= 0).then_some(prior_jetsam)
}

fn prewarm_jetsam_apply_allowed(available: bool, prior_jetsam: i32) -> bool {
    available && prewarm_jetsam_restore(prior_jetsam).is_some()
}

/// A current-PID ownership probe alone is insufficient across process reuse:
/// it can return false for B while A's checkpoint-restored physical undo
/// still occupies the same numeric PID and effect-kind slot.
fn markov_native_slot_available(
    effect: &apollo_engine::engine::effect_ledger::AppliedEffect,
    birth: (u64, u64),
    live_owned: bool,
    admit: impl FnOnce(&[apollo_engine::engine::effect_ledger::AppliedEffect], (u64, u64)) -> bool,
) -> bool {
    !live_owned && admit(std::slice::from_ref(effect), birth)
}

/// Fight-hunt fix (2026-06-10): speculative cache warming is allowed only
/// below this pressure — above it, the purge paths are evicting the same
/// cache the warmer would fill (self-fight, thrash amplification).
fn cache_warm_allowed_at(pressure: f64) -> bool {
    pressure < 0.60
}

fn detail_or(outcome: &QoSOutcome, fallback: &str) -> String {
    outcome
        .error
        .clone()
        .filter(|error| !error.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

fn mach_tier_receipt(
    outcome: &QoSOutcome,
    disposition: QoSAuditDisposition,
    applied_detail: &str,
    noop_detail: &str,
    failed_detail: &str,
) -> (ActuatorDecisionOutcome, String) {
    match disposition {
        QoSAuditDisposition::Applied => (
            ActuatorDecisionOutcome::Applied,
            detail_or(outcome, applied_detail),
        ),
        QoSAuditDisposition::NoOp => (
            ActuatorDecisionOutcome::NoOp,
            detail_or(outcome, noop_detail),
        ),
        QoSAuditDisposition::Blocked => (
            ActuatorDecisionOutcome::Blocked,
            "protected process".to_string(),
        ),
        QoSAuditDisposition::Failed => (
            ActuatorDecisionOutcome::Failed,
            detail_or(outcome, failed_detail),
        ),
    }
}

fn task_qos_receipt(
    outcome: &QoSOutcome,
    mutated_outcome: ActuatorDecisionOutcome,
    mutated_detail: &str,
    noop_detail: &str,
    failed_detail: &str,
) -> (ActuatorDecisionOutcome, String) {
    if outcome.mutated {
        (mutated_outcome, detail_or(outcome, mutated_detail))
    } else if outcome
        .error
        .as_deref()
        .is_some_and(|error| error.contains("protected"))
    {
        (
            ActuatorDecisionOutcome::Blocked,
            "protected process".to_string(),
        )
    } else if outcome.success {
        (
            ActuatorDecisionOutcome::NoOp,
            detail_or(outcome, noop_detail),
        )
    } else {
        (
            ActuatorDecisionOutcome::Failed,
            detail_or(outcome, failed_detail),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass21_markov_prewrite_recycled_pid_preserves_old_native_undo() {
        use apollo_engine::engine::effect_ledger::{AppliedEffect, EffectLedger};
        use std::time::Duration;

        let pid = 8_019_473;
        let old = (45_001, 13);
        let recycled = (45_002, 13);
        let kinds = [
            AppliedEffect::JetsamPriority { pid, prior: 8 },
            AppliedEffect::MachTier { pid },
            AppliedEffect::TaskQoS { pid },
        ];
        for effect in kinds {
            let mut ledger = EffectLedger::new();
            ledger.record(
                effect,
                Duration::from_secs(60),
                old,
                "markov coalition pre-warm: Foreground tier",
            );
            let (replayed, stats) = EffectLedger::restore(ledger.persisted());
            assert_eq!(stats.restored, 1);
            assert!(
                !markov_native_slot_available(&effect, recycled, false, |slots, birth| {
                    replayed.actuator_slots_admit_birth(slots, birth)
                }),
                "a live-ownership probe on recycled B must not erase A's pending physical undo"
            );
            assert!(
                markov_native_slot_available(&effect, old, false, |slots, birth| {
                    replayed.actuator_slots_admit_birth(slots, birth)
                }),
                "legitimate exact birth may retain its physical slot"
            );
            assert!(replayed.has_recorded_effect_slot(&effect));
            assert_eq!(replayed.len(), 1);
            let free = EffectLedger::new();
            assert!(markov_native_slot_available(
                &effect,
                recycled,
                false,
                |slots, birth| { free.actuator_slots_admit_birth(slots, birth) }
            ));
            assert!(!markov_native_slot_available(
                &effect,
                old,
                true,
                |slots, birth| { replayed.actuator_slots_admit_birth(slots, birth) }
            ));
        }
    }

    #[test]
    fn admitted_markov_control_gets_its_own_preaction_window_and_real_issuer() {
        let pending = PendingMarkovPrewarm {
            predicted_pid: 42,
            predicted_app: "Terminal".into(),
            source_app: "Finder".into(),
            calibration_context: PrewarmContext::new("idle", 0, 0.15, false),
            lease_secs: 12.0,
            nomination_cycle: 5,
            canary_issuer: None,
            canary_stratum_hash: Some(77),
            calibration_probe: true,
            predicted_identity: ProcessIdentity {
                pid: 42,
                start_sec: 30,
                start_usec: 1,
                name: "Terminal".into(),
            },
            allow_kernel_acceleration: false,
            temporal_cache_only: false,
            probability: 0.8,
            forecasts: Vec::new(),
        };
        let mut canary = MicroCanary::new(111);
        canary.declare_intent(
            apollo_engine::engine::micro_canary::ExperimentIntent::standing().unwrap(),
        );
        // A safety veto never draws an arm or even calls the measurement lane.
        assert!(
            serve_admitted_markov_canary(&mut canary, &pending, false, 5, |_| {
                panic!("vetoed nominations may not open a window")
            })
            .is_none()
        );
        assert_eq!(canary.metrics().eligible_seen, 0);
        canary.arm_burst(3, 5);
        // If the prospective window cannot be opened, no control withholding
        // is honoured and no fabricated terminal arm can be measured.
        assert!(serve_admitted_markov_canary(&mut canary, &pending, true, 5, |_| false).is_none());
        assert_eq!(canary.metrics().control_honoured, 0);
        assert_eq!(canary.open_len(), 0);
        let mut windows = Vec::new();
        let (first, first_control) =
            serve_admitted_markov_canary(&mut canary, &pending, true, 6, |request| {
                windows.push(request);
                true
            })
            .expect("authorized served arm");
        assert!(first.structurally_valid());
        assert_eq!(first.issued_cycle, 6);
        assert_eq!(first.stratum_hash, 77);
        assert_eq!(windows.len(), 1);
        assert_eq!(
            windows[0].served_ledger_id,
            first.correlation.ledger_correlation_id()
        );
        assert_eq!(canary.metrics().control_honoured, u64::from(first_control));
        // The complement is a distinct admitted opportunity, never a second
        // window reused from the same system interval.
        let (second, second_control) =
            serve_admitted_markov_canary(&mut canary, &pending, true, 7, |request| {
                windows.push(request);
                true
            })
            .expect("complement served at its own opportunity");
        assert_ne!(first.correlation, second.correlation);
        assert_eq!(second.experiment_id, first.experiment_id);
        assert_ne!(first_control, second_control);
        assert_eq!(windows.len(), 2);
        assert_eq!(canary.metrics().control_honoured, 1);
    }

    #[test]
    fn markov_canary_does_not_relabel_kernel_or_temporal_preparation() {
        let mut canary = MicroCanary::new(111);
        canary.declare_intent(
            apollo_engine::engine::micro_canary::ExperimentIntent::standing().unwrap(),
        );
        let mut pending = PendingMarkovPrewarm {
            predicted_pid: 42,
            predicted_app: "Terminal".into(),
            source_app: "Finder".into(),
            calibration_context: PrewarmContext::new("idle", 0, 0.15, false),
            lease_secs: 12.0,
            nomination_cycle: 5,
            canary_issuer: None,
            canary_stratum_hash: Some(77),
            calibration_probe: true,
            predicted_identity: ProcessIdentity {
                pid: 42,
                start_sec: 30,
                start_usec: 1,
                name: "Terminal".into(),
            },
            allow_kernel_acceleration: true,
            temporal_cache_only: false,
            probability: 0.8,
            forecasts: Vec::new(),
        };
        assert!(
            serve_admitted_markov_canary(&mut canary, &pending, true, 5, |_| {
                panic!("kernel acceleration is not cache-only")
            })
            .is_none()
        );
        pending.allow_kernel_acceleration = false;
        pending.temporal_cache_only = true;
        assert!(
            serve_admitted_markov_canary(&mut canary, &pending, true, 5, |_| {
                panic!("temporal preparation is a different action")
            })
            .is_none()
        );
        pending.temporal_cache_only = false;
        pending.calibration_probe = false;
        assert!(
            serve_admitted_markov_canary(&mut canary, &pending, true, 5, |_| {
                panic!("unqualified nomination")
            })
            .is_none()
        );
        assert_eq!(canary.metrics().eligible_seen, 0);
    }

    #[test]
    fn markov_terminal_receipt_carries_exact_preissued_arm_only_at_matching_cycle() {
        use apollo_engine::engine::decision_ledger::DecisionLedger;
        use apollo_engine::engine::exploration_pair::ExperimentId;
        use apollo_engine::engine::exploration_scheduler::ProbeCorrelation;

        let issued = CanaryArmIssue {
            experiment_id: ExperimentId::new(123, 1).unwrap(),
            correlation: ProbeCorrelation(101),
            treatment: true,
            family: ActuatorFamily::MarkovPrewarm,
            action_key: "markov_prewarm:predicted_app".into(),
            stratum_hash: 99,
            policy_version: 1,
            issued_cycle: 10,
            horizon_cycles: 120,
            opened_cycle: 10,
            expires_cycle: 250,
        };
        let make_event = |cycle| {
            annotate_prewarm_event(
                markov_event(
                    "Terminal",
                    cycle,
                    ActuatorDecisionOutcome::Applied,
                    "local prewarm",
                ),
                None,
                &[],
                Some(&issued),
            )
        };
        let mut events = CycleDecisionEvents::default();
        events.push(make_event(10));
        let episode = DecisionLedger::new()
            .ingest_cycle_events(&mut events)
            .remove(0);
        assert_eq!(episode.envelope.canary_issuer.as_ref(), Some(&issued));
        assert_eq!(
            episode.envelope.ledger_correlation,
            Some(issued.correlation.ledger_correlation_id())
        );
        assert_ne!(episode.id.0, issued.correlation.ledger_correlation_id());
        assert!(
            make_event(11).proposal.canary_issuer.is_none(),
            "deferred cycles cannot impersonate the original issuance"
        );
    }

    #[test]
    fn mach_tier_failure_is_failed_and_a_block_is_not_a_noop() {
        let failed = QoSOutcome {
            pid: 7,
            tier: SchedulingTier::Foreground,
            success: false,
            mutated: false,
            error: Some("task_for_pid failed: kern_return=5".into()),
        };
        let (outcome, detail) = mach_tier_receipt(
            &failed,
            QoSAuditDisposition::Failed,
            "Mach tier applied",
            "Mach tier already set",
            "Mach tier apply failed",
        );
        assert_eq!(outcome, ActuatorDecisionOutcome::Failed);
        assert!(detail.contains("failed"));

        let blocked = QoSOutcome {
            pid: 7,
            tier: SchedulingTier::Foreground,
            success: false,
            mutated: false,
            error: Some("protected process".into()),
        };
        let (outcome, detail) = mach_tier_receipt(
            &blocked,
            QoSAuditDisposition::Blocked,
            "Mach tier applied",
            "Mach tier already set",
            "Mach tier apply failed",
        );
        assert_eq!(outcome, ActuatorDecisionOutcome::Blocked);
        assert_eq!(detail, "protected process");

        let (outcome, detail) = task_qos_receipt(
            &blocked,
            ActuatorDecisionOutcome::Applied,
            "task QoS applied",
            "task QoS already set",
            "task QoS apply failed",
        );
        assert_eq!(outcome, ActuatorDecisionOutcome::Blocked);
        assert_eq!(detail, "protected process");

        let (outcome, detail) = task_qos_receipt(
            &failed,
            ActuatorDecisionOutcome::Reverted,
            "task QoS restored to defaults",
            "task QoS already default",
            "task QoS restore failed",
        );
        assert_eq!(outcome, ActuatorDecisionOutcome::Failed);
        assert!(detail.contains("failed"));
    }

    #[test]
    fn rejected_prewarm_keeps_the_decision_that_refused_it() {
        use apollo_engine::engine::cognitive_contract::{
            BoundedProbability, BoundedSupportSet, CognitiveIdentity, ProposalId,
        };
        use apollo_engine::engine::rsi::GenerationId;
        use apollo_engine::engine::world_state::WorldIdentity;

        let pending = PendingMarkovPrewarm {
            predicted_pid: 42,
            predicted_app: "Terminal".to_string(),
            source_app: "Finder".to_string(),
            calibration_context: PrewarmContext::new("idle", 0, 0.20, false),
            lease_secs: 12.0,
            nomination_cycle: 4,
            canary_issuer: None,
            canary_stratum_hash: None,
            calibration_probe: false,
            predicted_identity: ProcessIdentity {
                pid: 42,
                start_sec: 10,
                start_usec: 1,
                name: "Terminal".to_string(),
            },
            allow_kernel_acceleration: false,
            temporal_cache_only: false,
            probability: 0.80,
            forecasts: vec![PredictionRecord {
                source: "world-model".to_string(),
                expected_utility: -0.25,
                uncertainty: 0.20,
                horizon_cycles: 120,
                positive_probability: None,
                binary_target: None,
            }],
        };
        let world = WorldIdentity {
            daemon_epoch: 1,
            revision: 2,
            workload_id: 3,
            capability_revision: 4,
            thermal_revision: 5,
            process_revision: 6,
            session_revision: 7,
            kill_switch: false,
            sleeping: false,
        };
        let identity = CognitiveIdentity::try_new(world, GenerationId(1)).unwrap();
        let intent = UnifiedIntent::Prewarm(PrewarmIntent {
            application_class: "Terminal".to_string(),
            target: Some(
                CognitiveProcessTarget::try_new(42, "Terminal".to_string(), 10, 1).unwrap(),
            ),
            ttl_cycles: 12,
        });
        let mut context = CognitiveDecisionContext::try_new_scored_with_proposal(
            identity,
            intent,
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Prediction,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 12,
            },
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.80).unwrap(),
            Some(ProposalId::new(identity, 7)),
        )
        .unwrap();

        let mut blocked = block_if_prewarm_not_admitted(&pending, Some(&context), 31)
            .expect("an unadmitted prewarm is a terminal block");
        assert_eq!(blocked.admitted, 0);
        assert_eq!(
            blocked.block,
            Some(apollo_engine::engine::cognitive_model::AdmissionBlockClass::Authority)
        );
        let event = &blocked.events.events_mut()[0];
        assert_eq!(event.outcome, ActuatorDecisionOutcome::Blocked);
        let stored = event
            .proposal
            .cognitive_context
            .as_ref()
            .expect("the refusal names the decision");
        assert_eq!(stored.proposal_id(), Some(ProposalId::new(identity, 7)));
        assert_eq!(event.proposal.predictions.len(), 1);
        assert!((event.proposal.predictions[0].expected_utility - (-0.25)).abs() < 1e-9);
        assert_ne!(event.outcome, ActuatorDecisionOutcome::Pending);

        assert!(block_if_prewarm_not_admitted(&pending, None, 31).is_some());
        for rejected in ["expired", "policy-block", "invalid-precondition"] {
            context.stamp_materialization(9, rejected);
            assert!(block_if_prewarm_not_admitted(&pending, Some(&context), 31).is_some());
        }

        context.stamp_materialization(9, "materialized");
        assert!(block_if_prewarm_not_admitted(&pending, Some(&context), 31).is_none());
        let mut foreign_context = context.clone();
        foreign_context.identity.world.session_revision += 1;
        assert!(block_if_prewarm_not_admitted(&pending, Some(&foreign_context), 31).is_some());
        let UnifiedIntent::Prewarm(ref mut intent) = context.intent else {
            unreachable!()
        };
        intent.target.as_mut().unwrap().start_usec += 1;
        assert!(block_if_prewarm_not_admitted(&pending, Some(&context), 31).is_some());
    }

    #[test]
    fn markov_timing_separates_remaining_eta_from_stale_age() {
        assert_eq!(normalize_markov_timing(12.5), (12.5, 0.0));
        assert_eq!(normalize_markov_timing(-333.0), (0.0, 333.0));
        assert_eq!(normalize_markov_timing(f64::NAN), (0.0, 0.0));
    }

    #[test]
    fn survival_evidence_is_bounded_numeric_output_without_repredicting() {
        let evidence =
            MarkovSurvivalEvidence::from_prediction_window(true, 0.84, 0.73, true, true, false);
        assert!(evidence.available);
        assert_eq!(evidence.probability_q, 8_400);
        assert_eq!(evidence.confidence_within_30s_q, 7_300);
        assert!(evidence.timing_window_open);
        assert!(evidence.admission_allowed);
        assert!(!evidence.acceleration_allowed);

        let absent = MarkovSurvivalEvidence::from_prediction_window(
            false,
            f64::NAN,
            f64::INFINITY,
            true,
            true,
            true,
        );
        assert_eq!(absent, MarkovSurvivalEvidence::default());
    }
    use apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome;

    fn lease(expires_at: Instant, activated: bool) -> MarkovPrewarmLease {
        MarkovPrewarmLease {
            source_app: "Finder".to_string(),
            predicted_app: "Terminal".to_string(),
            acquired_at: Instant::now(),
            members: vec![PrewarmedMember {
                pid: 42,
                name: "Terminal Helper".to_string(),
                start_sec: 100,
                start_usec: 7,
                prior_jetsam: 2,
                jetsam_applied: true,
                tier_applied: true,
                task_qos_applied: true,
            }],
            cache_bytes: 4096,
            expires_at,
            activated,
            activated_at: activated.then(Instant::now),
            settle_recorded: false,
            calibration_probe: false,
            calibration_context: PrewarmContext::new("idle", 0, 0.20, false),
            exploration: None,
        }
    }

    #[test]
    fn execution_rechecks_pressure_freshness_media_continuity_and_budget() {
        use apollo_engine::engine::cognitive_model::AdmissionBlockClass as Block;
        let mut m = apollo_engine::engine::types::RuntimeMetrics {
            memory_pressure_sample_fresh: true,
            memory_pressure: 0.25,
            continuity_speculation_allowed: true,
            apollo_overhead_policy_speculation_allowed: true,
            ..Default::default()
        };
        assert_eq!(prewarm_execution_gate(&m), None);
        m.memory_pressure_sample_fresh = false;
        assert_eq!(prewarm_execution_gate(&m).unwrap().0, Block::Stale);
        m.memory_pressure_sample_fresh = true;
        m.memory_pressure = 0.60;
        assert_eq!(prewarm_execution_gate(&m).unwrap().0, Block::Pressure);
        m.memory_pressure = 0.20;
        m.continuity_speculation_allowed = false;
        assert_eq!(prewarm_execution_gate(&m).unwrap().0, Block::Continuity);
        m.continuity_speculation_allowed = true;
        m.apollo_overhead_policy_speculation_allowed = false;
        assert_eq!(prewarm_execution_gate(&m).unwrap().0, Block::Budget);
        m.apollo_overhead_policy_speculation_allowed = true;
        m.user_call_in_progress = true;
        assert_eq!(prewarm_execution_gate(&m).unwrap().0, Block::Interaction);
        m.user_call_in_progress = false;
        m.user_audio_active = true;
        assert_eq!(prewarm_execution_gate(&m).unwrap().0, Block::Interaction);
        m.user_audio_active = false;
        m.app_launching = true;
        assert_eq!(prewarm_execution_gate(&m).unwrap().0, Block::Interaction);
    }

    #[test]
    fn applied_preparation_creates_a_bounded_lease_and_preserves_source() {
        let now = Instant::now();
        let make_pending = |ttl| PendingMarkovPrewarm {
            predicted_pid: 42,
            predicted_app: "Terminal".into(),
            source_app: "Finder".into(),
            predicted_identity: ProcessIdentity {
                pid: 42,
                start_sec: 30,
                start_usec: 1,
                name: "Terminal".into(),
            },
            allow_kernel_acceleration: false,
            temporal_cache_only: true,
            probability: 0.8,
            calibration_context: PrewarmContext::new("idle", 0, 0.15, false),
            lease_secs: ttl,
            nomination_cycle: 9,
            canary_issuer: None,
            canary_stratum_hash: None,
            calibration_probe: false,
            forecasts: Vec::new(),
        };
        let pending = make_pending(12.0);
        assert!(make_prewarm_lease(&pending, Vec::new(), 0, now).is_none());
        let lease = make_prewarm_lease(&pending, Vec::new(), 4096, now).unwrap();
        assert_eq!(lease.source_app, "Finder");
        assert_eq!(lease.predicted_app, "Terminal");
        assert_eq!(lease.cache_bytes, 4096);
        assert!(lease.members.is_empty());
        assert_eq!(
            lease.expires_at.duration_since(now),
            Duration::from_secs(12)
        );
        assert_eq!(
            lease_resolution(&lease, Some("Finder"), now),
            LeaseResolution::Pending
        );
        assert_eq!(
            lease_resolution(&lease, Some("Other"), now),
            LeaseResolution::Miss
        );
        assert_eq!(
            lease_resolution(&lease, Some("Terminal"), now),
            LeaseResolution::Hit
        );
        assert_eq!(
            lease_resolution(&lease, Some("Finder"), now + Duration::from_secs(12)),
            LeaseResolution::Miss
        );
        assert!(make_prewarm_lease(&make_pending(f64::NAN), Vec::new(), 1, now).is_none());
        assert!(make_prewarm_lease(&make_pending(21.0), Vec::new(), 1, now).is_none());
    }

    #[test]
    fn cache_warm_gated_above_060() {
        assert!(cache_warm_allowed_at(0.45));
        assert!(cache_warm_allowed_at(0.59));
        assert!(!cache_warm_allowed_at(0.60));
        assert!(!cache_warm_allowed_at(0.75));
    }

    #[test]
    fn markov_member_effect_receipts_keep_pid_and_effect_identity() {
        let jetsam = markov_member_effect_event(
            42,
            "Editor Helper",
            MarkovMemberEffect::Jetsam,
            5,
            ActuatorDecisionOutcome::Applied,
            "foreground band applied",
        );
        let qos = markov_member_effect_event(
            43,
            "Editor GPU",
            MarkovMemberEffect::TaskQos,
            5,
            ActuatorDecisionOutcome::Failed,
            "task QoS failed",
        );

        assert_eq!(jetsam.proposal.action_key, "markov_prewarm:jetsam");
        assert_eq!(jetsam.proposal.target, "Editor Helper:pid:42");
        assert_eq!(qos.proposal.action_key, "markov_prewarm:task_qos");
        assert_eq!(qos.proposal.target, "Editor GPU:pid:43");
        assert_eq!(qos.outcome, ActuatorDecisionOutcome::Failed);
    }

    #[test]
    fn markov_member_rollback_requires_the_original_process_identity() {
        let member = PrewarmedMember {
            pid: 42,
            name: "Terminal Helper".to_string(),
            start_sec: 100,
            start_usec: 7,
            prior_jetsam: 2,
            jetsam_applied: true,
            tier_applied: true,
            task_qos_applied: true,
        };
        let same = ProcessIdentity {
            pid: 42,
            name: "Terminal Helper".to_string(),
            start_sec: 100,
            start_usec: 7,
        };
        let recycled = ProcessIdentity {
            start_sec: 101,
            ..same.clone()
        };

        assert!(markov_member_matches_identity(&member, &same));
        assert!(!markov_member_matches_identity(&member, &recycled));
    }

    #[test]
    fn markov_event_carries_prediction_and_cycle() {
        let event = markov_event(
            "Terminal",
            31,
            ActuatorDecisionOutcome::Applied,
            "coalition lease acquired",
        );

        assert_eq!(event.proposal.action_key, "markov_prewarm:predicted_app");
        assert_eq!(event.proposal.target, "Terminal");
        assert_eq!(event.proposal.proposed_cycle, 31);
    }

    #[test]
    fn markov_reflex_intent_carries_process_identity_and_bounded_ttl() {
        let identity = ProcessIdentity {
            pid: 42,
            start_sec: 100,
            start_usec: 7,
            name: "Editor".to_string(),
        };
        let intent = markov_reflex_intent(&identity, 31, 20.0, ContextualActionBias::default())
            .expect("valid Markov intent");

        assert_eq!(intent.action, ReflexActionKind::MarkovPrewarm);
        assert_eq!(intent.trigger, ReflexTrigger::Prediction);
        assert_eq!(intent.primary_source, ReflexSource::Markov);
        assert_eq!(intent.cycle, 31);
        assert_eq!(intent.ttl_ms, 12_000);
        assert_eq!(intent.target.expect("target").start_sec, 100);
    }

    #[test]
    fn temporal_reflex_safety_inherits_environment_blockers() {
        let identity = ProcessIdentity {
            pid: 42,
            start_sec: 100,
            start_usec: 7,
            name: "Editor".to_string(),
        };
        let mut gates = ExplorationGates::healthy();
        gates.kill_switch = true;
        gates.thermal_nominal = false;
        gates.effect_owner_conflict = true;

        let safety = temporal_reflex_safety(&gates, &identity, true, true);

        assert!(safety.kill_switch);
        assert!(safety.thermal_force_ecores);
        assert!(safety.existing_conflict);
        assert!(safety.identity_present);
        assert!(safety.identity_recheck_ok);
    }

    #[test]
    fn quarantine_blocker_is_vetoed_while_other_markov_gates_are_blocked() {
        assert_eq!(
            markov_blocker_outcome("quarantine"),
            ActuatorDecisionOutcome::Vetoed
        );
        assert_eq!(
            markov_blocker_outcome("resource-gate"),
            ActuatorDecisionOutcome::Blocked
        );
    }

    #[test]
    fn prewarm_restore_sentinel_semantics() {
        // Unreadable prior → refuse the initial jetsam write, not only rollback.
        assert_eq!(prewarm_jetsam_restore(-1), None);
        // Captured priors restore verbatim, including IDLE (0).
        assert_eq!(prewarm_jetsam_restore(0), Some(0));
        assert_eq!(prewarm_jetsam_restore(2), Some(2));
        assert_eq!(prewarm_jetsam_restore(9), Some(9));
        assert!(!prewarm_jetsam_apply_allowed(true, -1));
        assert!(!prewarm_jetsam_apply_allowed(false, 2));
        assert!(prewarm_jetsam_apply_allowed(true, 2));
    }

    #[test]
    fn unknown_member_identity_keeps_rollback_ownership_and_kernel_prewarm_fails_closed() {
        let member = PrewarmedMember {
            pid: 42,
            name: "Editor".into(),
            start_sec: 120,
            start_usec: 35,
            prior_jetsam: 2,
            jetsam_applied: true,
            tier_applied: true,
            task_qos_applied: true,
        };
        assert!(!confirmed_prewarm_pid_reuse(&member, None));
        let current = ProcessIdentity {
            pid: 42,
            name: String::new(),
            start_sec: 120,
            start_usec: 35,
        };
        assert!(!confirmed_prewarm_pid_reuse(&member, Some(&current)));
        let recycled = ProcessIdentity {
            start_usec: 36,
            ..current
        };
        assert!(confirmed_prewarm_pid_reuse(&member, Some(&recycled)));
        assert!(
            !markov_kernel_mutation_admitted(true),
            "no speculative kernel prewarm without a crash-safe ownership journal"
        );
    }

    #[test]
    fn prewarm_window_is_confident_imminent_and_pressure_safe() {
        assert!(prewarm_window_open(0.70, 8.0, true, 0.50));
        assert!(prewarm_window_open(0.50, -2.0, true, 0.50));
        assert!(!prewarm_window_open(0.49, 2.0, true, 0.50));
        assert!(!prewarm_window_open(0.90, 13.0, true, 0.50));
        assert!(!prewarm_window_open(0.90, 2.0, false, 0.50));
    }

    #[test]
    fn resource_gate_reports_pressure_continuity_and_overhead_independently() {
        assert_eq!(
            MarkovResourceGateStatus::evaluate(false, true, true).blocker(),
            MarkovResourceGateBlocker::Pressure
        );
        assert_eq!(
            MarkovResourceGateStatus::evaluate(true, false, true).blocker(),
            MarkovResourceGateBlocker::Continuity
        );
        assert_eq!(
            MarkovResourceGateStatus::evaluate(true, true, false).blocker(),
            MarkovResourceGateBlocker::Overhead
        );
        assert_eq!(
            MarkovResourceGateStatus::evaluate(true, true, true).blocker(),
            MarkovResourceGateBlocker::Ready
        );
    }

    #[test]
    fn resource_gate_uses_safety_first_precedence() {
        assert_eq!(
            MarkovResourceGateStatus::evaluate(false, false, false).blocker(),
            MarkovResourceGateBlocker::Pressure
        );
        assert_eq!(
            MarkovResourceGateStatus::evaluate(true, false, false).blocker(),
            MarkovResourceGateBlocker::Continuity
        );
    }

    #[test]
    fn prewarm_blocker_reports_the_first_real_gate() {
        assert_eq!(
            prewarm_blocker(
                0.90,
                2.0,
                "resource-pressure",
                0.50,
                PrewarmAdmission::Ready
            ),
            "resource-pressure"
        );
        assert_eq!(
            prewarm_blocker(0.90, 2.0, "continuity", 0.50, PrewarmAdmission::Ready),
            "continuity"
        );
        assert_eq!(
            prewarm_blocker(0.90, 2.0, "resource-unknown", 0.50, PrewarmAdmission::Ready),
            "resource-unknown"
        );
        assert_eq!(
            prewarm_blocker(0.49, 2.0, "ready", 0.50, PrewarmAdmission::Ready),
            "confidence"
        );
        assert_eq!(
            prewarm_blocker(0.90, 20.0, "ready", 0.50, PrewarmAdmission::Ready),
            "timing"
        );
        assert_eq!(
            prewarm_blocker(0.90, 2.0, "ready", 0.50, PrewarmAdmission::Quarantined),
            "quarantine"
        );
        assert_eq!(
            prewarm_blocker(0.90, 2.0, "ready", 0.50, PrewarmAdmission::Probe),
            "ready"
        );
    }

    #[test]
    fn a_stale_pressure_sample_is_not_labeled_as_measured_pressure() {
        let stale = MarkovResourceGateStatus::evaluate_observed(false, true, true, true);
        assert_eq!(stale.blocker(), MarkovResourceGateBlocker::PressureStale);
        assert_eq!(stale.blocker().as_str(), "resource-unknown");
        assert!(!stale.allowed());
        let hot = MarkovResourceGateStatus::evaluate_observed(true, false, true, true);
        assert_eq!(hot.blocker().as_str(), "resource-pressure");
        let healthy = MarkovResourceGateStatus::evaluate_observed(true, true, true, true);
        assert!(healthy.allowed());
        assert!(cache_warm_allowed_at(0.27));
        assert!(!cache_warm_allowed_at(0.60));
    }

    #[test]
    fn scheduler_rejection_blocks_only_markov_probe_not_ready_policy() {
        assert_eq!(
            markov_exploration_admission(PrewarmAdmission::Probe, false),
            (false, false)
        );
        assert_eq!(
            markov_exploration_admission(PrewarmAdmission::Probe, true),
            (true, false)
        );
        assert_eq!(
            markov_exploration_admission(PrewarmAdmission::Ready, false),
            (true, true)
        );
        assert_eq!(
            markov_exploration_admission(PrewarmAdmission::Quarantined, true),
            (false, false)
        );
    }

    #[test]
    fn contextual_prewarm_bias_stays_inside_the_specialist_window() {
        let positive = ContextualActionBias {
            score: 1.0,
            model_observations: 20,
            ..ContextualActionBias::default()
        };
        let negative = ContextualActionBias {
            score: -1.0,
            model_observations: 20,
            authoritative: true,
            ..ContextualActionBias::default()
        };
        assert_eq!(contextual_prewarm_probability_floor(positive), 0.50);
        assert_eq!(contextual_prewarm_probability_floor(negative), 0.54);
        assert_eq!(
            contextual_prewarm_probability_floor(ContextualActionBias::default()),
            0.50
        );
        assert!(!prewarm_window_open(0.49, 2.0, true, 0.50));
        assert!(!prewarm_window_open(0.53, 2.0, true, 0.54));
        assert!(!prewarm_window_open(0.90, 2.0, false, 0.50));
        assert_eq!(contextual_prewarm_lease_secs(10.0, positive), 11.5);
        assert_eq!(contextual_prewarm_lease_secs(10.0, negative), 8.5);
    }

    #[test]
    fn passive_prediction_window_does_not_depend_on_actuator_headroom() {
        assert!(prediction_window_open(0.70, 8.0));
        assert!(prediction_window_open(0.50, -2.0));
        assert!(!prediction_window_open(0.49, 2.0));
        assert!(!prediction_window_open(0.90, 13.0));
    }

    #[test]
    fn a_miss_says_which_kind_of_wrong_it_was() {
        // `markov_shadow_misses` collapses two opposite facts. Production shows
        // 10 misses against 1 hit, and the aggregate cannot say whether the
        // model is wrong or merely early: the first is a modelling problem, the
        // second is a windowing one, and they call for different fixes.
        let now = Instant::now();
        let lease = MarkovShadowLease {
            source_app: "Finder".to_string(),
            predicted_app: "Terminal".to_string(),
            expires_at: now + Duration::from_secs(10),
            calibration_context: PrewarmContext::new("coding", 12, 0.30, false),
            opened_at: now,
            blocker_at_open: "ready",
        };

        // The user went somewhere else entirely: the model was wrong.
        assert_eq!(
            shadow_miss_reason(&lease, Some("Brave Browser"), now),
            ShadowMissReason::WrongApp
        );

        // The user never left: the prediction may still come true, just not in
        // time to have been worth acting on.
        let expired = now + Duration::from_secs(11);
        assert_eq!(
            shadow_miss_reason(&lease, Some("Finder"), expired),
            ShadowMissReason::Timeout
        );

        // And the classification never contradicts the resolution it explains.
        assert_eq!(
            shadow_lease_resolution(&lease, Some("Brave Browser"), now),
            LeaseResolution::Miss
        );
        assert_eq!(
            shadow_lease_resolution(&lease, Some("Finder"), expired),
            LeaseResolution::Miss
        );
    }

    #[test]
    fn a_timeout_is_not_evidence_that_the_prediction_was_right() {
        // The correction this test exists for: `miss_timeout` used to be read
        // as "correct but out of window". It proves only that no transition
        // happened inside the horizon. Whether the prediction was right needs a
        // later sighting of the target, and that is `late_hit` — a different
        // observation from a different moment.
        let now = Instant::now();
        let lease = MarkovShadowLease {
            source_app: "Finder".to_string(),
            predicted_app: "Terminal".to_string(),
            expires_at: now + Duration::from_secs(10),
            calibration_context: PrewarmContext::new("coding", 12, 0.30, false),
            opened_at: now,
            blocker_at_open: "ready",
        };
        let expired = now + Duration::from_secs(11);

        // Still on the source app when the window closed: a timeout.
        assert_eq!(
            shadow_miss_reason(&lease, Some("Finder"), expired),
            ShadowMissReason::Timeout
        );
        // Gone somewhere else: the model was wrong. These must never collapse.
        assert_eq!(
            shadow_miss_reason(&lease, Some("Brave Browser"), now),
            ShadowMissReason::WrongApp
        );
        assert_ne!(
            shadow_miss_reason(&lease, Some("Finder"), expired),
            shadow_miss_reason(&lease, Some("Brave Browser"), now),
            "a timeout and a wrong app are opposite findings"
        );
    }

    /// A timeout must not touch the destination calibration.
    ///
    /// `record_prewarm_outcome_with_context` takes a bare `hit: bool`, so the
    /// call site fed a timeout as `hit = false` — identical to the user having
    /// switched to a different app. The prewarm quarantine reads that
    /// calibration, which is how a quiet hour could extend a quarantine over an
    /// action that never ran.
    #[test]
    fn only_an_observed_transition_is_destination_evidence() {
        assert_eq!(
            destination_evidence(PassiveForecastOutcome::Hit),
            Some(true)
        );
        assert_eq!(
            destination_evidence(PassiveForecastOutcome::WrongTarget),
            Some(false)
        );
        assert_eq!(
            destination_evidence(PassiveForecastOutcome::Censored),
            None,
            "a horizon that expired observed nothing about the destination"
        );
    }

    /// The late-arrival pass must run on every cycle, not only when another
    /// prediction resolves alongside it.
    ///
    /// A correct `resolve_shadow_tombstones` called from inside the
    /// `Hit | Miss` arm is worth nothing: that arm needs an active lease
    /// closing on the same cycle, so a late arrival would only ever be
    /// recognised when a second, unrelated prediction happened to finish at the
    /// same moment. The function passing its own tests says nothing about
    /// where it is called from, which is why this checks the call site.
    #[test]
    fn late_arrivals_are_resolved_outside_the_lease_arm() {
        let src = include_str!("daemon_markov_tick.rs");
        let call = src
            .find("resolve_shadow_tombstones(&mut markov_shadow.tombstones")
            .expect("production must resolve tombstones");
        let lease_arm = src
            .find(
                "shadow_resolution,
        LeaseResolution::Hit | LeaseResolution::Miss",
            )
            .expect("the lease arm still exists");
        assert!(
            call < lease_arm,
            "tombstone resolution must precede the lease arm, or it inherits \
             its precondition"
        );
        // Assembled at runtime: a literal here would be found inside this very
        // test, since `include_str!` reads the whole file.
        let raw_push = format!("{}{}", "markov_shadow.tombstones", ".push(");
        assert!(
            !src.contains(&raw_push),
            "tombstones must go through push_shadow_tombstone so the list stays \
             bounded to MAX_SHADOW_TOMBSTONES"
        );
    }

    #[test]
    fn passive_timeout_is_censored_without_becoming_a_wrong_target() {
        let now = Instant::now();
        let lease = MarkovShadowLease {
            source_app: "Finder".to_string(),
            predicted_app: "Terminal".to_string(),
            expires_at: now + Duration::from_secs(10),
            calibration_context: PrewarmContext::new("coding", 12, 0.30, false),
            opened_at: now,
            blocker_at_open: "ready",
        };

        assert_eq!(
            passive_forecast_outcome(&lease, Some("Finder"), now + Duration::from_secs(11)),
            Some(PassiveForecastOutcome::Censored)
        );
        assert_eq!(
            passive_forecast_outcome(&lease, Some("Brave Browser"), now + Duration::from_secs(1)),
            Some(PassiveForecastOutcome::WrongTarget)
        );
    }

    #[test]
    fn tombstones_resolve_each_cycle_without_an_active_shadow_lease() {
        let now = Instant::now();
        let mut tombstones = vec![ShadowTombstone {
            source_app: "Finder".to_string(),
            predicted_app: "Terminal".to_string(),
            opened_at: now,
            expires_at: now + Duration::from_secs(10),
            grace_until: now + Duration::from_secs(70),
            blocker_at_open: "ready",
        }];

        let resolution = resolve_shadow_tombstones(
            &mut tombstones,
            Some("Terminal"),
            now + Duration::from_secs(15),
        );
        assert_eq!(resolution.late_hits, 1);
        assert_eq!(resolution.grace_expired, 0);
        assert!(tombstones.is_empty());
    }

    #[test]
    fn shadow_tombstones_are_bounded_to_the_late_arrival_capacity() {
        let now = Instant::now();
        let mut tombstones = Vec::new();
        for index in 0..=MAX_SHADOW_TOMBSTONES {
            push_shadow_tombstone(
                &mut tombstones,
                ShadowTombstone {
                    source_app: format!("Source-{index}"),
                    predicted_app: format!("Target-{index}"),
                    opened_at: now,
                    expires_at: now + Duration::from_secs(10),
                    grace_until: now + SHADOW_LATE_HIT_GRACE,
                    blocker_at_open: "ready",
                },
            );
        }

        assert_eq!(tombstones.len(), MAX_SHADOW_TOMBSTONES);
        assert_eq!(
            tombstones.first().expect("oldest retained").source_app,
            "Source-1"
        );
    }

    /// The predicate has to gate the real offer, not just its own test.
    ///
    /// It was written in d76d822 with four passing tests and no production
    /// caller — the exact shape this branch exists to correct. The offer site
    /// is the only place it can mean anything: past it the arm is already
    /// assigned and the label is already chosen.
    #[test]
    fn the_cache_only_predicate_gates_the_real_offer() {
        let src = include_str!("daemon_markov_tick.rs");
        let guard = src
            .find("cache_only_micro_canary_eligible(admission, allow_kernel_acceleration)")
            .expect("the offer must consult the predicate with the live values");
        let offer = src.find("offer_with_stratum(").expect("the offer exists");
        assert!(
            guard < offer,
            "the predicate must be evaluated before the arm is assigned"
        );
    }

    #[test]
    fn micro_canary_requires_a_real_cache_only_probe() {
        assert!(cache_only_micro_canary_eligible(
            PrewarmAdmission::Probe,
            false
        ));
        assert!(!cache_only_micro_canary_eligible(
            PrewarmAdmission::Ready,
            true
        ));
        assert!(!cache_only_micro_canary_eligible(
            PrewarmAdmission::Quarantined,
            false
        ));
    }

    #[test]
    fn a_tombstone_recognises_the_target_only_inside_its_grace_window() {
        let now = Instant::now();
        let tomb = ShadowTombstone {
            source_app: "Finder".to_string(),
            predicted_app: "Terminal".to_string(),
            opened_at: now,
            expires_at: now + Duration::from_secs(10),
            grace_until: now + Duration::from_secs(70),
            blocker_at_open: "ready",
        };
        // The target appearing during grace is the late hit.
        assert!(app_names_match("Terminal", &tomb.predicted_app));
        // A different app is not.
        assert!(!app_names_match("Brave Browser", &tomb.predicted_app));
        // And the grace window is bounded, so an unrelated visit hours later
        // cannot be mistaken for the prediction coming true.
        let way_later = now + Duration::from_secs(3_600);
        assert!(way_later >= tomb.grace_until);
        assert_eq!(SHADOW_LATE_HIT_GRACE, Duration::from_secs(60));
    }

    #[test]
    fn the_blocker_can_differ_between_opening_and_resolution() {
        // Production moved from `timing` to `resource-gate` inside one
        // observation window, which is why the causal classification cannot
        // rely on the gate captured at opening alone.
        let opened_under = prewarm_blocker(0.70, 40.0, "ready", 0.50, PrewarmAdmission::Probe);
        let resolved_under = prewarm_blocker(
            0.70,
            8.0,
            "resource-pressure",
            0.50,
            PrewarmAdmission::Probe,
        );
        assert_eq!(opened_under, "timing");
        assert_eq!(resolved_under, "resource-pressure");
        assert_ne!(
            opened_under, resolved_under,
            "the gate standing at resolution is its own fact"
        );
    }

    #[test]
    fn the_causal_classification_reads_the_resolution_gate() {
        // `blocker_at_resolution` is derived from the resource health standing
        // when the prediction resolved, not from what was captured at opening.
        // Both are recorded; only one decides whether a hit was actionable.
        let healthy = MarkovResourceGateStatus::evaluate_observed(true, true, true, true);
        assert_eq!(healthy.blocker().as_str(), "ready");

        let pressured = MarkovResourceGateStatus::evaluate_observed(true, false, true, true);
        assert_eq!(
            pressured.blocker().as_str(),
            "resource-pressure",
            "a hit that resolved under resource pressure was not actionable, \
             whatever the gate said when the prediction was made"
        );
        assert!(is_measured_resource_blocker(pressured.blocker().as_str()));
        assert!(!is_measured_resource_blocker(
            MarkovResourceGateStatus::evaluate(true, false, true)
                .blocker()
                .as_str()
        ));
    }

    #[test]
    fn a_shadow_lease_carries_its_own_lead_time_and_blocker() {
        // Without `opened_at` a shadow arm has no lead time at all, so a
        // correct-but-late prediction reads exactly like a wrong one.
        let now = Instant::now();
        let lease = MarkovShadowLease {
            source_app: "Finder".to_string(),
            predicted_app: "Terminal".to_string(),
            expires_at: now + Duration::from_secs(10),
            calibration_context: PrewarmContext::new("coding", 12, 0.30, false),
            opened_at: now,
            blocker_at_open: "resource-gate",
        };
        let resolved = now + Duration::from_millis(2_500);
        assert_eq!(
            resolved.duration_since(lease.opened_at).as_millis(),
            2_500,
            "lead time is measurable on the shadow side too"
        );
        assert_eq!(
            lease.blocker_at_open, "resource-gate",
            "and the gate that would have stopped a real pre-warm is remembered"
        );
    }

    #[test]
    fn shadow_prediction_scores_transition_or_deadline_without_actuation() {
        let now = Instant::now();
        let lease = MarkovShadowLease {
            source_app: "Finder".to_string(),
            predicted_app: "Terminal".to_string(),
            expires_at: now + Duration::from_secs(10),
            calibration_context: PrewarmContext::new("coding", 12, 0.30, false),
            opened_at: Instant::now(),
            blocker_at_open: "ready",
        };
        assert_eq!(
            shadow_lease_resolution(&lease, Some("Finder"), now),
            LeaseResolution::Pending
        );
        assert_eq!(
            shadow_lease_resolution(&lease, Some("terminal"), now),
            LeaseResolution::Hit
        );
        assert_eq!(
            shadow_lease_resolution(&lease, Some("Safari"), now),
            LeaseResolution::Miss
        );
        assert_eq!(
            shadow_lease_resolution(&lease, Some("Finder"), lease.expires_at),
            LeaseResolution::Miss
        );
    }

    #[test]
    fn family_roots_get_non_invasive_warming_only() {
        assert_eq!(prewarm_target_modes(42, 7, false, true), (true, false));
        assert_eq!(prewarm_target_modes(42, 7, false, false), (true, true));
        assert_eq!(prewarm_target_modes(7, 7, false, false), (false, false));
        assert_eq!(prewarm_target_modes(42, 7, true, false), (false, false));
    }

    #[test]
    fn coalition_member_selection_is_root_first_hot_and_bounded() {
        let candidates = vec![
            (10, "root".to_string(), 1.0),
            (11, "cold".to_string(), 0.1),
            (12, "hottest".to_string(), 90.0),
            (13, "hot".to_string(), 50.0),
            (14, "warm".to_string(), 30.0),
            (15, "mild".to_string(), 10.0),
            (16, "cool".to_string(), 5.0),
            (17, "colder".to_string(), 0.5),
        ];
        let ranked = rank_and_cap_candidates(candidates, 10);
        assert_eq!(ranked.len(), MAX_PREWARM_MEMBERS);
        assert_eq!(ranked[0].0, 10);
        assert_eq!(ranked[1].0, 12);
        assert_eq!(ranked[2].0, 13);
        assert!(!ranked.iter().any(|member| member.0 == 11));
    }

    #[test]
    fn settle_is_recorded_once_after_hit_when_fluidity_recovers() {
        let now = Instant::now();
        let mut l = lease(now + Duration::from_secs(10), true);
        l.activated_at = Some(now - Duration::from_millis(250));
        assert!(!maybe_record_settle(&mut l, false, false, false, now));
        assert!(!maybe_record_settle(&mut l, true, true, false, now));
        assert!(!maybe_record_settle(&mut l, true, false, true, now));
        assert!(maybe_record_settle(&mut l, true, false, false, now));
        assert!(!maybe_record_settle(&mut l, true, false, false, now));
    }

    #[test]
    fn pending_prediction_is_not_a_false_miss_next_cycle() {
        let now = Instant::now();
        let l = lease(now + Duration::from_secs(10), false);
        assert_eq!(
            lease_resolution(&l, Some("Finder"), now + Duration::from_secs(2)),
            LeaseResolution::Pending
        );
    }

    #[test]
    fn lease_hits_on_target_then_completes_when_target_loses_focus() {
        let now = Instant::now();
        let mut l = lease(now + Duration::from_secs(10), false);
        assert_eq!(
            lease_resolution(&l, Some("terminal"), now),
            LeaseResolution::Hit
        );
        l.activated = true;
        assert_eq!(
            lease_resolution(&l, Some("Terminal"), now),
            LeaseResolution::Pending
        );
        assert_eq!(
            lease_resolution(&l, Some("Finder"), now),
            LeaseResolution::Completed
        );
    }

    #[test]
    fn hit_lease_expires_even_while_target_stays_foreground() {
        let now = Instant::now();
        let l = lease(now, true);
        assert_eq!(
            lease_resolution(&l, Some("Terminal"), now),
            LeaseResolution::Completed
        );
    }

    #[test]
    fn unresolved_lease_misses_only_after_deadline() {
        let now = Instant::now();
        let l = lease(now, false);
        assert_eq!(
            lease_resolution(&l, Some("Finder"), now),
            LeaseResolution::Miss
        );
    }

    #[test]
    fn wrong_foreground_transition_resolves_miss_immediately() {
        let now = Instant::now();
        let l = lease(now + Duration::from_secs(10), false);
        assert_eq!(
            lease_resolution(&l, Some("Safari"), now),
            LeaseResolution::Miss
        );
    }

    #[test]
    fn app_match_does_not_accept_substring_false_positive() {
        assert!(app_names_match("Xcode", "xcode"));
        assert!(!app_names_match("Xcode", "Code"));
    }
}

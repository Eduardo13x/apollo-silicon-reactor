//! # Daemon Cycle Tail
//!
//! End-of-cycle blocks extracted from the daemon main loop as part of
//! the V1.1.0 Strangler Fig pass (Wave 10) [Fowler 2004].
//!
//! ## Ordering invariant (peer-review 2026-04-18)
//!
//! `Fluidity QoS → Enriched telemetry (incl. UCHS) → Periodic stage →
//! status broadcast`.
//!
//! - Fluidity QoS elevation must land BEFORE telemetry wiring so the
//!   cognitive metrics reflect this cycle's decision to prioritize UI
//!   fluidity (NotebookLM peer review §1).
//! - UCHS fields are merged into the same `state.metrics` lock guard as
//!   enriched telemetry; the two stages share one critical section to
//!   avoid a second round-trip through the mutex (NotebookLM §1, §3).
//! - Periodic stage (% 100 / % 500 / % 7200 gates) runs LAST so GC and
//!   persistence see a consistent `runtime_metrics.json` snapshot.
//!
//! ## Purity
//!
//! All four functions are shallow glue: they mutate through the locks /
//! `&mut` handles they already owned inline. No new allocations, no
//! new I/O, no new ordering.
//!
//! ## Shared-state carry-overs
//!
//! `frozen_state` and `mach_qos` remain **flat** `Arc<Mutex<…>>` fields on
//! `SharedState` — the thermal sentinel holds independent `Arc`s into
//! them. Do not bundle them into a sub-struct (NotebookLM §"Advertencia
//! de Bloqueo").

#![allow(clippy::too_many_arguments)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use apollo_engine::collector::{SystemCollector, SystemSnapshot};
use apollo_engine::engine::build_resource_policy::BuildResourceDecision;
use apollo_engine::engine::build_tracker::BuildPhase;
use apollo_engine::engine::continuity::{
    ActionRisk, AuthorityPurpose, ContinuityGuardian, DirectActionTarget,
};
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, AdviserContribution, CycleDecisionEvents,
    PredictionRecord, MAX_ADVISER_CONTRIBUTIONS,
};
use apollo_engine::engine::exploration_scheduler::{
    ActionClass, CommitEvidence, ExplorationArm, ExplorationCandidate, ExplorationContext,
    ExplorationGates, ExplorationKey, ExplorationMetadata, ExplorationMode, ExplorationScheduler,
    ProbeCorrelation, TimePoint,
};
use apollo_engine::engine::fluidity::FluidityState;
use apollo_engine::engine::io_tiering::{IoPromotionDisposition, IoShaper};
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::lse_counters::CycleStage;
use apollo_engine::engine::mach_qos::{LatencyTier, TaskPolicyLease, ThroughputTier};
use apollo_engine::engine::overflow_guard::OverflowThresholds;
use apollo_engine::engine::pipeline::learning_context::LearningContext;
use apollo_engine::engine::pipeline::periodic_stage::{
    run_periodic, PeriodicContext, PeriodicResult,
};
use apollo_engine::engine::process_classifier::ProcessSnapshot;
use apollo_engine::engine::process_identity::ProcessIdentity;
use apollo_engine::engine::process_tree::ProcessTree;
use apollo_engine::engine::reflex::{
    LatestReasoningWorker, ReasoningIdentity, ReasoningLookup, ReasoningSnapshot, ReflexActionKind,
    ReflexAdvice, ReflexBroker as AdmissionReflexBroker, ReflexDecision, ReflexHealthSample,
    ReflexIntent, ReflexRolloutPhase, ReflexRolloutState, ReflexSafetyContext, ReflexSource,
    ReflexTarget, ReflexTrigger,
};
use apollo_engine::engine::safety::{
    can_boost, hard_protected_contains, is_chromium_family, ProcessInterventionClass,
};
use apollo_engine::engine::swap_predictor::SwapForecast;
use apollo_engine::engine::telemetry_medallion::ActuatorFamily;
use apollo_engine::engine::thermal_bailout::ThermalAction;
use apollo_engine::engine::world_model::{ContextualActionBias, WorldModel};

use crate::cognitive_tick::{CognitiveDecision, CognitiveState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InteractionReason {
    Input,
    WindowOperation,
    BuildStart,
    AppLaunch,
    WebNavigation,
    NetworkActivity,
}

impl InteractionReason {
    fn ttl(self) -> Duration {
        match self {
            Self::Input => Duration::from_millis(1_600),
            Self::WindowOperation => Duration::from_millis(1_200),
            Self::BuildStart => Duration::from_secs(3),
            Self::AppLaunch => Duration::from_secs(5),
            Self::WebNavigation => Duration::from_secs(2),
            Self::NetworkActivity => Duration::from_millis(1_200),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::WindowOperation => "window",
            Self::BuildStart => "build_start",
            Self::AppLaunch => "app_launch",
            Self::WebNavigation => "web_navigation",
            Self::NetworkActivity => "network_activity",
        }
    }

    fn reflex_trigger(self) -> ReflexTrigger {
        match self {
            Self::Input => ReflexTrigger::Input,
            Self::WindowOperation => ReflexTrigger::WindowOperation,
            Self::BuildStart => ReflexTrigger::BuildStart,
            Self::AppLaunch => ReflexTrigger::AppLaunch,
            Self::WebNavigation => ReflexTrigger::WebNavigation,
            Self::NetworkActivity => ReflexTrigger::NetworkActivity,
        }
    }

    fn max_continuous(self) -> Duration {
        if self == Self::WebNavigation {
            Duration::from_secs(15)
        } else {
            MAX_CONTINUOUS_LEASE
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccelerationHintKind {
    WebNavigation,
    NetworkActivity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccelerationHint {
    pub kind: AccelerationHintKind,
    pub target_pid: u32,
    pub ttl_ms: u32,
}

impl AccelerationHint {
    fn reason(self) -> InteractionReason {
        match self.kind {
            AccelerationHintKind::WebNavigation => InteractionReason::WebNavigation,
            AccelerationHintKind::NetworkActivity => InteractionReason::NetworkActivity,
        }
    }

    fn valid_for(self, foreground_pid: Option<u32>) -> bool {
        foreground_pid == Some(self.target_pid) && (100..=5_000).contains(&self.ttl_ms)
    }
}

fn select_acceleration_reason(
    legacy: Option<InteractionReason>,
    hint: Option<AccelerationHint>,
) -> Option<InteractionReason> {
    match legacy {
        Some(
            reason @ (InteractionReason::AppLaunch
            | InteractionReason::WindowOperation
            | InteractionReason::BuildStart),
        ) => Some(reason),
        _ => hint.map(AccelerationHint::reason).or(legacy),
    }
}

const MAX_ACCELERATION_MEMBERS: usize = 4;
const MAX_CONTINUOUS_LEASE: Duration = Duration::from_secs(12);
const LEASE_COOLDOWN: Duration = Duration::from_secs(2);
const LEDGER_GRACE: Duration = Duration::from_secs(5);
const TASK_QOS_OWNER: &str = "acceleration lease: interactive task QoS";
const NICE_OWNER: &str = "acceleration lease: nice fallback";
// A retained task port does NOT survive daemon crash as an exact preimage.
// Keep the TaskQoS/IO lanes withheld until per-flavor fsynced undo+replay
// exists. A new NICE write also needs a consumed durable saga permit; the
// reversible WAL alone does not authorize it. Owned NICE restores remain.
pub(super) const ACCEL_NATIVE_TASK_AND_IO_WAL_READY: bool = false;

fn acceleration_native_veto_reason(
    admitted: bool,
    undo_ready: bool,
    policy: &'static str,
) -> Option<&'static str> {
    if !admitted {
        Some(policy)
    } else if !undo_ready {
        Some("exact native undo WAL unavailable")
    } else {
        None
    }
}

/// A live-PID ownership test is not enough: PID B can reuse A's numeric ID
/// while a checkpoint-restored A undo still owns the exact native slot.
fn acceleration_native_slot_conflict(
    effect: &apollo_engine::engine::effect_ledger::AppliedEffect,
    birth: (u64, u64),
    live_owned: bool,
    admit: impl FnOnce(&[apollo_engine::engine::effect_ledger::AppliedEffect], (u64, u64)) -> bool,
) -> bool {
    live_owned || !admit(std::slice::from_ref(effect), birth)
}
#[cfg(test)]
const LEASE_NICE: i32 = -2;
const REFLEX_REASONING_CADENCE_CYCLES: u64 = 2;
const COMPANION_ATTENTION_MIN_SCORE: f32 = 0.35;

/// Cycle-local support derived from live CompanionGraph anchors. It carries no
/// target PID and cannot create a reflex; the acceleration path must still
/// supply and revalidate its own process identity.
#[derive(Debug, Clone, PartialEq)]
pub struct CompanionAttentionAdvice {
    anchor: String,
    cycle: u64,
    score: f32,
    live_pairs: u16,
}

pub fn companion_attention_advice(
    foreground_anchor: Option<&str>,
    cycle: u64,
    triples: &[(String, String, f32)],
) -> Option<CompanionAttentionAdvice> {
    let anchor = foreground_anchor?.trim();
    if anchor.is_empty() {
        return None;
    }
    let mut score = 0.0f32;
    let mut live_pairs = 0u16;
    for (left, right, candidate_score) in triples {
        if left == right
            || (left != anchor && right != anchor)
            || !candidate_score.is_finite()
            || *candidate_score < COMPANION_ATTENTION_MIN_SCORE
        {
            continue;
        }
        score = score.max(*candidate_score);
        live_pairs = live_pairs.saturating_add(1);
    }
    (live_pairs > 0).then(|| CompanionAttentionAdvice {
        anchor: anchor.to_string(),
        cycle,
        score,
        live_pairs,
    })
}

#[derive(Debug, Clone)]
struct ReflexReasoningPayload {
    world_model: WorldModel,
    workload: String,
    signals: ReflexModelSignals,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReflexModelSignals {
    pub nars_reliability: f64,
    pub mpc_urgency: f64,
    pub mpc_recommendation: usize,
    pub causal_confidence: f64,
    pub markov_confidence: f64,
    /// A bounded, one-cycle Survival advisory can only annotate an existing
    /// acceleration candidate. It is not a confidence signal and cannot
    /// create an admission by itself.
    pub survival_interaction_qos_support: bool,
    pub survival_interactive_io_support: bool,
}

#[derive(Debug, Clone, Default)]
struct ReflexReasoningAdvice {
    interaction_bias: ContextualActionBias,
    io_bias: ContextualActionBias,
    learned_ttl_band: Option<LeaseTtlBand>,
    sources: Vec<ReflexSource>,
    survival_interaction_qos_support: bool,
    survival_interactive_io_support: bool,
}

fn evaluate_reflex_reasoning(payload: ReflexReasoningPayload) -> ReflexReasoningAdvice {
    let mut sources = Vec::with_capacity(4);
    if payload.signals.nars_reliability.is_finite() && payload.signals.nars_reliability >= 0.70 {
        sources.push(ReflexSource::Nars);
    }
    if payload.signals.mpc_urgency.is_finite()
        && payload.signals.mpc_urgency >= 0.50
        && payload.signals.mpc_recommendation != 0
    {
        sources.push(ReflexSource::Mpc);
    }
    if payload.signals.causal_confidence.is_finite() && payload.signals.causal_confidence >= 0.70 {
        sources.push(ReflexSource::Causal);
    }
    if payload.signals.markov_confidence.is_finite() && payload.signals.markov_confidence >= 0.50 {
        sources.push(ReflexSource::Markov);
    }
    let mut learned_ttl_band = learned_lease_ttl_band(&payload.world_model, &payload.workload);
    if payload.signals.mpc_recommendation == 2 && payload.signals.mpc_urgency >= 0.50 {
        learned_ttl_band = Some(LeaseTtlBand::Long);
    }
    ReflexReasoningAdvice {
        interaction_bias: payload
            .world_model
            .contextual_action_bias("interaction_qos:foreground", &payload.workload),
        io_bias: payload
            .world_model
            .contextual_action_bias("io_shaping:interactive_release", &payload.workload),
        learned_ttl_band,
        sources,
        survival_interaction_qos_support: payload.signals.survival_interaction_qos_support,
        survival_interactive_io_support: payload.signals.survival_interactive_io_support,
    }
}

fn reflex_advice_from_bias(
    bias: ContextualActionBias,
    supporting_sources: &[ReflexSource],
) -> ReflexAdvice {
    let observations = bias
        .model_observations
        .saturating_add(bias.episodic_observations);
    let confidence = if observations == 0 {
        0.0
    } else {
        f64::from(observations) / (f64::from(observations) + 10.0)
    };
    let mut sources = Vec::with_capacity(2);
    if bias.is_informative() {
        sources.push(ReflexSource::WorldModel);
    }
    if bias.has_gpu_influence() {
        sources.push(ReflexSource::Gpu);
    }
    sources.extend_from_slice(supporting_sources);
    ReflexAdvice {
        score: bias.score,
        lower_bound: (bias.score - 0.05).clamp(-1.0, 1.0),
        upper_bound: (bias.score + 0.05).clamp(-1.0, 1.0),
        confidence,
        authoritative: bias.authoritative,
        sources,
    }
}

fn reflex_decision_allows_actuation(decision: ReflexDecision, phase: ReflexRolloutPhase) -> bool {
    phase == ReflexRolloutPhase::Shadow || matches!(decision, ReflexDecision::Admit)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AccelerationLaneAdmission {
    task_qos: bool,
    nice: bool,
    io_release: bool,
}

fn decide_acceleration_lanes(
    controller: &mut AccelerationLeaseBroker,
    identity: Option<&ProcessIdentity>,
    reason: InteractionReason,
    cycle: u64,
    ttl_ms: u64,
    safety: ReflexSafetyContext,
    reasoning: &ReflexReasoningAdvice,
) -> AccelerationLaneAdmission {
    let decide = |controller: &mut AccelerationLeaseBroker,
                  action: ReflexActionKind,
                  bias: ContextualActionBias| {
        // Survival is evidence-only support for a candidate that the normal
        // interaction path has already created. It cannot alter bias, TTL,
        // safety, primary source, or a decisive veto.
        let mut supporting_sources = reasoning.sources.clone();
        let survival_support = match action {
            ReflexActionKind::InteractionQos => reasoning.survival_interaction_qos_support,
            ReflexActionKind::InteractiveIoRelease => reasoning.survival_interactive_io_support,
            _ => false,
        };
        if survival_support {
            supporting_sources.push(ReflexSource::Survival);
        }
        let decision = identity
            .and_then(|identity| {
                ReflexIntent::new(
                    action,
                    Some(ReflexTarget {
                        pid: identity.pid,
                        start_sec: identity.start_sec,
                        start_usec: identity.start_usec,
                        name: identity.name.clone(),
                    }),
                    reason.reflex_trigger(),
                    ReflexSource::Deterministic,
                    cycle,
                    ttl_ms,
                )
                .ok()
            })
            .map(|intent| {
                controller.admission.decide(
                    &intent.with_advice(reflex_advice_from_bias(bias, &supporting_sources)),
                    safety,
                )
            })
            .unwrap_or(ReflexDecision::Skipped(
                apollo_engine::engine::reflex::ReflexBlocker::MissingIdentity,
            ));
        reflex_decision_allows_actuation(decision, controller.admission.rollout().phase)
    };

    AccelerationLaneAdmission {
        task_qos: decide(
            controller,
            ReflexActionKind::InteractionQos,
            reasoning.interaction_bias,
        ),
        nice: decide(
            controller,
            ReflexActionKind::Nice,
            reasoning.interaction_bias,
        ),
        io_release: decide(
            controller,
            ReflexActionKind::InteractiveIoRelease,
            reasoning.io_bias,
        ),
    }
}

#[derive(Debug, Default)]
pub struct AccelerationTickOutput {
    pub decision_events: CycleDecisionEvents,
    /// The preaction-reserved window for the arm served this cycle. The
    /// callback already accepted it BEFORE optional lease/withholding.
    pub canary_utility_windows: Option<CanaryWindowRequest>,
    /// Exact Lab QoS owner receipts for this cycle. Empty while receipt gates
    /// stay closed, because no Lab arm is handed to the actuator.
    pub lab_owner_events: CycleDecisionEvents,
}

/// Mirrors the markov path's request. Duplicated deliberately rather than
/// shared: the two ticks are independent modules, and a shared type would
/// couple them for the sake of three fields.
#[derive(Debug, Clone)]
pub struct CanaryWindowRequest {
    pub experiment_id: apollo_engine::engine::exploration_pair::ExperimentId,
    /// Ledger key of the arm that was actually served at this opportunity.
    pub served_ledger_id: u64,
    pub horizon_cycles: u64,
    pub issue: apollo_engine::engine::pair_receipt_journal::CanaryArmIssue,
}

/// Utility window length for both arms of a QoS experiment.
const QOS_CANARY_HORIZON_CYCLES: u64 = 30;
/// Policy version stamped on every QoS micro-canary pair.
const QOS_CANARY_POLICY_VERSION: u32 = 1;

fn capture_acceleration_forecasts(
    events: &CycleDecisionEvents,
    mut forecast_for: impl FnMut(&str) -> Vec<PredictionRecord>,
) -> BTreeMap<String, Vec<PredictionRecord>> {
    let mut forecasts = BTreeMap::new();
    for event in events.as_slice() {
        if event.outcome != ActuatorDecisionOutcome::Applied
            || !event.proposal.predictions.is_empty()
            || forecasts.contains_key(&event.proposal.action_key)
        {
            continue;
        }
        let predictions = forecast_for(&event.proposal.action_key);
        if !predictions.is_empty() {
            forecasts.insert(event.proposal.action_key.clone(), predictions);
        }
    }
    forecasts
}

/// Decline one interaction QoS lease so the lab can observe a control window.
///
/// Returns `None` — and changes nothing — unless every one of these holds:
/// the lab published an open control arm for this exact catalogued action, the
/// exploration scheduler admits a `Control` candidate under the same gates the
/// treatment path uses, and the commit succeeds. The result is a withhold: no
/// syscall, no lease, no kernel state, and one `NoOp` decision event carrying
/// the control metadata the endpoint adapter needs.
fn withhold_interaction_lease_for_control(
    exploration_scheduler: &mut apollo_engine::engine::exploration_scheduler::ExplorationScheduler,
    gates: &apollo_engine::engine::exploration_scheduler::ExplorationGates,
    now: apollo_engine::engine::exploration_scheduler::TimePoint,
    root_pid: u32,
    cycle: u64,
) -> Option<CycleDecisionEvents> {
    use apollo_engine::engine::microexperiment_actions::{parse_action_key, ActionVariant};
    use apollo_engine::engine::microexperiment_endpoints::{
        control_withhold_requested, record_control_withhold,
    };

    let arm = exploration_scheduler.interaction_arm();
    let band = match arm {
        ExplorationArm::InteractionQosShort => ActionVariant::Short,
        ExplorationArm::InteractionQosStandard => ActionVariant::Standard,
        ExplorationArm::InteractionQosLong => ActionVariant::Long,
        _ => return None,
    };
    let action_key = format!("interaction_qos:foreground@{}", band.as_str());
    let action = parse_action_key(&action_key).ok()?;
    if !control_withhold_requested(action) {
        return None;
    }
    let candidate = ExplorationCandidate::new(
        ActuatorFamily::InteractionQos,
        ExplorationMode::Control,
        arm,
        ActionClass::InteractionForeground,
        ExplorationContext::Interactive,
        exploration_scheduler.origin(),
    )
    .ok()?;
    let approval = exploration_scheduler.request(&candidate, gates, now).ok()?;
    let metadata = exploration_scheduler.commit_metadata(
        approval.metadata.correlation,
        now,
        CommitEvidence::OmissionEndpointOpened,
    )?;
    record_control_withhold();
    let mut events = CycleDecisionEvents::default();
    events.push(
        acceleration_event(
            &action_key,
            root_pid,
            cycle,
            ActuatorDecisionOutcome::NoOp,
            "control arm: acceleration lease deliberately withheld",
        )
        .with_exploration(metadata),
    );
    Some(events)
}

fn acceleration_event(
    action_key: &str,
    pid: u32,
    cycle: u64,
    outcome: ActuatorDecisionOutcome,
    detail: impl Into<String>,
) -> ActuatorDecisionEvent {
    ActuatorDecisionEvent::local(
        action_key,
        format!("pid:{pid}"),
        cycle,
        outcome,
        "acceleration-lease",
        detail,
    )
}

fn natural_interaction_lease_event(
    pid: u32,
    band: LeaseTtlBand,
    cycle: u64,
) -> ActuatorDecisionEvent {
    let correlation = ((cycle & 0x7fff_ffff) << 32 | u64::from(pid)).max(1);
    acceleration_event(
        band.action_key(),
        pid,
        cycle,
        ActuatorDecisionOutcome::Applied,
        "natural interaction lease acquired",
    )
    .with_exploration(ExplorationMetadata {
        correlation: ProbeCorrelation(correlation),
        family: ActuatorFamily::InteractionQos,
        key: ExplorationKey {
            family: ActuatorFamily::InteractionQos,
            mode: ExplorationMode::Natural,
            arm: ExplorationArm::NaturalObservation,
            action_class: ActionClass::Natural,
            context: ExplorationContext::Interactive,
        },
        arm: ExplorationArm::NaturalObservation,
        treatment: false,
        committed: true,
        cancelled: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccelerationMemberEffect {
    TaskQos,
    Nice,
    IoPromotion,
}

fn acceleration_member_event(
    pid: u32,
    name: &str,
    effect: AccelerationMemberEffect,
    cycle: u64,
    outcome: ActuatorDecisionOutcome,
    detail: impl Into<String>,
) -> ActuatorDecisionEvent {
    let action_key = match effect {
        AccelerationMemberEffect::TaskQos => "interaction_qos:task_qos",
        AccelerationMemberEffect::Nice => "interaction_qos:nice",
        AccelerationMemberEffect::IoPromotion => "io_shaping:interactive_release",
    };
    ActuatorDecisionEvent::local(
        action_key,
        format!("{name}:pid:{pid}"),
        cycle,
        outcome,
        "acceleration-lease",
        detail,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseTtlBand {
    Short,
    Standard,
    Long,
}

impl LeaseTtlBand {
    const ALL: [Self; 3] = [Self::Short, Self::Standard, Self::Long];

    fn as_str(self) -> &'static str {
        match self {
            Self::Short => "short",
            Self::Standard => "standard",
            Self::Long => "long",
        }
    }

    fn action_key(self) -> &'static str {
        match self {
            Self::Short => "interaction_qos:foreground@short",
            Self::Standard => "interaction_qos:foreground@standard",
            Self::Long => "interaction_qos:foreground@long",
        }
    }

    fn from_bias(bias: ContextualActionBias) -> Self {
        if !bias.score.is_finite() || !bias.is_informative() || bias.score.abs() < 0.25 {
            Self::Standard
        } else if bias.score < 0.0 {
            Self::Short
        } else {
            Self::Long
        }
    }

    #[allow(dead_code)]
    fn ttl(self, reason: InteractionReason) -> Duration {
        self.apply(reason.ttl())
    }

    fn apply(self, base: Duration) -> Duration {
        let factor = match self {
            Self::Short => 0.90,
            Self::Standard => 1.0,
            Self::Long => 1.10,
        };
        base.mul_f64(factor)
    }
}

fn hinted_ttl(
    band: LeaseTtlBand,
    reason: InteractionReason,
    hint: Option<AccelerationHint>,
) -> Duration {
    let base = hint.filter(|hint| hint.reason() == reason).map_or_else(
        || reason.ttl(),
        |hint| Duration::from_millis(u64::from(hint.ttl_ms)),
    );
    band.apply(base)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LeaseTtlDecision {
    band: LeaseTtlBand,
    exploratory: bool,
    companion_influenced: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CompanionAttentionAttachment {
    attached: usize,
    applied: bool,
}

fn companion_attention_matches(
    advice: &CompanionAttentionAdvice,
    target_anchor: &str,
    cycle: u64,
) -> bool {
    advice.cycle == cycle
        && advice.anchor == target_anchor
        && advice.live_pairs > 0
        && advice.score.is_finite()
        && advice.score >= COMPANION_ATTENTION_MIN_SCORE
}

/// CompanionGraph may relax a heuristic short lease to Standard. It cannot
/// overturn a learned Short, select a target, or override an exploratory TTL
/// decision.
fn apply_companion_attention(
    mut decision: LeaseTtlDecision,
    learned_ttl_band: Option<LeaseTtlBand>,
    advice: Option<&CompanionAttentionAdvice>,
    target_anchor: &str,
    cycle: u64,
) -> LeaseTtlDecision {
    let eligible = advice.is_some_and(|advice| {
        companion_attention_matches(advice, target_anchor, cycle)
            && !decision.exploratory
            && decision.band == LeaseTtlBand::Short
            && learned_ttl_band != Some(LeaseTtlBand::Short)
    });
    if eligible {
        decision.band = LeaseTtlBand::Standard;
        decision.companion_influenced = true;
    }
    decision
}

fn attach_companion_attention(
    events: &mut CycleDecisionEvents,
    advice: &CompanionAttentionAdvice,
) -> CompanionAttentionAttachment {
    let contribution = AdviserContribution {
        adviser: "companion-graph".to_string(),
        support: f64::from(advice.score.clamp(0.0, 1.0)),
        uncertainty: 1.0 - f64::from((advice.score * 2.0).clamp(0.0, 1.0)),
    };
    let mut attachment = CompanionAttentionAttachment::default();
    events.for_each_event_mut(|event| {
        let action_key = event.proposal.action_key.as_str();
        if !(action_key.starts_with("interaction_qos:")
            || action_key == "io_shaping:interactive_release")
            || event.proposal.proposed_cycle != advice.cycle
            || event
                .proposal
                .adviser_contributions
                .iter()
                .any(|existing| existing.adviser == contribution.adviser)
            || event.proposal.adviser_contributions.len() >= MAX_ADVISER_CONTRIBUTIONS
        {
            return;
        }
        event
            .proposal
            .adviser_contributions
            .push(contribution.clone());
        attachment.attached += 1;
        attachment.applied |= event.outcome == ActuatorDecisionOutcome::Applied;
    });
    attachment
}

fn learned_lease_ttl_band(world_model: &WorldModel, workload: &str) -> Option<LeaseTtlBand> {
    let mut candidates = Vec::with_capacity(LeaseTtlBand::ALL.len());
    for band in LeaseTtlBand::ALL {
        if let Some(assessment) = world_model.assess_utility(band.action_key(), workload) {
            candidates.push((
                band,
                assessment.lower_bound,
                assessment.upper_bound,
                assessment.quality,
            ));
        }
    }
    select_distinct_ttl_band(candidates)
}

fn select_distinct_ttl_band(
    mut candidates: Vec<(LeaseTtlBand, f64, f64, f64)>,
) -> Option<LeaseTtlBand> {
    if candidates.len() < 2 {
        return None;
    }
    candidates.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| right.3.total_cmp(&left.3))
    });
    let best = candidates[0];
    let runner_up = candidates[1];
    (best.1 > runner_up.2 + 0.002).then_some(best.0)
}

#[allow(dead_code)]
fn contextual_io_release_allowed(bias: ContextualActionBias) -> bool {
    !bias.authoritative || bias.score > -0.50
}

#[allow(dead_code)]
fn contextual_io_outcome(bias: ContextualActionBias) -> Option<ActuatorDecisionOutcome> {
    (bias.is_informative() && !contextual_io_release_allowed(bias))
        .then_some(ActuatorDecisionOutcome::Vetoed)
}

#[allow(dead_code)]
fn lease_renewal_outcome() -> ActuatorDecisionOutcome {
    ActuatorDecisionOutcome::NoOp
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccelerationFamily {
    General,
    Chromium,
}

impl AccelerationFamily {
    fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Chromium => "chromium",
        }
    }

    fn allows_explicit_task_qos(self) -> bool {
        self == Self::General
    }
}

#[derive(Debug, Clone)]
struct AccelerationCandidate {
    pid: u32,
    name: String,
    score: f64,
}

#[derive(Debug)]
struct AccelerationSelection {
    root_pid: u32,
    family: AccelerationFamily,
    members: Vec<AccelerationCandidate>,
}

#[derive(Debug)]
struct LeasedMember {
    pid: u32,
    name: String,
    start_sec: u64,
    start_usec: u64,
    task_qos_mutated: bool,
    policy_lease: Option<TaskPolicyLease>,
    prior_nice: Option<i32>,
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

fn acceleration_target_gates(
    mut gates: ExplorationGates,
    selection: &AccelerationSelection,
    identity: Option<&ProcessIdentity>,
    snapshots: &[ProcessSnapshot],
) -> ExplorationGates {
    gates.identity_present = identity.is_some();
    gates.identity_start_nonzero =
        identity.is_some_and(|identity| identity.start_sec > 0 || identity.start_usec > 0);
    gates.identity_recheck_ok = identity.is_some_and(reverify_member_identity);
    gates.identity_recycled = !gates.identity_recheck_ok;
    let name = snapshots
        .iter()
        .find(|snapshot| snapshot.pid == selection.root_pid)
        .map(|snapshot| snapshot.name.as_str())
        .unwrap_or("");
    let (target_protected, target_apple_owned) =
        apollo_engine::engine::safety::boost_identity_blocks(
            name,
            apollo_engine::engine::apple_owned::is_apple_owned(selection.root_pid),
        );
    gates.target_protected = target_protected || name.is_empty();
    gates.target_apple_owned = target_apple_owned;
    gates
}

#[derive(Debug)]
struct ActiveAccelerationLease {
    root_pid: u32,
    family: AccelerationFamily,
    members: Vec<LeasedMember>,
    acquired_at: Instant,
    expires_at: Instant,
    hard_deadline: Instant,
    reason: InteractionReason,
    ttl_band: LeaseTtlBand,
    ttl_exploratory: bool,
    exploration: Option<ExplorationMetadata>,
    /// The canary treatment arm this lease belongs to, if any.
    ///
    /// The arm's close needs a `Reverted` receipt it can find, and the revert
    /// happens here, later, in a different call than the one that served the
    /// arm. Without carrying the correlation across that gap the revert is
    /// emitted under `interaction_qos:task_qos` with no correlation at all,
    /// the arm only ever sees its `Applied`, and every QoS treatment closes as
    /// `RevertUnobserved`.
    canary_correlation: Option<u64>,
    /// Actual pre-action issuer (not a later correlation lookup). A restore
    /// is a new child DecisionId, never a replacement for its Applied parent.
    canary_issue: Option<apollo_engine::engine::pair_receipt_journal::CanaryArmIssue>,
    canary_parent_decision_id: Option<apollo_engine::engine::decision_ledger::DecisionId>,
    /// Terminal fail-closed scope: a contradicted original Applied cannot be
    /// reinstated by replaying the previously accepted episode next cycle.
    canary_parent_conflicted: bool,
    /// Lab QoS treatment identity. Absent while receipt gates stay closed.
    lab_issue: Option<apollo_engine::engine::lab_pair_proof::LabArmIssue>,
    lab_parent_decision_id: Option<apollo_engine::engine::decision_ledger::DecisionId>,
    lab_parent_conflicted: bool,
}

/// Short-lived, bounded acceleration ownership for the active application
/// family. Input history detects HID idle resets without another IOKit query.
#[derive(Debug)]
pub struct AccelerationLeaseBroker {
    active: Option<ActiveAccelerationLease>,
    last_idle_secs: Option<f64>,
    build_was_active: bool,
    app_launch_was_active: bool,
    window_op_was_active: bool,
    cooldown_until: Option<Instant>,
    admission: AdmissionReflexBroker,
    reasoning: Option<LatestReasoningWorker<ReflexReasoningPayload, ReflexReasoningAdvice>>,
    last_reasoning_submit_cycle: u64,
    last_reasoning_identity: Option<ReasoningIdentity>,
    last_reasoning_workload: String,
}

pub type ReflexBroker = AccelerationLeaseBroker;

impl Default for AccelerationLeaseBroker {
    fn default() -> Self {
        Self::new(true, 500, compiled_reflex_profile())
    }
}

impl AccelerationLeaseBroker {
    /// Bind the physical QoS owner to the actual, already-settled Applied
    /// DecisionId. Neither a PID match nor a correlation can stand in for the
    /// Ledger's typed local receipt. This is called only AFTER the destructive
    /// main-loop ingestion; a lease released before that point has no parent
    /// and cannot present an authenticated experimental restoration.
    pub fn bind_canary_applied_decisions(
        &mut self,
        resolved: &[apollo_engine::engine::decision_ledger::ResolvedDecisionEpisode],
    ) {
        use apollo_engine::engine::decision_ledger::{ExecutionDisposition, ReceiptAttribution};
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let Some(issue) = active.canary_issue.as_ref() else {
            return;
        };
        if active.canary_parent_conflicted {
            return;
        }
        // Examine ALL events claiming the exact original issuer and cycle,
        // including contradictory ones. Ignoring invalid episodes would let
        // a formerly valid parent survive an empirical conflict/replay.
        let candidates = resolved
            .iter()
            .filter(|episode| {
                episode.envelope.canary_issuer.as_ref() == Some(issue)
                    && episode.envelope.proposed_cycle == issue.issued_cycle
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return;
        }
        let matching = candidates.iter().filter(|episode| {
            episode.coherent_terminal_receipt()
                // The Journal and MicroCanary require an original root.
                // The lease owner must apply the SAME rule before binding a
                // purported Applied DecisionId as the future restore parent.
                // Otherwise an imported child can steal the lease's lineage
                // even though both downstream authenticators reject it.
                && episode.envelope.hierarchy.parent.is_none()
                && episode.envelope.canary_issuer.as_ref() == Some(issue)
                && episode.envelope.ledger_correlation
                    == Some(issue.correlation.ledger_correlation_id())
                && episode.envelope.action_key == issue.action_key
                && episode.envelope.target == format!("pid:{}", active.root_pid)
                && episode.envelope.proposed_cycle == issue.issued_cycle
                && episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                    receipt.receipt_id > 0
                        && receipt.disposition == ExecutionDisposition::Applied
                        && receipt.observed_cycle == issue.issued_cycle
                        && receipt.detail == "micro-canary treatment: acceleration attempted"
                        && matches!(receipt.attribution.as_ref(), Some(ReceiptAttribution::Local { source }) if source == "acceleration-lease")
                })
        }).map(|episode| episode.id).collect::<Vec<_>>();
        if matching.len() != candidates.len()
            || matching.len() > 1
            || active
                .canary_parent_decision_id
                .is_some_and(|prior| matching.first().is_some_and(|current| *current != prior))
        {
            active.canary_parent_decision_id = None;
            active.canary_parent_conflicted = true;
            return;
        }
        if active.canary_parent_decision_id.is_none() {
            active.canary_parent_decision_id = matching.first().copied();
        }
    }

    /// Same parent rule as the canary bind, for a Lab-issued QoS treatment.
    pub fn bind_lab_applied_decisions(
        &mut self,
        resolved: &[apollo_engine::engine::decision_ledger::ResolvedDecisionEpisode],
    ) {
        use apollo_engine::engine::decision_ledger::{ExecutionDisposition, ReceiptAttribution};
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let Some(issue) = active.lab_issue.as_ref() else {
            return;
        };
        if active.lab_parent_conflicted {
            return;
        }
        let candidates = resolved
            .iter()
            .filter(|episode| {
                episode.envelope.lab_issuer.as_ref() == Some(issue)
                    && episode.envelope.proposed_cycle == issue.issued_cycle
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return;
        }
        let matching = candidates
            .iter()
            .filter(|episode| {
                episode.coherent_terminal_receipt()
                    && episode.envelope.hierarchy.parent.is_none()
                    && episode.envelope.lab_issuer.as_ref() == Some(issue)
                    && episode.envelope.ledger_correlation
                        == Some(issue.correlation.ledger_correlation_id())
                    && episode.envelope.action_key == issue.action_key
                    && episode.envelope.target == format!("pid:{}", active.root_pid)
                    && episode.envelope.proposed_cycle == issue.issued_cycle
                    && episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                        receipt.receipt_id > 0
                            && receipt.disposition == ExecutionDisposition::Applied
                            && receipt.observed_cycle == issue.issued_cycle
                            && receipt.detail == "lab treatment: acceleration attempted"
                            && matches!(
                                receipt.attribution.as_ref(),
                                Some(ReceiptAttribution::Local { source })
                                    if source == "acceleration-lease"
                            )
                    })
            })
            .map(|episode| episode.id)
            .collect::<Vec<_>>();
        if matching.len() != candidates.len()
            || matching.len() > 1
            || active
                .lab_parent_decision_id
                .is_some_and(|prior| matching.first().is_some_and(|current| *current != prior))
        {
            active.lab_parent_decision_id = None;
            active.lab_parent_conflicted = true;
            return;
        }
        if active.lab_parent_decision_id.is_none() {
            active.lab_parent_decision_id = matching.first().copied();
        }
    }

    pub fn new(enabled: bool, shadow_cycles: u64, build_profile: &str) -> Self {
        let reasoning = LatestReasoningWorker::spawn(
            "apollo-reflex-reasoner",
            evaluate_reflex_reasoning,
        )
        .map_err(|error| {
            tracing::warn!(%error, "reflex reasoner unavailable; deterministic fallback active");
            error
        })
        .ok();
        Self {
            active: None,
            last_idle_secs: None,
            build_was_active: false,
            app_launch_was_active: false,
            window_op_was_active: false,
            cooldown_until: None,
            admission: AdmissionReflexBroker::new(enabled, shadow_cycles, build_profile),
            reasoning,
            last_reasoning_submit_cycle: 0,
            last_reasoning_identity: None,
            last_reasoning_workload: String::new(),
        }
    }

    pub fn restore(
        enabled: bool,
        shadow_cycles: u64,
        build_profile: &str,
        persisted_json: Option<&str>,
    ) -> Self {
        let mut broker = Self::new(enabled, shadow_cycles, build_profile);
        let Some(json) = persisted_json else {
            return broker;
        };
        let restored = AdmissionReflexBroker::restore_json(json, build_profile);
        if restored.rollout().enabled == enabled
            && restored.rollout().shadow_cycles == shadow_cycles.max(500)
        {
            broker.admission = restored;
        }
        broker
    }

    fn current_reasoning_advice(
        &self,
        cycle: u64,
        identity: ReasoningIdentity,
    ) -> ReflexReasoningAdvice {
        self.reasoning
            .as_ref()
            .and_then(|worker| match worker.latest_for(cycle, identity) {
                ReasoningLookup::Fresh(result) => Some(result.payload),
                ReasoningLookup::Pending
                | ReasoningLookup::Stale { .. }
                | ReasoningLookup::IdentityMismatch => None,
            })
            .unwrap_or_default()
    }

    fn refresh_reasoning(
        &mut self,
        cycle: u64,
        identity: ReasoningIdentity,
        world_model: &WorldModel,
        workload: &str,
        active_hint: bool,
        signals: ReflexModelSignals,
    ) {
        if !active_hint {
            return;
        }
        let target_changed = self.last_reasoning_identity != Some(identity)
            || self.last_reasoning_workload != workload;
        if !target_changed
            && cycle.saturating_sub(self.last_reasoning_submit_cycle)
                < REFLEX_REASONING_CADENCE_CYCLES
        {
            return;
        }
        let Some(worker) = self.reasoning.as_ref() else {
            return;
        };
        if worker.submit(ReasoningSnapshot::new(
            cycle,
            identity,
            ReflexReasoningPayload {
                world_model: world_model.clone(),
                workload: workload.to_string(),
                signals,
            },
        )) {
            self.last_reasoning_submit_cycle = cycle;
            self.last_reasoning_identity = Some(identity);
            self.last_reasoning_workload.clear();
            self.last_reasoning_workload.push_str(workload);
        }
    }

    pub fn record_outcomes(&mut self, events: &CycleDecisionEvents) {
        self.record_outcomes_matching(events, |_| true);
    }

    pub fn record_outcomes_for_prefix(&mut self, events: &CycleDecisionEvents, prefix: &str) {
        self.record_outcomes_matching(events, |event| {
            event.proposal.action_key.starts_with(prefix)
        });
    }

    fn record_outcomes_matching(
        &mut self,
        events: &CycleDecisionEvents,
        matches_event: impl Fn(&apollo_engine::engine::decision_ledger::ActuatorDecisionEvent) -> bool,
    ) {
        let mut applied = 0u64;
        let mut failed = 0u64;
        let mut reverted = 0u64;
        let mut no_op = 0u64;
        let mut applied_members = HashSet::new();
        let mut failed_members = HashSet::new();
        let mut unscoped_failures = 0u64;
        let mut reverted_members = HashSet::new();
        for event in events.as_slice() {
            if !matches_event(event) {
                continue;
            }
            let member_pid = event
                .proposal
                .target
                .rsplit(':')
                .next()
                .and_then(|value| value.parse::<u32>().ok());
            match event.outcome {
                ActuatorDecisionOutcome::Applied => {
                    applied = applied.saturating_add(1);
                    if let Some(pid) = member_pid {
                        applied_members.insert(pid);
                    }
                }
                ActuatorDecisionOutcome::Failed => {
                    failed = failed.saturating_add(1);
                    if let Some(pid) = member_pid {
                        failed_members.insert(pid);
                    } else {
                        unscoped_failures = unscoped_failures.saturating_add(1);
                    }
                }
                ActuatorDecisionOutcome::Reverted => {
                    reverted = reverted.saturating_add(1);
                    if let Some(pid) = member_pid {
                        reverted_members.insert(pid);
                    }
                }
                ActuatorDecisionOutcome::NoOp => no_op = no_op.saturating_add(1),
                _ => {}
            }
        }
        self.admission.record_applied(applied);
        self.admission.record_reverted(reverted);
        self.admission
            .record_members_applied(applied_members.len() as u64);
        self.admission
            .record_members_reverted(reverted_members.len() as u64);
        self.admission.record_failed(failed);
        let unrecovered_failures = unscoped_failures.saturating_add(
            failed_members
                .difference(&applied_members)
                .count()
                .min(u64::MAX as usize) as u64,
        );
        self.admission.record_health_failed(unrecovered_failures);
        self.admission.record_noop(no_op);
    }

    pub fn decide_external(
        &mut self,
        intent: &ReflexIntent,
        safety: ReflexSafetyContext,
    ) -> ReflexDecision {
        self.admission.decide(intent, safety)
    }

    /// Same gates as [`Self::decide_external`] on a clone, so a matcher hop
    /// cannot occupy the live duplicate table or starve InteractionQos/Boost.
    pub fn observe_external(
        &self,
        intent: &ReflexIntent,
        safety: ReflexSafetyContext,
    ) -> ReflexDecision {
        let mut snapshot = self.admission.clone();
        snapshot.decide(intent, safety)
    }

    pub fn allows_current_actuation(&self, decision: ReflexDecision) -> bool {
        reflex_decision_allows_actuation(decision, self.admission.rollout().phase)
    }

    pub fn phase(&self) -> ReflexRolloutPhase {
        self.admission.rollout().phase
    }

    fn sync_reflex_metrics(&self, state: &SharedState, current_cycle: u64) {
        let rollout = self.admission.rollout();
        let counters = self.admission.counters();
        let reasoning_age = self
            .reasoning
            .as_ref()
            .and_then(|worker| worker.latest_age_cycles(current_cycle))
            .unwrap_or(0);
        let reasoning = self
            .reasoning
            .as_ref()
            .map(LatestReasoningWorker::stats)
            .unwrap_or_default();
        let mut metrics = state.metrics.lock_recover();
        metrics.metrics.reflex_enabled = rollout.enabled;
        metrics.metrics.reflex_phase = rollout.phase.as_str().to_string();
        metrics.metrics.reflex_blocker = rollout.blocker.clone();
        metrics.metrics.reflex_shadow_cycles = rollout.shadow_cycles;
        metrics.metrics.reflex_valid_cycles = rollout.valid_cycles;
        metrics.metrics.reflex_invalid_samples_total = rollout.invalid_samples;
        metrics.metrics.reflex_baseline_p95_ms = rollout.baseline_p95_ms();
        metrics.metrics.reflex_candidate_p95_ms = rollout.candidate_p95_ms();
        metrics.metrics.reflex_baseline_churn = rollout.baseline_churn();
        metrics.metrics.reflex_candidate_churn = rollout.candidate_churn();
        metrics.metrics.reflex_proposed_total = counters.proposed;
        metrics.metrics.reflex_admitted_total = counters.admitted;
        metrics.metrics.reflex_applied_total = counters.applied;
        metrics.metrics.reflex_shadowed_total = counters.shadowed;
        metrics.metrics.reflex_omitted_total = counters.omitted;
        metrics.metrics.reflex_noop_total = counters.no_op;
        metrics.metrics.reflex_vetoed_total = counters.vetoed;
        metrics.metrics.reflex_reverted_total = counters.reverted;
        metrics.metrics.reflex_failed_total = counters.failed;
        metrics.metrics.reflex_members_applied_total = counters.members_applied;
        metrics.metrics.reflex_members_reverted_total = counters.members_reverted;
        metrics.metrics.reflex_protected_blocked_total = counters.protected_blocked;
        metrics.metrics.reflex_last_decision_latency_us = counters.last_decision_latency_us;
        metrics.metrics.reflex_reasoning_submitted_total = reasoning.submitted;
        metrics.metrics.reflex_reasoning_dropped_total = reasoning.dropped;
        metrics.metrics.reflex_reasoning_completed_total = reasoning.completed;
        metrics.metrics.reflex_reasoning_failed_total = reasoning.failed;
        metrics.metrics.reflex_reasoning_deadline_misses_total = reasoning.deadline_misses;
        metrics.metrics.reflex_reasoning_identity_mismatches_total = reasoning.identity_mismatches;
        metrics.metrics.reflex_reasoning_last_result_age_cycles = reasoning_age;
        metrics.metrics.reflex_reasoning_last_latency_us = reasoning.last_latency_us;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_health(
        &mut self,
        state: &SharedState,
        cycle: u64,
        expected_profile: &str,
        compiled_profile: &str,
        effective_profile: &str,
        paused: bool,
    ) {
        let (p95_cycle_ms, rollback_failures_total) = {
            let metrics = state.metrics.lock_recover();
            (metrics.metrics.p95_cycle_ms, metrics.metrics.reverts_failed)
        };
        let counters = self.admission.counters().clone();
        self.admission.observe_health(ReflexHealthSample {
            cycle,
            p95_cycle_ms,
            applied_total: counters.members_applied,
            reverted_total: counters.members_reverted,
            protected_admissions_total: counters.protected_admitted,
            failures_total: counters.health_failures,
            rollback_failures_total,
            expected_profile: expected_profile.to_string(),
            compiled_profile: compiled_profile.to_string(),
            effective_profile: effective_profile.to_string(),
            paused,
        });
        self.sync_reflex_metrics(state, cycle);
    }

    pub fn rollout_state(&self) -> &ReflexRolloutState {
        self.admission.rollout()
    }

    pub fn protected_admissions_total(&self) -> u64 {
        self.admission.protected_admissions_total()
    }

    fn preview_ttl_band(
        &self,
        contextual_bias: ContextualActionBias,
        learned: Option<LeaseTtlBand>,
        exploration_arm: Option<ExplorationArm>,
    ) -> LeaseTtlDecision {
        let band = match exploration_arm {
            Some(ExplorationArm::InteractionQosShort) => Some(LeaseTtlBand::Short),
            Some(ExplorationArm::InteractionQosStandard) => Some(LeaseTtlBand::Standard),
            Some(ExplorationArm::InteractionQosLong) => Some(LeaseTtlBand::Long),
            _ => None,
        };
        LeaseTtlDecision {
            band: band.unwrap_or_else(|| {
                learned.unwrap_or_else(|| LeaseTtlBand::from_bias(contextual_bias))
            }),
            exploratory: band.is_some(),
            companion_influenced: false,
        }
    }

    fn select_reason(
        &mut self,
        fluidity_state: &FluidityState,
        build_phase: BuildPhase,
        idle_secs: f64,
    ) -> Option<InteractionReason> {
        let input_reset = self
            .last_idle_secs
            .is_some_and(|previous| idle_secs + 0.05 < previous && idle_secs <= 2.5);
        self.last_idle_secs = idle_secs.is_finite().then_some(idle_secs.max(0.0));

        let build_active = build_phase != BuildPhase::Idle;
        let build_started = build_active && !self.build_was_active;
        self.build_was_active = build_active;

        let app_launch_active = fluidity_state.app_launching();
        let app_launch_started = app_launch_active && !self.app_launch_was_active;
        self.app_launch_was_active = app_launch_active;

        let window_op_active = fluidity_state.window_op_active();
        let window_op_started = window_op_active && !self.window_op_was_active;
        self.window_op_was_active = window_op_active;

        if app_launch_started {
            Some(InteractionReason::AppLaunch)
        } else if window_op_started {
            Some(InteractionReason::WindowOperation)
        } else if build_started {
            Some(InteractionReason::BuildStart)
        } else if input_reset {
            Some(InteractionReason::Input)
        } else {
            None
        }
    }
}

fn compiled_reflex_profile() -> &'static str {
    if cfg!(feature = "adaptive-multicore") {
        "adaptive-multicore"
    } else {
        "sequential"
    }
}

fn candidate_precedes(lhs: &AccelerationCandidate, rhs: &AccelerationCandidate) -> bool {
    lhs.score > rhs.score || (lhs.score == rhs.score && lhs.pid < rhs.pid)
}

/// Keep only the highest-utility family members in O(n * K), where K is the
/// fixed lease cap. This avoids sorting a Chromium coalition just to retain
/// its first few members.
fn insert_bounded_candidate_with_limit(
    selected: &mut Vec<AccelerationCandidate>,
    candidate: AccelerationCandidate,
    limit: usize,
) {
    if limit == 0 {
        return;
    }
    if let Some(index) = selected
        .iter()
        .position(|existing| existing.pid == candidate.pid)
    {
        if !candidate_precedes(&candidate, &selected[index]) {
            return;
        }
        selected.remove(index);
    }
    let position = selected
        .iter()
        .position(|existing| candidate_precedes(&candidate, existing))
        .unwrap_or(selected.len());
    if position < limit {
        selected.insert(position, candidate);
        selected.truncate(limit);
    } else if selected.len() < limit {
        selected.push(candidate);
    }
}

fn insert_bounded_candidate(
    selected: &mut Vec<AccelerationCandidate>,
    candidate: AccelerationCandidate,
) {
    insert_bounded_candidate_with_limit(selected, candidate, MAX_ACCELERATION_MEMBERS);
}

fn is_build_member(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ProcessInterventionClass::for_name(name) == ProcessInterventionClass::BuildTool
        || matches!(
            lower.as_str(),
            "cargo" | "clang" | "clang++" | "swiftc" | "xcodebuild" | "ninja" | "make" | "cmake"
        )
}

fn acceleration_member_is_protected(name: &str, apple_owned: bool) -> bool {
    apple_owned
        || hard_protected_contains(name)
        || ProcessInterventionClass::for_name(name) == ProcessInterventionClass::ProtectedSystem
}

fn acceleration_pid_is_apple_owned(pid: u32) -> bool {
    ProcessIdentity::from_pid(pid)
        .is_some_and(|_| apollo_engine::engine::apple_owned::is_apple_owned(pid))
}

fn build_target_score(snapshot: &ProcessSnapshot) -> f64 {
    let lower = snapshot.name.to_ascii_lowercase();
    let coordinator = matches!(
        lower.as_str(),
        "cargo" | "xcodebuild" | "ninja" | "make" | "cmake"
    );
    let cpu = if snapshot.cpu_percent.is_finite() {
        f64::from(snapshot.cpu_percent.max(0.0))
    } else {
        0.0
    };
    (if coordinator { 1_000_000.0 } else { 500_000.0 }) + cpu * 100.0
}

fn select_build_target(snapshots: &[ProcessSnapshot]) -> Option<u32> {
    let mut best: Option<(u32, f64)> = None;
    for snapshot in snapshots {
        if snapshot.is_zombie
            || !is_build_member(&snapshot.name)
            || acceleration_member_is_protected(
                &snapshot.name,
                acceleration_pid_is_apple_owned(snapshot.pid),
            )
            || !can_boost(&snapshot.name)
        {
            continue;
        }
        let score = build_target_score(snapshot);
        if best.is_none_or(|(pid, best_score)| {
            score > best_score || (score == best_score && snapshot.pid < pid)
        }) {
            best = Some((snapshot.pid, score));
        }
    }
    best.map(|(pid, _)| pid)
}

fn read_nice(pid: u32) -> std::io::Result<i32> {
    unsafe {
        *libc::__error() = 0;
        let value = libc::getpriority(libc::PRIO_PROCESS, pid);
        if value == -1 && *libc::__error() != 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(value)
        }
    }
}

fn write_nice(pid: u32, value: i32) -> std::io::Result<()> {
    unsafe {
        *libc::__error() = 0;
        let rc = libc::setpriority(libc::PRIO_PROCESS, pid, value);
        if rc == -1 && *libc::__error() != 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
fn nice_fallback_target(prior: i32) -> Option<i32> {
    (prior >= 0).then_some(LEASE_NICE)
}

fn member_role_bonus(name: &str, reason: InteractionReason) -> f64 {
    let lower = name.to_ascii_lowercase();
    let chromium_role = if lower.contains("gpu") {
        900.0
    } else if lower.contains("renderer") {
        800.0
    } else if lower.contains("helper") {
        300.0
    } else {
        0.0
    };
    let build_role = if matches!(reason, InteractionReason::BuildStart) && is_build_member(name) {
        25_000.0
    } else {
        0.0
    };
    chromium_role + build_role
}

fn select_acceleration_family_with_resources(
    target_pid: u32,
    reason: InteractionReason,
    process_tree: &ProcessTree,
    snapshots: &[ProcessSnapshot],
    build_resources: BuildResourceDecision,
) -> Option<AccelerationSelection> {
    if matches!(reason, InteractionReason::BuildStart) {
        if !build_resources.acceleration.allows_lease() {
            return None;
        }
        let member_limit =
            usize::from(build_resources.max_accelerated_members).min(MAX_ACCELERATION_MEMBERS);
        let mut selected = Vec::with_capacity(member_limit);
        for snapshot in snapshots {
            if snapshot.is_zombie
                || !is_build_member(&snapshot.name)
                || acceleration_member_is_protected(
                    &snapshot.name,
                    acceleration_pid_is_apple_owned(snapshot.pid),
                )
                || !can_boost(&snapshot.name)
            {
                continue;
            }
            insert_bounded_candidate_with_limit(
                &mut selected,
                AccelerationCandidate {
                    pid: snapshot.pid,
                    name: snapshot.name.clone(),
                    score: build_target_score(snapshot),
                },
                member_limit,
            );
        }
        return (!selected.is_empty()).then_some(AccelerationSelection {
            root_pid: target_pid,
            family: AccelerationFamily::General,
            members: selected,
        });
    }

    let root_pid = process_tree
        .resolve_root_pid(target_pid)
        .unwrap_or(target_pid);
    if root_pid <= 1 {
        return None;
    }

    let mut family_pids = process_tree.cascade_pids(target_pid);
    if family_pids.is_empty() {
        family_pids.push(target_pid);
    }
    if !family_pids.contains(&root_pid) {
        family_pids.push(root_pid);
    }

    let by_pid: HashMap<u32, &ProcessSnapshot> = snapshots
        .iter()
        .map(|snapshot| (snapshot.pid, snapshot))
        .collect();
    let root_name = process_tree
        .resolve_app_name(target_pid)
        .or_else(|| by_pid.get(&root_pid).map(|snapshot| snapshot.name.as_str()))?;
    if hard_protected_contains(root_name) {
        return None;
    }
    let family = if is_chromium_family(root_name)
        || family_pids.iter().any(|pid| {
            by_pid
                .get(pid)
                .is_some_and(|snapshot| is_chromium_family(&snapshot.name))
        }) {
        AccelerationFamily::Chromium
    } else {
        AccelerationFamily::General
    };

    let mut selected = Vec::with_capacity(MAX_ACCELERATION_MEMBERS);
    for pid in family_pids {
        let Some(snapshot) = by_pid.get(&pid).copied() else {
            continue;
        };
        if snapshot.is_zombie
            || acceleration_member_is_protected(
                &snapshot.name,
                acceleration_pid_is_apple_owned(snapshot.pid),
            )
        {
            continue;
        }
        // Chromium gets only the existing foreground-tier inheritance. The
        // explicit latency/throughput boost remains forbidden by B.6.
        if family == AccelerationFamily::General && !can_boost(&snapshot.name) {
            continue;
        }

        let cpu = if snapshot.cpu_percent.is_finite() {
            f64::from(snapshot.cpu_percent.max(0.0))
        } else {
            0.0
        };
        let contention = snapshot.cpu_contention.unwrap_or(0.0).clamp(0.0, 1.0);
        let role_bonus = member_role_bonus(&snapshot.name, reason);
        let is_root = pid == root_pid;
        let active_child = cpu >= 0.25
            || contention >= 0.05
            || snapshot.has_gui_window
            || snapshot.wakeups_per_sec >= 5.0
            || (matches!(reason, InteractionReason::AppLaunch) && role_bonus > 0.0);
        if !is_root && !active_child {
            continue;
        }

        let score = if is_root { 1_000_000.0 } else { 0.0 }
            + if snapshot.has_gui_window {
                10_000.0
            } else {
                0.0
            }
            + role_bonus
            + cpu * 100.0
            + contention * 1_000.0
            + f64::from(snapshot.wakeups_per_sec.clamp(0.0, 1_000.0));
        insert_bounded_candidate(
            &mut selected,
            AccelerationCandidate {
                pid,
                name: snapshot.name.clone(),
                score,
            },
        );
    }

    (!selected.is_empty()).then_some(AccelerationSelection {
        root_pid,
        family,
        members: selected,
    })
}

#[cfg(test)]
fn select_acceleration_family(
    target_pid: u32,
    reason: InteractionReason,
    process_tree: &ProcessTree,
    snapshots: &[ProcessSnapshot],
) -> Option<AccelerationSelection> {
    use apollo_engine::engine::build_resource_policy::{
        BuildAccelerationMode, BuildDefenseMode, BuildResourceReason,
    };

    select_acceleration_family_with_resources(
        target_pid,
        reason,
        process_tree,
        snapshots,
        BuildResourceDecision {
            acceleration: BuildAccelerationMode::Open,
            defense: BuildDefenseMode::Normal,
            max_accelerated_members: MAX_ACCELERATION_MEMBERS as u8,
            reason: BuildResourceReason::HealthyHeadroom,
        },
    )
}

fn should_release_for_build_resources(
    active_reason: Option<InteractionReason>,
    active_members: usize,
    build_resources: BuildResourceDecision,
) -> bool {
    active_reason == Some(InteractionReason::BuildStart)
        && (!build_resources.acceleration.allows_lease()
            || active_members > usize::from(build_resources.max_accelerated_members))
}

fn refresh_owned_effects(
    lease: &ActiveAccelerationLease,
    now: Instant,
    cycle: u64,
) -> CycleDecisionEvents {
    let mut decision_events = CycleDecisionEvents::default();
    let ttl = lease
        .expires_at
        .saturating_duration_since(now)
        .saturating_add(LEDGER_GRACE);
    for member in &lease.members {
        if member.task_qos_mutated {
            let refreshed = apollo_engine::engine::effect_ledger::refresh_global_if_justification(
                &apollo_engine::engine::effect_ledger::AppliedEffect::TaskQoS { pid: member.pid },
                ttl,
                (member.start_sec, member.start_usec),
                TASK_QOS_OWNER,
            );
            decision_events.push(acceleration_member_event(
                member.pid,
                &member.name,
                AccelerationMemberEffect::TaskQos,
                cycle,
                ActuatorDecisionOutcome::NoOp,
                if refreshed {
                    "owned task QoS lease refreshed"
                } else {
                    "task QoS ownership no longer held"
                },
            ));
        }
        if let Some(prior) = member.prior_nice {
            let refreshed = apollo_engine::engine::effect_ledger::refresh_global_if_justification(
                &apollo_engine::engine::effect_ledger::AppliedEffect::Nice {
                    pid: member.pid,
                    prior,
                },
                ttl,
                (member.start_sec, member.start_usec),
                NICE_OWNER,
            );
            decision_events.push(acceleration_member_event(
                member.pid,
                &member.name,
                AccelerationMemberEffect::Nice,
                cycle,
                ActuatorDecisionOutcome::NoOp,
                if refreshed {
                    "owned nice lease refreshed"
                } else {
                    "nice ownership no longer held"
                },
            ));
        }
    }
    decision_events
}

fn acquire_acceleration_lease(
    state: &SharedState,
    controller: &mut AccelerationLeaseBroker,
    continuity_guardian: &mut ContinuityGuardian,
    io_shaper: &mut IoShaper,
    selection: AccelerationSelection,
    reason: InteractionReason,
    ttl_decision: LeaseTtlDecision,
    ttl: Duration,
    lane_admission: AccelerationLaneAdmission,
    io_bias: ContextualActionBias,
    now: Instant,
    cycle: u64,
) -> (CycleDecisionEvents, bool) {
    let mut decision_events = CycleDecisionEvents::default();
    let ledger_ttl = ttl.saturating_add(LEDGER_GRACE);
    let mut identity_skips = 0u64;
    let mut capability_skips = 0u64;
    // capability_skips stays the sum for compatibility; these two split it by
    // cause. task_for_pid denial (SIP / hardened runtime) and a task port that
    // accepts the call but does not mutate are different problems.
    let mut task_port_denied = 0u64;
    let mut qos_write_rejected = 0u64;
    let mut qos_write_error: Option<String> = None;
    let mut nice_fallbacks = 0u64;
    let mut nice_failures = 0u64;
    let mut conflict_skips = 0u64;
    let mut identity_recheck_failed = false;
    let mut prepared = Vec::with_capacity(selection.members.len());
    for candidate in selection.members {
        if acceleration_member_is_protected(
            &candidate.name,
            acceleration_pid_is_apple_owned(candidate.pid),
        ) {
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::TaskQos,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "member became protected before acceleration",
            ));
            continue;
        }
        if let Some(identity) = ProcessIdentity::from_pid(candidate.pid) {
            if let Err(blocker) = continuity_guardian.authorize_direct_effect(
                ActionRisk::SoftReversible,
                DirectActionTarget {
                    pid: candidate.pid,
                    start_sec: identity.start_sec,
                    start_usec: identity.start_usec,
                },
                AuthorityPurpose::Normal,
            ) {
                decision_events.push(acceleration_member_event(
                    candidate.pid,
                    &candidate.name,
                    if selection.family.allows_explicit_task_qos() {
                        AccelerationMemberEffect::TaskQos
                    } else {
                        AccelerationMemberEffect::IoPromotion
                    },
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    blocker.as_str(),
                ));
                continue;
            }
            let task_effect =
                apollo_engine::engine::effect_ledger::AppliedEffect::TaskQoS { pid: candidate.pid };
            let nice_effect = apollo_engine::engine::effect_ledger::AppliedEffect::Nice {
                pid: candidate.pid,
                prior: 0,
            };
            let birth = (identity.start_sec, identity.start_usec);
            let task_conflict = selection.family.allows_explicit_task_qos()
                && acceleration_native_slot_conflict(
                    &task_effect,
                    birth,
                    apollo_engine::engine::effect_ledger::is_global_tracked(&task_effect),
                    apollo_engine::engine::effect_ledger::global_actuator_slots_admit_birth,
                );
            let nice_conflict = selection.family.allows_explicit_task_qos()
                && acceleration_native_slot_conflict(
                    &nice_effect,
                    birth,
                    apollo_engine::engine::effect_ledger::is_global_tracked(&nice_effect),
                    apollo_engine::engine::effect_ledger::global_actuator_slots_admit_birth,
                );
            conflict_skips = conflict_skips
                .saturating_add(u64::from(task_conflict))
                .saturating_add(u64::from(nice_conflict));
            prepared.push((candidate, identity, task_conflict, nice_conflict));
        } else {
            identity_skips = identity_skips.saturating_add(1);
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::TaskQos,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "process identity unavailable",
            ));
        }
    }

    let mut members = Vec::with_capacity(prepared.len());
    // Keep the exact native-slot exclusions alive across BOTH the XNU write
    // and delayed EffectLedger registration below, after releasing qos.
    // These in-memory reservations are NOT a durable prewrite undo journal.
    let mut native_slot_guards = Vec::with_capacity(prepared.len() * 2);
    let selected_names: HashMap<u32, String> = prepared
        .iter()
        .map(|(candidate, _, _, _)| (candidate.pid, candidate.name.clone()))
        .collect();
    let mut qos = state.mach_qos.lock_recover();
    let io_veto = acceleration_native_veto_reason(
        lane_admission.io_release,
        ACCEL_NATIVE_TASK_AND_IO_WAL_READY,
        "authoritative contextual utility veto",
    );
    let io_outcomes = if let Some(reason) = io_veto {
        for (candidate, _, _, _) in &prepared {
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::IoPromotion,
                cycle,
                ActuatorDecisionOutcome::Vetoed,
                reason,
            ));
        }
        Vec::new()
    } else {
        let mut outcomes = Vec::with_capacity(prepared.len());
        for (candidate, identity, _, _) in &prepared {
            if reverify_member_identity(identity) {
                outcomes.extend(
                    io_shaper.promote_interactive_outcomes(&[candidate.pid], Some(&mut qos)),
                );
            } else {
                identity_recheck_failed = true;
                identity_skips = identity_skips.saturating_add(1);
                decision_events.push(acceleration_member_event(
                    candidate.pid,
                    &candidate.name,
                    AccelerationMemberEffect::IoPromotion,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "process identity changed before I/O promotion",
                ));
            }
        }
        outcomes
    };
    let io_promotions = io_outcomes
        .iter()
        .filter(|outcome| outcome.disposition == IoPromotionDisposition::Applied)
        .count() as u32;
    for outcome in io_outcomes {
        decision_events.push(acceleration_member_event(
            outcome.pid,
            selected_names
                .get(&outcome.pid)
                .map_or("unknown", String::as_str),
            AccelerationMemberEffect::IoPromotion,
            cycle,
            match outcome.disposition {
                IoPromotionDisposition::Applied => ActuatorDecisionOutcome::Applied,
                IoPromotionDisposition::NoOp => ActuatorDecisionOutcome::NoOp,
                IoPromotionDisposition::Failed => ActuatorDecisionOutcome::Failed,
            },
            match outcome.disposition {
                IoPromotionDisposition::Applied => "interactive I/O release applied",
                IoPromotionDisposition::NoOp => "interactive I/O release already interactive",
                // A rejected set_io_tier is an execution failure, not an effect.
                IoPromotionDisposition::Failed => {
                    "interactive I/O release execution failed: set_io_tier rejected"
                }
            },
        ));
    }
    for (candidate, identity, task_conflict, nice_conflict) in prepared {
        // Chromium keeps the existing non-invasive foreground inheritance and
        // can only receive an Apollo-owned I/O release above. TASK_CATEGORY
        // is deliberately excluded here: several hardened GUI apps accept
        // foreground elevation but reject TASK_UNSPECIFIED rollback.
        if !selection.family.allows_explicit_task_qos() {
            continue;
        }
        if !reverify_member_identity(&identity) {
            identity_recheck_failed = true;
            identity_skips = identity_skips.saturating_add(1);
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::TaskQos,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "process identity changed before task QoS mutation",
            ));
            continue;
        }
        let mut policy_lease = None;
        let mut task_qos_mutated = false;
        let birth = (identity.start_sec, identity.start_usec);
        let task_veto = acceleration_native_veto_reason(
            lane_admission.task_qos,
            ACCEL_NATIVE_TASK_AND_IO_WAL_READY,
            "reflex task QoS lane not admitted",
        );
        let task_slot_guard = (task_veto.is_none() && !task_conflict)
            .then(|| {
                apollo_engine::engine::effect_ledger::try_begin_global_actuator_slots(
                    &[
                        apollo_engine::engine::effect_ledger::AppliedEffect::TaskQoS {
                            pid: candidate.pid,
                        },
                    ],
                    birth,
                )
            })
            .flatten();
        if let Some(reason) = task_veto {
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::TaskQos,
                cycle,
                ActuatorDecisionOutcome::Vetoed,
                reason,
            ));
        } else if task_conflict || task_slot_guard.is_none() {
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::TaskQos,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "effect ownership conflict",
            ));
        } else if let Some(lease) = qos.acquire_task_policy_lease(candidate.pid) {
            let outcome = qos.set_latency_and_throughput_with_lease(
                &lease,
                LatencyTier::Interactive,
                ThroughputTier::High,
            );
            task_qos_mutated = outcome.mutated;
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::TaskQos,
                cycle,
                if outcome.mutated {
                    ActuatorDecisionOutcome::Applied
                } else if outcome
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("protected"))
                {
                    ActuatorDecisionOutcome::Blocked
                } else if outcome.success {
                    ActuatorDecisionOutcome::NoOp
                } else {
                    ActuatorDecisionOutcome::Failed
                },
                if outcome.mutated {
                    outcome.error.as_deref().unwrap_or("task QoS applied")
                } else if outcome
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("protected"))
                {
                    "protected process"
                } else if outcome.success {
                    outcome.error.as_deref().unwrap_or("task QoS already set")
                } else {
                    outcome.error.as_deref().unwrap_or("task QoS apply failed")
                },
            ));
            if task_qos_mutated {
                policy_lease = Some(lease);
            } else {
                capability_skips = capability_skips.saturating_add(1);
                qos_write_rejected = qos_write_rejected.saturating_add(1);
                // Keep the kern_return visible. Diagnosing this from the
                // counter alone cost two wrong root causes.
                if let Some(error) = outcome.error.as_deref() {
                    qos_write_error = Some(error.to_string());
                }
            }
        } else {
            capability_skips = capability_skips.saturating_add(1);
            task_port_denied = task_port_denied.saturating_add(1);
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::TaskQos,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "task policy lease unavailable",
            ));
        }
        let nice_slot_guard = (!task_qos_mutated && lane_admission.nice && !nice_conflict)
            .then(|| {
                apollo_engine::engine::effect_ledger::try_begin_global_actuator_slots(
                    &[apollo_engine::engine::effect_ledger::AppliedEffect::Nice {
                        pid: candidate.pid,
                        prior: 0,
                    }],
                    birth,
                )
            })
            .flatten();
        let prior_nice = if task_qos_mutated {
            None
        } else if !lane_admission.nice {
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::Nice,
                cycle,
                ActuatorDecisionOutcome::Vetoed,
                "reflex nice lane not admitted",
            ));
            None
        } else if nice_conflict || nice_slot_guard.is_none() {
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::Nice,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "effect ownership conflict",
            ));
            None
        } else {
            // A new nice boost is a kernel write. This producer has no
            // consumed durable saga permit, so the write fails closed.
            // A previously owned nice value is still restored on lease end.
            let _ = birth;
            decision_events.push(acceleration_member_event(
                candidate.pid,
                &candidate.name,
                AccelerationMemberEffect::Nice,
                cycle,
                ActuatorDecisionOutcome::Blocked,
                "durable-saga-nice-authorization-required",
            ));
            None
        };
        nice_fallbacks = nice_fallbacks.saturating_add(u64::from(prior_nice.is_some()));
        if let Some(guard) = task_slot_guard {
            native_slot_guards.push(guard);
        }
        if let Some(guard) = nice_slot_guard {
            native_slot_guards.push(guard);
        }
        if task_qos_mutated || prior_nice.is_some() {
            members.push(LeasedMember {
                pid: candidate.pid,
                name: candidate.name,
                start_sec: identity.start_sec,
                start_usec: identity.start_usec,
                task_qos_mutated,
                policy_lease,
                prior_nice,
            });
        }
    }
    drop(qos);

    for member in &members {
        if member.task_qos_mutated {
            apollo_engine::engine::effect_ledger::record_global(
                apollo_engine::engine::effect_ledger::AppliedEffect::TaskQoS { pid: member.pid },
                ledger_ttl,
                (member.start_sec, member.start_usec),
                TASK_QOS_OWNER,
            );
        }
        if let Some(prior) = member.prior_nice {
            apollo_engine::engine::effect_ledger::record_global(
                apollo_engine::engine::effect_ledger::AppliedEffect::Nice {
                    pid: member.pid,
                    prior,
                },
                ledger_ttl,
                (member.start_sec, member.start_usec),
                NICE_OWNER,
            );
        }
    }
    drop(native_slot_guards);

    let member_count = members.len() as u32;
    let task_qos_applied = members
        .iter()
        .filter(|member| member.task_qos_mutated)
        .count() as u64;
    {
        let mut metrics = state.metrics.lock_recover();
        metrics.metrics.acceleration_lease_identity_skips_total = metrics
            .metrics
            .acceleration_lease_identity_skips_total
            .saturating_add(identity_skips);
        metrics.metrics.acceleration_lease_capability_skips_total = metrics
            .metrics
            .acceleration_lease_capability_skips_total
            .saturating_add(capability_skips);
        metrics.metrics.acceleration_lease_task_port_denied_total = metrics
            .metrics
            .acceleration_lease_task_port_denied_total
            .saturating_add(task_port_denied);
        metrics.metrics.acceleration_lease_qos_write_rejected_total = metrics
            .metrics
            .acceleration_lease_qos_write_rejected_total
            .saturating_add(qos_write_rejected);
        if let Some(error) = qos_write_error {
            metrics.metrics.acceleration_lease_qos_write_error = error;
        }
        metrics.metrics.acceleration_lease_nice_fallbacks_total = metrics
            .metrics
            .acceleration_lease_nice_fallbacks_total
            .saturating_add(nice_fallbacks);
        metrics.metrics.acceleration_lease_task_qos_applied_total = metrics
            .metrics
            .acceleration_lease_task_qos_applied_total
            .saturating_add(task_qos_applied);
        metrics.metrics.acceleration_lease_nice_failures_total = metrics
            .metrics
            .acceleration_lease_nice_failures_total
            .saturating_add(nice_failures);
        metrics.metrics.acceleration_lease_conflict_skips_total = metrics
            .metrics
            .acceleration_lease_conflict_skips_total
            .saturating_add(conflict_skips);
        metrics.metrics.acceleration_lease_io_promotions_total = metrics
            .metrics
            .acceleration_lease_io_promotions_total
            .saturating_add(u64::from(io_promotions));
        if io_bias.is_informative() {
            metrics.metrics.world_model_contextual_io_total = metrics
                .metrics
                .world_model_contextual_io_total
                .saturating_add(1);
            metrics.metrics.world_model_contextual_last_action =
                "io_shaping:interactive_release".to_string();
            metrics.metrics.world_model_contextual_last_bias = io_bias.score;
            if io_bias.has_gpu_influence() {
                metrics.metrics.record_gpu_contextual_influence(
                    "io-shaping",
                    "io_shaping:interactive_release",
                    io_bias.gpu_context_support,
                );
            }
        }
        if member_count > 0 || io_promotions > 0 {
            metrics.metrics.acceleration_lease_last_family = selection.family.as_str().to_string();
            match selection.family {
                AccelerationFamily::General => {
                    metrics.metrics.acceleration_lease_general_total = metrics
                        .metrics
                        .acceleration_lease_general_total
                        .saturating_add(1);
                }
                AccelerationFamily::Chromium => {
                    metrics.metrics.acceleration_lease_chromium_total = metrics
                        .metrics
                        .acceleration_lease_chromium_total
                        .saturating_add(1);
                }
            }
        }
        if member_count > 0 {
            metrics.metrics.interaction_qos_activations = metrics
                .metrics
                .interaction_qos_activations
                .saturating_add(1);
            metrics.metrics.interaction_qos_active = true;
            metrics.metrics.interaction_qos_reason = reason.as_str().to_string();
            metrics.metrics.interaction_qos_ttl_band = ttl_decision.band.as_str().to_string();
            metrics.metrics.interaction_qos_ttl_ms = ttl.as_millis().min(u64::MAX as u128) as u64;
            metrics.metrics.interaction_qos_ttl_exploratory = ttl_decision.exploratory;
            metrics.metrics.interaction_qos_parameter_explorations_total = metrics
                .metrics
                .interaction_qos_parameter_explorations_total
                .saturating_add(u64::from(ttl_decision.exploratory));
            metrics.metrics.acceleration_lease_members_active = member_count;
            metrics.metrics.acceleration_lease_members_applied_total = metrics
                .metrics
                .acceleration_lease_members_applied_total
                .saturating_add(u64::from(member_count));
            metrics.metrics.acceleration_lease_family = selection.family.as_str().to_string();
        }
    }

    if member_count > 0 || io_promotions > 0 {
        tracing::debug!(
            root_pid = selection.root_pid,
            family = selection.family.as_str(),
            members = member_count,
            io_promotions,
            reason = reason.as_str(),
            "acceleration lease acquired"
        );
        if member_count > 0 {
            if !ttl_decision.exploratory {
                decision_events.push(natural_interaction_lease_event(
                    selection.root_pid,
                    ttl_decision.band,
                    cycle,
                ));
            }
            controller.active = Some(ActiveAccelerationLease {
                root_pid: selection.root_pid,
                family: selection.family,
                members,
                acquired_at: now,
                expires_at: now + ttl,
                hard_deadline: now + reason.max_continuous(),
                reason,
                ttl_band: ttl_decision.band,
                ttl_exploratory: ttl_decision.exploratory,
                exploration: None,
                canary_correlation: None,
                canary_issue: None,
                canary_parent_decision_id: None,
                canary_parent_conflicted: false,
                lab_issue: None,
                lab_parent_decision_id: None,
                lab_parent_conflicted: false,
            });
        }
    }
    if member_count == 0 {
        // No reversible lease was needed (already optimal, I/O-only, or
        // kernel-denied). Suppress repeated identity/syscall probes for the
        // remainder of this interaction window.
        controller.cooldown_until = Some(now + ttl.min(LEASE_COOLDOWN));
    }
    (decision_events, identity_recheck_failed)
}

/// Apply a bounded family acceleration lease and restore only effects this
/// broker still owns. QoS is a scheduler hint on Apple Silicon, not physical
/// P/E-core affinity. Chromium keeps its non-invasive B.6 policy.
#[allow(clippy::too_many_arguments)]
fn update_acceleration_lease_inner(
    state: &SharedState,
    controller: &mut AccelerationLeaseBroker,
    continuity_guardian: &mut ContinuityGuardian,
    fluidity_state: &FluidityState,
    thermal_action: &ThermalAction,
    foreground_pid: Option<u32>,
    build_phase: BuildPhase,
    build_resources: BuildResourceDecision,
    idle_secs: f64,
    acceleration_hint: Option<AccelerationHint>,
    process_tree: &ProcessTree,
    snapshots: &[ProcessSnapshot],
    io_shaper: &mut IoShaper,
    world_model: &WorldModel,
    workload: &str,
    model_signals: ReflexModelSignals,
    companion_attention: Option<&CompanionAttentionAdvice>,
    cycle: u64,
    exploration_scheduler: &mut ExplorationScheduler,
    exploration_environment: &mut dyn FnMut() -> (ExplorationGates, TimePoint),
    core_qos_proposed: bool,
    open_canary_window: &mut dyn FnMut(CanaryWindowRequest) -> bool,
    mut lab_issue: Option<apollo_engine::engine::lab_pair_proof::LabArmIssue>,
    open_lab_window: &mut dyn FnMut(&apollo_engine::engine::lab_pair_proof::LabArmIssue) -> bool,
) -> (
    CycleDecisionEvents,
    Option<CanaryWindowRequest>,
    CycleDecisionEvents,
) {
    let mut canary_utility_windows: Option<CanaryWindowRequest> = None;
    let mut decision_events = CycleDecisionEvents::default();
    let mut lab_owner_events = CycleDecisionEvents::default();
    let now = Instant::now();
    let acceleration_hint = acceleration_hint.filter(|hint| hint.valid_for(foreground_pid));
    let legacy_reason = controller.select_reason(fluidity_state, build_phase, idle_secs);
    let reason = select_acceleration_reason(legacy_reason, acceleration_hint);
    let target_pid = match reason {
        Some(InteractionReason::AppLaunch) => fluidity_state.launch_pid.or(foreground_pid),
        Some(InteractionReason::BuildStart) => select_build_target(snapshots).or(foreground_pid),
        Some(InteractionReason::WebNavigation | InteractionReason::NetworkActivity) => {
            acceleration_hint
                .map(|hint| hint.target_pid)
                .or(foreground_pid)
        }
        _ => foreground_pid,
    };
    let target_root = target_pid.map(|pid| {
        if matches!(reason, Some(InteractionReason::BuildStart)) {
            pid
        } else {
            process_tree.resolve_root_pid(pid).unwrap_or(pid)
        }
    });

    if thermal_action.force_ecores {
        decision_events.extend_buffer(&release_acceleration_lease(controller, state, cycle));
        return (decision_events, canary_utility_windows, lab_owner_events);
    }

    if controller.active.as_ref().is_some_and(|lease| {
        should_release_for_build_resources(Some(lease.reason), lease.members.len(), build_resources)
    }) {
        decision_events.extend_buffer(&release_acceleration_lease(controller, state, cycle));
        controller.cooldown_until = Some(now + LEASE_COOLDOWN);
    }

    if controller
        .active
        .as_ref()
        .is_some_and(|lease| now >= lease.hard_deadline)
    {
        decision_events.extend_buffer(&release_acceleration_lease(controller, state, cycle));
        controller.cooldown_until = Some(now + LEASE_COOLDOWN);
        return (decision_events, canary_utility_windows, lab_owner_events);
    }

    let must_release = controller.active.as_ref().is_some_and(|lease| {
        now >= lease.expires_at || target_root.is_some_and(|root_pid| root_pid != lease.root_pid)
    });
    if must_release {
        decision_events.extend_buffer(&release_acceleration_lease(controller, state, cycle));
    }

    if !core_qos_proposed {
        if controller.active.is_some() {
            decision_events.extend_buffer(&release_acceleration_lease(controller, state, cycle));
        }
        return (decision_events, canary_utility_windows, lab_owner_events);
    }

    let reasoning_identity = target_root
        .and_then(ProcessIdentity::from_pid)
        .map(|identity| ReasoningIdentity {
            pid: identity.pid,
            start_sec: identity.start_sec,
            start_usec: identity.start_usec,
        });
    let mut reasoning_advice = reasoning_identity
        .map(|identity| controller.current_reasoning_advice(cycle, identity))
        .unwrap_or_default();
    // Do not wait for the optional reasoning worker to echo a one-cycle
    // advisory back. The direct flags are still consumed only by the existing
    // candidate path below, so they cannot manufacture an acceleration.
    reasoning_advice.survival_interaction_qos_support |=
        model_signals.survival_interaction_qos_support;
    reasoning_advice.survival_interactive_io_support |=
        model_signals.survival_interactive_io_support;
    if let Some(identity) = reasoning_identity {
        controller.refresh_reasoning(
            cycle,
            identity,
            world_model,
            workload,
            reason.is_some(),
            model_signals,
        );
    }

    if reason.is_none()
        || target_pid.is_none()
        || controller.cooldown_until.is_some_and(|until| now < until)
    {
        return (decision_events, canary_utility_windows, lab_owner_events);
    }

    let interaction_bias = reasoning_advice.interaction_bias;
    let io_bias = reasoning_advice.io_bias;
    let learned_ttl_band = reasoning_advice.learned_ttl_band;

    if let (Some(reason), Some(pid), Some(root_pid)) = (reason, target_pid, target_root) {
        if let Some(active) = controller.active.as_mut() {
            if active.root_pid == root_pid {
                let ttl = hinted_ttl(active.ttl_band, reason, acceleration_hint);
                active.expires_at = (now + ttl).min(active.hard_deadline);
                active.reason = reason;
                decision_events.extend_buffer(&refresh_owned_effects(active, now, cycle));
                let mut metrics = state.metrics.lock_recover();
                metrics.metrics.interaction_qos_reason = reason.as_str().to_string();
                metrics.metrics.interaction_qos_ttl_band = active.ttl_band.as_str().to_string();
                metrics.metrics.interaction_qos_ttl_ms =
                    ttl.as_millis().min(u64::MAX as u128) as u64;
                metrics.metrics.interaction_qos_ttl_exploratory = active.ttl_exploratory;
                metrics.metrics.acceleration_lease_renewals_total = metrics
                    .metrics
                    .acceleration_lease_renewals_total
                    .saturating_add(1);
                if interaction_bias.is_informative() {
                    metrics.metrics.world_model_contextual_interaction_total = metrics
                        .metrics
                        .world_model_contextual_interaction_total
                        .saturating_add(1);
                    metrics.metrics.world_model_contextual_last_action =
                        "interaction_qos:foreground".to_string();
                    metrics.metrics.world_model_contextual_last_bias = interaction_bias.score;
                }
                return (decision_events, canary_utility_windows, lab_owner_events);
            }
        }

        if let Some(selection) = select_acceleration_family_with_resources(
            pid,
            reason,
            process_tree,
            snapshots,
            build_resources,
        ) {
            let selection_root_pid = selection.root_pid;
            let identity = ProcessIdentity::from_pid(selection.root_pid);
            let (request_gates, request_now) = exploration_environment();
            let gates =
                acceleration_target_gates(request_gates, &selection, identity.as_ref(), snapshots);
            // Control arm: when the Microexperiment Lab has an open control
            // window for exactly this action, decline the lease this once so
            // the withheld outcome becomes observable. This performs no effect,
            // still passes every exploration gate, budget and cooldown, and is
            // skipped entirely when the mask is empty.
            if let Some(events) = withhold_interaction_lease_for_control(
                exploration_scheduler,
                &gates,
                request_now,
                selection_root_pid,
                cycle,
            ) {
                decision_events.extend_buffer(&events);
                return (decision_events, canary_utility_windows, lab_owner_events);
            }
            let mut exploration_approval = ExplorationCandidate::new(
                ActuatorFamily::InteractionQos,
                ExplorationMode::Treatment,
                exploration_scheduler.interaction_arm(),
                ActionClass::InteractionForeground,
                ExplorationContext::Interactive,
                exploration_scheduler.origin(),
            )
            .ok()
            .and_then(|candidate| {
                let matched_natural = world_model
                    .assess_utility("interaction_qos:foreground", workload)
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
            });
            if interaction_bias.is_informative() {
                let mut metrics = state.metrics.lock_recover();
                metrics.metrics.world_model_contextual_interaction_total = metrics
                    .metrics
                    .world_model_contextual_interaction_total
                    .saturating_add(1);
                metrics.metrics.world_model_contextual_last_action =
                    "interaction_qos:foreground".to_string();
                metrics.metrics.world_model_contextual_last_bias = interaction_bias.score;
                if interaction_bias.has_gpu_influence() {
                    metrics.metrics.record_gpu_contextual_influence(
                        "interaction-qos",
                        "interaction_qos:foreground",
                        interaction_bias.gpu_context_support,
                    );
                }
            }
            let late_recheck_failed = exploration_approval.as_ref().is_some_and(|approval| {
                let (fresh_gates, _) = exploration_environment();
                let fresh_gates = acceleration_target_gates(
                    fresh_gates,
                    &selection,
                    identity.as_ref(),
                    snapshots,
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
            }
            let target_anchor = process_tree
                .resolve_app_name(selection.root_pid)
                .or_else(|| {
                    snapshots
                        .iter()
                        .find(|snapshot| snapshot.pid == selection.root_pid)
                        .map(|snapshot| snapshot.name.as_str())
                })
                .unwrap_or("");
            let mut ttl_decision = controller.preview_ttl_band(
                interaction_bias,
                learned_ttl_band,
                exploration_approval
                    .as_ref()
                    .map(|approval| approval.metadata.arm),
            );
            let presented_companion_support = companion_attention.is_some();
            let companion_matches = companion_attention
                .is_some_and(|advice| companion_attention_matches(advice, target_anchor, cycle));
            ttl_decision = apply_companion_attention(
                ttl_decision,
                learned_ttl_band,
                companion_attention,
                target_anchor,
                cycle,
            );
            if ttl_decision.companion_influenced
                && !reasoning_advice
                    .sources
                    .contains(&ReflexSource::CompanionGraph)
            {
                reasoning_advice.sources.push(ReflexSource::CompanionGraph);
            }
            if presented_companion_support {
                let mut metrics = state.metrics.lock_recover();
                metrics.metrics.companion_attention_support_total = metrics
                    .metrics
                    .companion_attention_support_total
                    .saturating_add(1);
                if let Some(advice) = companion_attention {
                    metrics.metrics.companion_attention_last_score = f64::from(advice.score);
                }
                if !companion_matches {
                    metrics.metrics.companion_attention_rejected_total = metrics
                        .metrics
                        .companion_attention_rejected_total
                        .saturating_add(1);
                }
            }
            let lane_admission = decide_acceleration_lanes(
                controller,
                identity.as_ref(),
                reason,
                cycle,
                hinted_ttl(ttl_decision.band, reason, acceleration_hint)
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
                ReflexSafetyContext {
                    identity_present: gates.identity_present,
                    identity_start_nonzero: gates.identity_start_nonzero,
                    identity_recheck_ok: gates.identity_recheck_ok,
                    target_protected: gates.target_protected,
                    target_apple_owned: gates.target_apple_owned,
                    capability_available: true,
                    kill_switch: gates.kill_switch || gates.daemon_shutdown,
                    thermal_force_ecores: thermal_action.force_ecores
                        || !gates.thermal_available
                        || !gates.thermal_nominal,
                    existing_conflict: gates.effect_owner_conflict,
                },
                &reasoning_advice,
            );
            if !lane_admission.task_qos && !lane_admission.nice && !lane_admission.io_release {
                if let Some(approval) = exploration_approval.take() {
                    exploration_scheduler.cancel(
                        approval.metadata.correlation,
                        apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::Cancelled,
                    );
                }
                decision_events.push(acceleration_event(
                    "interaction_qos:foreground",
                    selection_root_pid,
                    cycle,
                    ActuatorDecisionOutcome::NoOp,
                    "all reflex acceleration lanes omitted",
                ));
                return (decision_events, canary_utility_windows, lab_owner_events);
            }
            // Lab QoS uses the same pre-action window as the canary. Closed
            // receipt gates pass no issue, so this block does not run.
            lab_issue = lab_issue.filter(|issue| {
                issue.valid()
                    && issue.family
                        == apollo_engine::engine::telemetry_medallion::ActuatorFamily::InteractionQos
                    && issue.issued_cycle == cycle
                    && issue.action_key == "interaction_qos:foreground@standard"
            });
            if let Some(issue) = lab_issue.as_ref() {
                if !open_lab_window(issue) {
                    lab_issue = None;
                }
            }
            if let Some(issue) = lab_issue.as_ref().filter(|issue| {
                issue.arm == apollo_engine::engine::microexperiment_lab::ArmKind::Control
            }) {
                if let Some(approval) = exploration_approval.take() {
                    exploration_scheduler.cancel(
                        approval.metadata.correlation,
                        apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::Cancelled,
                    );
                }
                let event = acceleration_event(
                    issue.action_key.as_str(),
                    selection_root_pid,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "lab deliberate control: acceleration withheld",
                )
                .with_correlation(issue.correlation.ledger_correlation_id())
                .with_lab_issuer(Some(issue.clone()), true);
                lab_owner_events.push(event.clone());
                decision_events.push(event);
                return (decision_events, canary_utility_windows, lab_owner_events);
            }
            // Micro-canary. Every normal gate has passed — reflex safety, lane
            // admission, identity, kill switch — and the lease is about to be
            // acquired. Offering here and nowhere earlier is what makes an
            // "eligible opportunity" mean one Apollo was going to take.
            let pair_gate_ready = {
                let metrics = state.metrics.lock_recover();
                apollo_engine::engine::micro_canary::pair_gate_allows_offer(
                    metrics.metrics.microexperiment_endpoint_contract_ready,
                    &metrics.metrics.microexperiment_pair_gate_blocker,
                )
            };
            let mut canary_decision = if pair_gate_ready && lab_issue.is_none() {
                let stratum_hash = apollo_engine::engine::micro_canary::opaque_stratum_hash(&[
                    workload,
                    ttl_decision.band.as_str(),
                ]);
                state.micro_canary.lock_recover().offer_with_stratum(
                    ActuatorFamily::InteractionQos,
                    ActionClass::InteractionForeground,
                    ExplorationArm::InteractionQosStandard,
                    "interaction_qos:foreground@standard",
                    stratum_hash,
                    QOS_CANARY_POLICY_VERSION,
                    cycle,
                )
            } else {
                apollo_engine::engine::micro_canary::ArmDecision::Proceed
            };
            let mut canary_issuer = state
                .micro_canary
                .lock_recover()
                .issued_for_arm(&canary_decision, cycle);
            // Reserve the exact typed issuer window BEFORE withholding or
            // acquiring the lease. The old daemon opened this AFTER the
            // mutation and was fundamentally incapable of certifying a
            // preaction baseline. A failed window only cancels the lottery
            // assignment; the normal authorized lease path remains unchanged.
            canary_utility_windows = match &canary_decision {
                apollo_engine::engine::micro_canary::ArmDecision::Treatment {
                    experiment_id,
                    correlation,
                }
                | apollo_engine::engine::micro_canary::ArmDecision::WithholdAsControl {
                    experiment_id,
                    correlation,
                } => canary_issuer.as_ref().map(|issue| CanaryWindowRequest {
                    experiment_id: *experiment_id,
                    served_ledger_id: correlation.ledger_correlation_id(),
                    horizon_cycles: QOS_CANARY_HORIZON_CYCLES,
                    issue: issue.clone(),
                }),
                apollo_engine::engine::micro_canary::ArmDecision::Proceed => None,
            };
            let window_reserved = match canary_utility_windows.clone() {
                Some(request) => {
                    request.experiment_id == request.issue.experiment_id
                        && request.served_ledger_id
                            == request.issue.correlation.ledger_correlation_id()
                        && request.issue.issued_cycle == cycle
                        && request.issue.family == ActuatorFamily::InteractionQos
                        && request.horizon_cycles == request.issue.horizon_cycles
                        && open_canary_window(request)
                }
                None => false,
            };
            if !matches!(
                canary_decision,
                apollo_engine::engine::micro_canary::ArmDecision::Proceed
            ) && !window_reserved
            {
                state
                    .micro_canary
                    .lock_recover()
                    .cancel_unserved_arm(&canary_decision, cycle);
                canary_decision = apollo_engine::engine::micro_canary::ArmDecision::Proceed;
                canary_issuer = None;
                canary_utility_windows = None;
            }
            if matches!(
                canary_decision,
                apollo_engine::engine::micro_canary::ArmDecision::WithholdAsControl { .. }
            ) {
                // The control arm: this one acceleration is withheld, and
                // nothing else changes. Returning here skips exactly the lease
                // acquisition below — no other policy, no other process, and
                // nothing beyond this opportunity's own TTL.
                //
                // Deliberately absent: `controller.cooldown_until`. A withheld
                // opportunity must not suppress the *next* one, or the holdout
                // stops being one opportunity and becomes a policy change.
                state.micro_canary.lock_recover().confirm_control_honoured();
                if let Some(approval) = exploration_approval.take() {
                    exploration_scheduler.cancel(
                        approval.metadata.correlation,
                        apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::Cancelled,
                    );
                }
                decision_events.push(
                    acceleration_event(
                        canary_issuer
                            .as_ref()
                            .map_or("interaction_qos:foreground", |issue| {
                                issue.action_key.as_str()
                            }),
                        selection_root_pid,
                        cycle,
                        ActuatorDecisionOutcome::Blocked,
                        "micro-canary control: acceleration withheld",
                    )
                    .with_correlation(match &canary_decision {
                        apollo_engine::engine::micro_canary::ArmDecision::WithholdAsControl {
                            correlation,
                            ..
                        } => correlation.ledger_correlation_id(),
                        _ => 0,
                    })
                    .with_canary_issuer(canary_issuer.clone()),
                );
                return (decision_events, canary_utility_windows, lab_owner_events);
            }
            let lab_acquired_from = decision_events.as_slice().len();
            let (acquired, identity_recheck_failed) = acquire_acceleration_lease(
                state,
                controller,
                continuity_guardian,
                io_shaper,
                selection,
                reason,
                ttl_decision,
                hinted_ttl(ttl_decision.band, reason, acceleration_hint),
                lane_admission,
                io_bias,
                now,
                cycle,
            );
            decision_events.extend_buffer(&acquired);
            let treatment_mutated = controller
                .active
                .as_ref()
                .is_some_and(|lease| lease.root_pid == selection_root_pid);
            // The treatment arm's own receipt, and the correlation the
            // revert will need. The control has emitted a correlated
            // `Blocked` since this pairing existed; the treatment emitted
            // nothing the canary could find, so every QoS arm closed on an
            // empty disposition set.
            if let apollo_engine::engine::micro_canary::ArmDecision::Treatment {
                correlation, ..
            } = &canary_decision
            {
                let correlation_id = correlation.ledger_correlation_id();
                if let Some(active) = controller.active.as_mut() {
                    active.canary_correlation = Some(correlation_id);
                    if treatment_mutated {
                        active.canary_issue = canary_issuer.clone();
                    }
                }
                decision_events.push(
                    acceleration_event(
                        canary_issuer
                            .as_ref()
                            .map_or("interaction_qos:foreground", |issue| {
                                issue.action_key.as_str()
                            }),
                        selection_root_pid,
                        cycle,
                        if treatment_mutated {
                            ActuatorDecisionOutcome::Applied
                        } else {
                            ActuatorDecisionOutcome::NoOp
                        },
                        "micro-canary treatment: acceleration attempted",
                    )
                    .with_correlation(correlation_id)
                    .with_canary_issuer(canary_issuer.clone()),
                );
            }
            if let Some(issue) = lab_issue.as_ref().filter(|issue| {
                issue.arm == apollo_engine::engine::microexperiment_lab::ArmKind::Treatment
            }) {
                if let Some(active) = controller.active.as_mut() {
                    if treatment_mutated {
                        active.lab_issue = Some(issue.clone());
                    }
                }
                let mut event = acceleration_event(
                    issue.action_key.as_str(),
                    selection_root_pid,
                    cycle,
                    if treatment_mutated {
                        ActuatorDecisionOutcome::Applied
                    } else {
                        ActuatorDecisionOutcome::NoOp
                    },
                    "lab treatment: acceleration attempted",
                )
                .with_correlation(issue.correlation.ledger_correlation_id());
                if treatment_mutated {
                    event = event.with_lab_issuer(Some(issue.clone()), false);
                    for owned in &decision_events.as_slice()[lab_acquired_from..] {
                        lab_owner_events.push(owned.clone());
                    }
                    lab_owner_events.push(event.clone());
                }
                decision_events.push(event);
            }
            if !apollo_engine::engine::micro_canary::arm_has_comparable_window(
                &canary_decision,
                treatment_mutated,
            ) {
                if let apollo_engine::engine::micro_canary::ArmDecision::Treatment {
                    experiment_id,
                    ..
                } = canary_decision
                {
                    state
                        .micro_canary
                        .lock_recover()
                        .abandon_not_comparable(experiment_id);
                    canary_utility_windows = None;
                }
            }
            if let Some(approval) = exploration_approval {
                if identity_recheck_failed {
                    decision_events
                        .extend_buffer(&release_acceleration_lease(controller, state, cycle));
                    exploration_scheduler.commit(
                        approval.metadata.correlation,
                        exploration_environment().1,
                        CommitEvidence::StaleIdentity,
                    );
                    return (decision_events, canary_utility_windows, lab_owner_events);
                }
                let mutated = treatment_mutated;
                if mutated {
                    if let Some(metadata) = exploration_scheduler.commit_metadata(
                        approval.metadata.correlation,
                        exploration_environment().1,
                        CommitEvidence::MutationApplied,
                    ) {
                        if let Some(active) = controller.active.as_mut() {
                            active.exploration = Some(metadata.clone());
                        }
                        decision_events.push(
                            acceleration_event(
                                &format!(
                                    "interaction_qos:foreground@{}",
                                    ttl_decision.band.as_str()
                                ),
                                selection_root_pid,
                                cycle,
                                ActuatorDecisionOutcome::Pending,
                                "bounded exploration lease started",
                            )
                            .with_exploration(metadata),
                        );
                    }
                } else {
                    exploration_scheduler.commit(
                        approval.metadata.correlation,
                        exploration_environment().1,
                        CommitEvidence::NoOp,
                    );
                }
            }
            if ttl_decision.companion_influenced {
                if let Some(advice) = companion_attention {
                    if attach_companion_attention(&mut decision_events, advice).applied {
                        let mut metrics = state.metrics.lock_recover();
                        metrics.metrics.companion_attention_influenced_total = metrics
                            .metrics
                            .companion_attention_influenced_total
                            .saturating_add(1);
                    }
                }
            }
        }
    }
    (decision_events, canary_utility_windows, lab_owner_events)
}

#[allow(clippy::too_many_arguments)]
pub fn update_acceleration_lease(
    state: &SharedState,
    controller: &mut AccelerationLeaseBroker,
    continuity_guardian: &mut ContinuityGuardian,
    fluidity_state: &FluidityState,
    thermal_action: &ThermalAction,
    foreground_pid: Option<u32>,
    build_phase: BuildPhase,
    build_resources: BuildResourceDecision,
    idle_secs: f64,
    acceleration_hint: Option<AccelerationHint>,
    process_tree: &ProcessTree,
    snapshots: &[ProcessSnapshot],
    io_shaper: &mut IoShaper,
    world_model: &WorldModel,
    workload: &str,
    model_signals: ReflexModelSignals,
    companion_attention: Option<&CompanionAttentionAdvice>,
    cycle: u64,
    exploration_scheduler: &mut ExplorationScheduler,
    exploration_environment: &mut dyn FnMut() -> (ExplorationGates, TimePoint),
    core_qos_proposed: bool,
    open_canary_window: &mut dyn FnMut(CanaryWindowRequest) -> bool,
    lab_issue: Option<apollo_engine::engine::lab_pair_proof::LabArmIssue>,
    open_lab_window: &mut dyn FnMut(&apollo_engine::engine::lab_pair_proof::LabArmIssue) -> bool,
) -> AccelerationTickOutput {
    let prior_root = controller.active.as_ref().map(|lease| lease.root_pid);
    let expired = controller.active.as_ref().is_some_and(|lease| {
        Instant::now() >= lease.expires_at || Instant::now() >= lease.hard_deadline
    });
    let (decision_events, canary_utility_windows, lab_owner_events) =
        update_acceleration_lease_inner(
            state,
            controller,
            continuity_guardian,
            fluidity_state,
            thermal_action,
            foreground_pid,
            build_phase,
            build_resources,
            idle_secs,
            acceleration_hint,
            process_tree,
            snapshots,
            io_shaper,
            world_model,
            workload,
            model_signals,
            companion_attention,
            cycle,
            exploration_scheduler,
            exploration_environment,
            core_qos_proposed,
            open_canary_window,
            lab_issue,
            open_lab_window,
        );
    let target = controller
        .active
        .as_ref()
        .map(|lease| lease.root_pid)
        .or(prior_root)
        .or(foreground_pid)
        .unwrap_or(0);
    let mut output = AccelerationTickOutput {
        decision_events,
        canary_utility_windows,
        lab_owner_events,
    };
    let interaction_action_key = {
        let metrics = state.metrics.lock_recover();
        match (
            metrics.metrics.interaction_qos_ttl_exploratory,
            metrics.metrics.interaction_qos_ttl_band.as_str(),
        ) {
            (true, band @ ("short" | "standard" | "long")) => {
                format!("interaction_qos:foreground@{band}")
            }
            _ => "interaction_qos:foreground".to_string(),
        }
    };
    if expired {
        output.decision_events.push(acceleration_event(
            &interaction_action_key,
            target,
            cycle,
            ActuatorDecisionOutcome::Expired,
            "lease deadline reached",
        ));
    }
    // The World Model is immutable throughout this tick, so forecasts
    // captured here still represent the pre-learning decision state even
    // though the audited mutation receipt has already been produced.
    let forecasts = capture_acceleration_forecasts(&output.decision_events, |action_key| {
        crate::daemon_dispatch_tick::decision_time_forecasts(world_model, action_key, workload, 30)
    });
    output.decision_events.attach_predictions(&forecasts);
    controller.record_outcomes(&output.decision_events);
    controller.sync_reflex_metrics(state, cycle);
    output
}

pub fn release_acceleration_lease(
    controller: &mut AccelerationLeaseBroker,
    state: &SharedState,
    cycle: u64,
) -> CycleDecisionEvents {
    let mut decision_events = CycleDecisionEvents::default();
    let Some(lease) = controller.active.take() else {
        return decision_events;
    };

    let mut reverted_members = 0u64;
    let mut reverted_effects = 0u64;
    let mut identity_skips = 0u64;
    let required_effects = lease
        .members
        .iter()
        .map(|member| u64::from(member.task_qos_mutated) + u64::from(member.prior_nice.is_some()))
        .sum::<u64>();
    for member in &lease.members {
        let task_effect =
            apollo_engine::engine::effect_ledger::AppliedEffect::TaskQoS { pid: member.pid };
        let nice_effect = member.prior_nice.map(|prior| {
            apollo_engine::engine::effect_ledger::AppliedEffect::Nice {
                pid: member.pid,
                prior,
            }
        });
        if !ProcessIdentity::verify(
            member.pid,
            Some(&member.name),
            member.start_sec,
            member.start_usec,
        ) {
            // An unreadable or mismatched member is not authority to discard
            // the rollback or evict QoS state by PID. The ledger resolves birth at TTL.
            identity_skips = identity_skips.saturating_add(1);
            if member.task_qos_mutated {
                decision_events.push(acceleration_member_event(
                    member.pid,
                    &member.name,
                    AccelerationMemberEffect::TaskQos,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "identity unverified; task QoS rollback deferred to ledger",
                ));
            }
            if member.prior_nice.is_some() {
                decision_events.push(acceleration_member_event(
                    member.pid,
                    &member.name,
                    AccelerationMemberEffect::Nice,
                    cycle,
                    ActuatorDecisionOutcome::Blocked,
                    "identity unverified; nice rollback deferred to ledger",
                ));
            }
            continue;
        }

        let mut member_reverted = false;
        let expected_birth = (member.start_sec, member.start_usec);
        let owns_task_qos = member.task_qos_mutated
            && apollo_engine::engine::effect_ledger::is_global_owner_for_birth(
                &task_effect,
                TASK_QOS_OWNER,
                expected_birth,
            );
        let mut qos = state.mach_qos.lock_recover();
        let task_qos_outcome = if owns_task_qos {
            member.policy_lease.as_ref().map(|policy_lease| {
                qos.set_latency_and_throughput_with_lease(
                    policy_lease,
                    LatencyTier::Default,
                    ThroughputTier::Default,
                )
            })
        } else {
            None
        };
        // The lease's retained Mach task port is the exact native readback
        // target. A prior cache hint or a successful syscall is not an ACK.
        let task_qos_readback = if task_qos_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.success)
        {
            member
                .policy_lease
                .as_ref()
                .and_then(|lease| qos.task_qos_default_readback_with_lease(lease))
        } else {
            None
        };
        drop(qos);
        let nice_outcome = nice_effect.and_then(|effect| {
            use apollo_engine::engine::effect_ledger::{
                is_global_owner_for_birth, restore_pid_only_if_needed,
                try_begin_global_actuator_slots, ReconcileDisposition,
            };
            let _slot = match try_begin_global_actuator_slots(&[effect], expected_birth) {
                Some(slot) => slot,
                None => return Some(ReconcileDisposition::Blocked),
            };
            if !is_global_owner_for_birth(&effect, NICE_OWNER, expected_birth) {
                return None;
            }
            if let apollo_engine::engine::effect_ledger::AppliedEffect::Nice { prior, .. } = effect
            {
                Some(restore_pid_only_if_needed(
                    expected_birth,
                    || {
                        let birth =
                            apollo_engine::engine::daemon_helpers::pid_start_time(member.pid);
                        (birth.0 > 0).then_some(birth)
                    },
                    || {
                        let restored = write_nice(member.pid, prior);
                        let errno = restored
                            .as_ref()
                            .err()
                            .and_then(|error| error.raw_os_error());
                        (restored.is_ok(), errno)
                    },
                    || read_nice(member.pid).ok().map(|value| value == prior),
                ))
            } else {
                None
            }
        });

        let task_qos_restored = task_qos_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.mutated)
            && task_qos_readback == Some(true)
            && ProcessIdentity::verify(
                member.pid,
                Some(&member.name),
                member.start_sec,
                member.start_usec,
            );
        if task_qos_restored {
            // We have no exact per-application witness that excludes a new
            // same-birth effect recorded by another tick after this read.
            // Keep EffectLedger's independent recovery obligation rather
            // than removing a potential newer physical application.
            reverted_effects = reverted_effects.saturating_add(1);
            member_reverted = true;
        }
        if member.task_qos_mutated {
            let (outcome, detail) = match task_qos_outcome.as_ref() {
                Some(result) if result.mutated && task_qos_restored => (
                    ActuatorDecisionOutcome::Reverted,
                    "owned task QoS effect independently read back on lease port".to_string(),
                ),
                Some(result) if result.mutated && task_qos_readback == Some(false) => (
                    ActuatorDecisionOutcome::Failed,
                    "task QoS native readback contradicts restoration".to_string(),
                ),
                Some(result) if result.mutated => (
                    ActuatorDecisionOutcome::Blocked,
                    "task QoS native readback or PID birth unavailable".to_string(),
                ),
                Some(result) if result.success => (
                    ActuatorDecisionOutcome::NoOp,
                    "task QoS rollback required no mutation".to_string(),
                ),
                Some(result) => (
                    ActuatorDecisionOutcome::Failed,
                    result
                        .error
                        .clone()
                        .unwrap_or_else(|| "task QoS rollback failed".to_string()),
                ),
                None => (
                    ActuatorDecisionOutcome::NoOp,
                    "task QoS ownership no longer held".to_string(),
                ),
            };
            decision_events.push(acceleration_member_event(
                member.pid,
                &member.name,
                AccelerationMemberEffect::TaskQos,
                cycle,
                outcome,
                detail,
            ));
        }
        let nice_restored = nice_outcome
            == Some(apollo_engine::engine::effect_ledger::ReconcileDisposition::Reverted);
        if nice_restored {
            // No atomically bound application token exists for PID-only nice.
            // Retain the ledger's backstop even after kernel readback.
            reverted_effects = reverted_effects.saturating_add(1);
            member_reverted = true;
        }
        if member.prior_nice.is_some() {
            let (outcome, detail) = match nice_outcome {
                Some(apollo_engine::engine::effect_ledger::ReconcileDisposition::Reverted) => (
                    ActuatorDecisionOutcome::Reverted,
                    "owned nice effect independently verified by getpriority".to_string(),
                ),
                Some(apollo_engine::engine::effect_ledger::ReconcileDisposition::Failed) => (
                    ActuatorDecisionOutcome::Failed,
                    "nice rollback failed or native readback contradicted write".to_string(),
                ),
                Some(apollo_engine::engine::effect_ledger::ReconcileDisposition::Blocked) => (
                    ActuatorDecisionOutcome::Blocked,
                    "nice rollback slot, identity, permission or readback unavailable".to_string(),
                ),
                Some(apollo_engine::engine::effect_ledger::ReconcileDisposition::NoOp) => (
                    ActuatorDecisionOutcome::NoOp,
                    "nice already at verified preimage; no physical mutation".to_string(),
                ),
                None => (
                    ActuatorDecisionOutcome::NoOp,
                    "nice ownership no longer held".to_string(),
                ),
            };
            decision_events.push(acceleration_member_event(
                member.pid,
                &member.name,
                AccelerationMemberEffect::Nice,
                cycle,
                outcome,
                detail,
            ));
        }
        reverted_members = reverted_members.saturating_add(u64::from(member_reverted));
    }

    // The revert the arm is waiting for. Member events carry their own action
    // keys and no correlation, so without this the arm sees only its `Applied`
    // and is censored as `RevertUnobserved` forever.
    if let Some(correlation_id) = lease.canary_correlation {
        let issued = lease
            .canary_issue
            .as_ref()
            .filter(|issue| {
                issue.treatment
                    && issue.family == ActuatorFamily::InteractionQos
                    && issue.correlation.ledger_correlation_id() == correlation_id
            })
            .cloned();
        decision_events.push(
            acceleration_event(
                issued.as_ref().map_or("interaction_qos:foreground", |issue| issue.action_key.as_str()),
                lease.root_pid,
                cycle,
                completed_canary_rollback(required_effects, reverted_effects, identity_skips),
                format!(
                    "micro-canary treatment: rollback {reverted_effects}/{required_effects} effects; identity_skips={identity_skips}"
                ),
            )
            .with_correlation(correlation_id)
            .with_canary_restoration(issued, lease.canary_parent_decision_id),
        );
    }
    if let Some(issue) = lease.lab_issue.as_ref().filter(|issue| {
        issue.arm == apollo_engine::engine::microexperiment_lab::ArmKind::Treatment
            && issue.family == ActuatorFamily::InteractionQos
    }) {
        decision_events.push(
            acceleration_event(
                issue.action_key.as_str(),
                lease.root_pid,
                cycle,
                completed_canary_rollback(required_effects, reverted_effects, identity_skips),
                format!(
                    "lab treatment: rollback {reverted_effects}/{required_effects} effects; identity_skips={identity_skips}"
                ),
            )
            .with_correlation(issue.correlation.ledger_correlation_id())
            .with_lab_restoration(Some(issue.clone()), lease.lab_parent_decision_id),
        );
    }
    let mut metrics = state.metrics.lock_recover();
    metrics.metrics.interaction_qos_reverts =
        metrics.metrics.interaction_qos_reverts.saturating_add(1);
    metrics.metrics.interaction_qos_active = false;
    metrics.metrics.interaction_qos_reason.clear();
    metrics.metrics.acceleration_lease_members_active = 0;
    metrics.metrics.acceleration_lease_member_reverts_total = metrics
        .metrics
        .acceleration_lease_member_reverts_total
        .saturating_add(reverted_members);
    metrics.metrics.acceleration_lease_identity_skips_total = metrics
        .metrics
        .acceleration_lease_identity_skips_total
        .saturating_add(identity_skips);
    metrics.metrics.acceleration_lease_family.clear();
    metrics.metrics.reverts_applied = metrics
        .metrics
        .reverts_applied
        .saturating_add(reverted_effects);
    drop(metrics);
    if let Some(mut metadata) = lease.exploration {
        // A *member* is not a reversible *effect*: one member can hold both
        // TaskQoS and Nice. Restoring only one used to increment
        // reverted_members and emit a false `Reverted` exploration ACK for a
        // still-mutated process. Keep the same effect-level truth as the
        // canary rollback and additionally require every original member.
        let terminal = completed_lease_rollback(
            required_effects,
            reverted_effects,
            identity_skips,
            lease.members.len() as u64,
            reverted_members,
        );
        let release_failed = terminal != ActuatorDecisionOutcome::Reverted;
        if release_failed {
            metadata.cancelled = Some(
                apollo_engine::engine::exploration_scheduler::TerminalDiagnostic::ReleaseFailed,
            );
        }
        decision_events.push(
            acceleration_event(
                &format!("interaction_qos:foreground@{}", lease.ttl_band.as_str()),
                lease.root_pid,
                cycle,
                terminal,
                if release_failed {
                    "bounded exploration lease release failed"
                } else {
                    "bounded exploration lease released"
                },
            )
            .with_exploration(metadata),
        );
    }
    tracing::debug!(
        root_pid = lease.root_pid,
        family = lease.family.as_str(),
        members = lease.members.len(),
        held_ms = lease.acquired_at.elapsed().as_millis(),
        reason = lease.reason.as_str(),
        reverted_members,
        identity_skips,
        "acceleration lease released"
    );
    decision_events
}

/// A correlated rollback summary is causal evidence. Returning Reverted on
/// partial recovery would turn a lingering effect into a successful reversible
/// treatment. Child receipts continue to report the actual partial results.
fn completed_canary_rollback(
    required: u64,
    restored: u64,
    identity_skips: u64,
) -> ActuatorDecisionOutcome {
    if required == 0 {
        ActuatorDecisionOutcome::NoOp
    } else if identity_skips == 0 && restored == required {
        ActuatorDecisionOutcome::Reverted
    } else {
        ActuatorDecisionOutcome::Failed
    }
}

/// The exploratory lease's terminal is a proof about all original effects,
/// not an optimistic per-PID count. A zero-effect lease has no physical
/// reversal to acknowledge, even if its owner closed successfully.
fn completed_lease_rollback(
    required: u64,
    restored: u64,
    identity_skips: u64,
    member_count: u64,
    reverted_members: u64,
) -> ActuatorDecisionOutcome {
    if member_count == 0 || required == 0 {
        ActuatorDecisionOutcome::NoOp
    } else if reverted_members != member_count {
        ActuatorDecisionOutcome::Failed
    } else {
        completed_canary_rollback(required, restored, identity_skips)
    }
}

/// External lifecycle entry point. The cycle-integrated path records the
/// returned events once at its boundary; shutdown and pause paths use this
/// wrapper so apply/revert counters cannot be double-counted.
pub fn release_acceleration_lease_recorded(
    controller: &mut AccelerationLeaseBroker,
    state: &SharedState,
    cycle: u64,
) -> CycleDecisionEvents {
    let events = release_acceleration_lease(controller, state, cycle);
    controller.record_outcomes(&events);
    controller.sync_reflex_metrics(state, cycle);
    events
}

#[cfg(test)]
mod interaction_qos_tests {
    use super::*;
    use apollo_engine::engine::build_resource_policy::{
        BuildAccelerationMode, BuildDefenseMode, BuildResourceDecision, BuildResourceReason,
    };
    use apollo_engine::engine::decision_ledger::{
        ActuatorDecisionEvent, DecisionId, DecisionLedger,
    };
    use apollo_engine::engine::exploration_pair::ExperimentId;
    use apollo_engine::engine::pair_receipt_journal::CanaryArmIssue;

    fn build_resources(mode: BuildAccelerationMode, max_members: u8) -> BuildResourceDecision {
        BuildResourceDecision {
            acceleration: mode,
            defense: if mode == BuildAccelerationMode::Blocked {
                BuildDefenseMode::Critical
            } else {
                BuildDefenseMode::Normal
            },
            max_accelerated_members: max_members,
            reason: if mode == BuildAccelerationMode::Blocked {
                BuildResourceReason::SwapGrowing
            } else {
                BuildResourceReason::HealthyHeadroom
            },
        }
    }
    use apollo_engine::engine::process_tree::ProcessEntry;

    #[test]
    fn exploration_rollback_never_credits_a_member_with_one_of_two_effects_restored() {
        assert_eq!(
            completed_lease_rollback(2, 1, 0, 1, 1),
            ActuatorDecisionOutcome::Failed
        );
        assert_eq!(
            completed_lease_rollback(2, 2, 1, 1, 1),
            ActuatorDecisionOutcome::Failed
        );
        assert_eq!(
            completed_lease_rollback(2, 2, 0, 2, 1),
            ActuatorDecisionOutcome::Failed
        );
        assert_eq!(
            completed_lease_rollback(0, 0, 0, 1, 0),
            ActuatorDecisionOutcome::NoOp
        );
        assert_eq!(
            completed_lease_rollback(2, 2, 0, 1, 1),
            ActuatorDecisionOutcome::Reverted
        );
        assert_eq!(
            completed_lease_rollback(3, 2, 0, 2, 2),
            ActuatorDecisionOutcome::Failed
        );
        assert_eq!(
            completed_canary_rollback(2, 1, 0),
            ActuatorDecisionOutcome::Failed
        );
    }

    #[test]
    fn qos_restore_parent_must_be_exact_applied_owner_decision_not_same_pid_or_correlation() {
        let issue = CanaryArmIssue {
            experiment_id: ExperimentId::new(18, 1).unwrap(),
            correlation: ProbeCorrelation(101),
            treatment: true,
            family: ActuatorFamily::InteractionQos,
            action_key: "interaction_qos:foreground@standard".into(),
            stratum_hash: 77,
            policy_version: 1,
            issued_cycle: 10,
            horizon_cycles: 30,
            opened_cycle: 10,
            expires_cycle: 250,
        };
        let broker = || {
            let mut broker = AccelerationLeaseBroker::default();
            let now = Instant::now();
            broker.active = Some(ActiveAccelerationLease {
                root_pid: 42,
                family: AccelerationFamily::General,
                members: Vec::new(),
                acquired_at: now,
                expires_at: now,
                hard_deadline: now,
                reason: InteractionReason::AppLaunch,
                ttl_band: LeaseTtlBand::Standard,
                ttl_exploratory: false,
                exploration: None,
                canary_correlation: Some(issue.correlation.ledger_correlation_id()),
                canary_issue: Some(issue.clone()),
                canary_parent_decision_id: None,
                canary_parent_conflicted: false,
                lab_issue: None,
                lab_parent_decision_id: None,
                lab_parent_conflicted: false,
            });
            broker
        };
        let applied = |target: &str, source: &str, outcome: ActuatorDecisionOutcome| {
            let event = ActuatorDecisionEvent::local(
                issue.action_key.clone(),
                target,
                10,
                outcome,
                source,
                "micro-canary treatment: acceleration attempted",
            )
            .with_correlation(issue.correlation.ledger_correlation_id())
            .with_canary_issuer(Some(issue.clone()));
            let mut ledger = DecisionLedger::new();
            let mut bus = CycleDecisionEvents::default();
            bus.push(event);
            ledger.ingest_cycle_events(&mut bus).remove(0)
        };
        for (target, source, outcome) in [
            (
                "pid:43",
                "acceleration-lease",
                ActuatorDecisionOutcome::Applied,
            ),
            (
                "pid:42",
                "actuation-broker",
                ActuatorDecisionOutcome::Applied,
            ),
            (
                "pid:42",
                "acceleration-lease",
                ActuatorDecisionOutcome::Blocked,
            ),
            (
                "pid:42",
                "acceleration-lease",
                ActuatorDecisionOutcome::NoOp,
            ),
        ] {
            let mut owner = broker();
            owner.bind_canary_applied_decisions(&[applied(target, source, outcome)]);
            assert_eq!(
                owner.active.as_ref().unwrap().canary_parent_decision_id,
                None
            );
        }
        let good = applied(
            "pid:42",
            "acceleration-lease",
            ActuatorDecisionOutcome::Applied,
        );
        let mut foreign_child = good.clone();
        foreign_child.envelope.hierarchy.parent = Some(DecisionId(good.id.0 + 999));
        let mut child_owner = broker();
        child_owner.bind_canary_applied_decisions(&[foreign_child]);
        assert_eq!(
            child_owner
                .active
                .as_ref()
                .unwrap()
                .canary_parent_decision_id,
            None,
            "a parented Applied must not become the original restoration parent"
        );
        let mut contradictory = good.clone();
        contradictory.envelope.id = DecisionId(good.id.0 + 997);
        let mut contradictory_owner = broker();
        contradictory_owner.bind_canary_applied_decisions(&[contradictory]);
        assert_eq!(
            contradictory_owner
                .active
                .as_ref()
                .unwrap()
                .canary_parent_decision_id,
            None,
            "conflicting outer and persisted envelope DecisionId cannot bind a lease"
        );
        let mut future_settled = good.clone();
        future_settled.settled_cycle = good.envelope.receipt.as_ref().unwrap().observed_cycle - 1;
        let mut wrong_time_owner = broker();
        wrong_time_owner.bind_canary_applied_decisions(&[future_settled]);
        assert!(
            wrong_time_owner
                .active
                .as_ref()
                .unwrap()
                .canary_parent_conflicted
        );
        let mut inconsistent_lifecycle = good.clone();
        inconsistent_lifecycle.envelope.lifecycle =
            apollo_engine::engine::decision_ledger::DecisionLifecycle::Failed;
        let mut wrong_lifecycle_owner = broker();
        wrong_lifecycle_owner.bind_canary_applied_decisions(&[inconsistent_lifecycle]);
        assert_eq!(
            wrong_lifecycle_owner
                .active
                .as_ref()
                .unwrap()
                .canary_parent_decision_id,
            None
        );
        let mut owner = broker();
        owner.bind_canary_applied_decisions(&[good.clone()]);
        assert_eq!(
            owner.active.as_ref().unwrap().canary_parent_decision_id,
            Some(good.id)
        );
        let mut late_conflict = good.clone();
        late_conflict.envelope.empirical_conflict = true;
        owner.bind_canary_applied_decisions(&[late_conflict]);
        assert_eq!(
            owner.active.as_ref().unwrap().canary_parent_decision_id,
            None
        );
        assert!(owner.active.as_ref().unwrap().canary_parent_conflicted);
        owner.bind_canary_applied_decisions(&[good.clone()]);
        assert_eq!(
            owner.active.as_ref().unwrap().canary_parent_decision_id,
            None,
            "an old authentic replay cannot recover a poisoned original parent"
        );
        let mut id_conflict_owner = broker();
        id_conflict_owner.bind_canary_applied_decisions(&[good.clone()]);
        let mut different_original = good.clone();
        different_original.id = DecisionId(good.id.0 + 2);
        different_original.envelope.id = different_original.id;
        id_conflict_owner.bind_canary_applied_decisions(&[different_original]);
        assert_eq!(
            id_conflict_owner
                .active
                .as_ref()
                .unwrap()
                .canary_parent_decision_id,
            None
        );
        assert!(
            id_conflict_owner
                .active
                .as_ref()
                .unwrap()
                .canary_parent_conflicted
        );
        let mut ambiguous = broker();
        let mut other_id = good.clone();
        other_id.id = DecisionId(good.id.0 + 1);
        other_id.envelope.id = other_id.id;
        ambiguous.bind_canary_applied_decisions(&[good, other_id]);
        assert_eq!(
            ambiguous.active.as_ref().unwrap().canary_parent_decision_id,
            None,
            "ambiguous same-issuer Applied cannot name a unique restore parent"
        );
    }

    #[test]
    fn canary_restoration_summary_cannot_promote_syscall_only_nice_or_unknown_readback() {
        use apollo_engine::engine::effect_ledger::{
            verified_pid_only_restore_with_readback, ReconcileDisposition,
        };
        let birth = (100, 7);
        for readback in [Some(false), None] {
            let physical = verified_pid_only_restore_with_readback(
                birth,
                || Some(birth),
                || (true, None),
                || readback,
            );
            assert_ne!(physical, ReconcileDisposition::Reverted);
            let restored = u64::from(physical == ReconcileDisposition::Reverted);
            assert_ne!(
                completed_canary_rollback(1, restored, 0),
                ActuatorDecisionOutcome::Reverted,
                "Journal may never inherit an Applied-only physical restore ACK"
            );
        }
        let verified = verified_pid_only_restore_with_readback(
            birth,
            || Some(birth),
            || (true, None),
            || Some(true),
        );
        assert_eq!(verified, ReconcileDisposition::Reverted);
        assert_eq!(
            completed_canary_rollback(2, 1, 0),
            ActuatorDecisionOutcome::Failed,
            "independently verified nice alone cannot discharge missing TaskQoS"
        );
        assert_eq!(
            completed_canary_rollback(2, 2, 0),
            ActuatorDecisionOutcome::Reverted,
            "only every original effect physically verified can close the arm"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn unverifiable_lease_member_keeps_both_ledger_backstops() {
        use apollo_engine::engine::effect_ledger::{self, AppliedEffect};
        let state = crate::daemon_process_collector::tests::test_state();
        let mut broker = AccelerationLeaseBroker::default();
        // A private child with real birth but a mismatched lease name. No syscall
        // should change its priority; dropping stdin lets it exit even on panic.
        let mut child = std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let id = ProcessIdentity::from_pid(pid).unwrap();
        let effects = [
            (AppliedEffect::Nice { pid, prior: 0 }, NICE_OWNER),
            (AppliedEffect::TaskQoS { pid }, TASK_QOS_OWNER),
        ];
        for (effect, owner) in effects {
            effect_ledger::record_global(
                effect,
                LEDGER_GRACE,
                (id.start_sec, id.start_usec),
                owner,
            );
        }
        let now = Instant::now();
        broker.active = Some(ActiveAccelerationLease {
            root_pid: pid,
            family: AccelerationFamily::General,
            members: vec![LeasedMember {
                pid,
                name: "not-the-recorded-name".into(),
                start_sec: id.start_sec,
                start_usec: id.start_usec,
                task_qos_mutated: true,
                policy_lease: None,
                prior_nice: Some(0),
            }],
            acquired_at: now,
            expires_at: now,
            hard_deadline: now,
            reason: InteractionReason::AppLaunch,
            ttl_band: LeaseTtlBand::Standard,
            ttl_exploratory: false,
            exploration: None,
            canary_correlation: None,
            canary_issue: None,
            canary_parent_decision_id: None,
            canary_parent_conflicted: false,
            lab_issue: None,
            lab_parent_decision_id: None,
            lab_parent_conflicted: false,
        });
        let events = release_acceleration_lease(&mut broker, &state, 1);
        assert_eq!(events.as_slice().len(), 2);
        assert!(events
            .as_slice()
            .iter()
            .all(|e| e.outcome == ActuatorDecisionOutcome::Blocked));
        for (effect, owner) in effects {
            assert!(effect_ledger::is_global_owner(&effect, owner));
            effect_ledger::forget_global_if_justification(&effect, owner);
        }
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    #[test]
    fn acceleration_event_preserves_side_channel_family_and_pid() {
        let event = acceleration_event(
            "interaction_qos:foreground",
            42,
            15,
            apollo_engine::engine::decision_ledger::ActuatorDecisionOutcome::Applied,
            "task QoS applied",
        );

        assert_eq!(event.proposal.action_key, "interaction_qos:foreground");
        assert_eq!(event.proposal.target, "pid:42");
        assert_eq!(event.proposal.proposed_cycle, 15);
    }

    #[test]
    fn natural_lease_event_is_exact_and_non_authoritative() {
        let event = natural_interaction_lease_event(42, LeaseTtlBand::Long, 15);

        assert_eq!(event.proposal.action_key, "interaction_qos:foreground@long");
        assert_eq!(event.proposal.target, "pid:42");
        assert_eq!(event.outcome, ActuatorDecisionOutcome::Applied);
        assert_eq!(
            event
                .proposal
                .exploration
                .as_ref()
                .map(|metadata| metadata.key.mode),
            Some(ExplorationMode::Natural)
        );
        assert!(event.attribution.grants_local_authority());

        let mut ledger = apollo_engine::engine::decision_ledger::DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(event);
        let resolved = ledger.ingest_cycle_events(&mut events);
        assert_eq!(resolved.len(), 1);
        assert!(
            !resolved[0].authority_eligible,
            "the observation marker must not become normal learning evidence"
        );
    }

    #[test]
    fn apple_owned_members_are_blocked_even_when_the_root_is_user_owned() {
        assert!(acceleration_member_is_protected("helper", true));
        assert!(acceleration_member_is_protected("WindowServer", false));
        assert!(!acceleration_member_is_protected("Editor Helper", false));
    }

    #[test]
    fn reflex_churn_counts_members_instead_of_each_effect_receipt() {
        let mut controller = AccelerationLeaseBroker::new(true, 500, "test");
        let mut events = CycleDecisionEvents::default();
        events.push(acceleration_member_event(
            42,
            "Editor",
            AccelerationMemberEffect::TaskQos,
            1,
            ActuatorDecisionOutcome::Applied,
            "task qos",
        ));
        events.push(acceleration_member_event(
            42,
            "Editor",
            AccelerationMemberEffect::Nice,
            1,
            ActuatorDecisionOutcome::Applied,
            "nice",
        ));
        events.push(acceleration_member_event(
            42,
            "Editor",
            AccelerationMemberEffect::TaskQos,
            1,
            ActuatorDecisionOutcome::Failed,
            "task qos unavailable; nice recovered",
        ));
        events.push(acceleration_member_event(
            43,
            "Other",
            AccelerationMemberEffect::TaskQos,
            1,
            ActuatorDecisionOutcome::Failed,
            "no fallback applied",
        ));
        events.push(acceleration_member_event(
            42,
            "Editor",
            AccelerationMemberEffect::TaskQos,
            2,
            ActuatorDecisionOutcome::Reverted,
            "task qos",
        ));
        events.push(acceleration_member_event(
            42,
            "Editor",
            AccelerationMemberEffect::Nice,
            2,
            ActuatorDecisionOutcome::Reverted,
            "nice",
        ));

        controller.record_outcomes(&events);

        assert_eq!(controller.admission.counters().applied, 2);
        assert_eq!(controller.admission.counters().reverted, 2);
        assert_eq!(controller.admission.counters().failed, 2);
        assert_eq!(controller.admission.counters().health_failures, 1);
        assert_eq!(controller.admission.counters().members_applied, 1);
        assert_eq!(controller.admission.counters().members_reverted, 1);
    }

    #[test]
    fn acceleration_member_receipts_keep_member_and_effect_identity() {
        let qos = acceleration_member_event(
            42,
            "Editor Helper",
            AccelerationMemberEffect::TaskQos,
            15,
            ActuatorDecisionOutcome::Applied,
            "task QoS applied",
        );
        let nice = acceleration_member_event(
            43,
            "Compiler",
            AccelerationMemberEffect::Nice,
            15,
            ActuatorDecisionOutcome::Failed,
            "nice failed",
        );

        assert_eq!(qos.proposal.action_key, "interaction_qos:task_qos");
        assert_eq!(qos.proposal.target, "Editor Helper:pid:42");
        assert_eq!(nice.proposal.action_key, "interaction_qos:nice");
        assert_eq!(nice.proposal.target, "Compiler:pid:43");
        assert_eq!(nice.outcome, ActuatorDecisionOutcome::Failed);
    }

    #[test]
    fn applied_acceleration_events_capture_decision_time_forecasts_once_per_action() {
        let mut events = CycleDecisionEvents::default();
        events.push(acceleration_member_event(
            42,
            "Editor",
            AccelerationMemberEffect::Nice,
            15,
            ActuatorDecisionOutcome::Applied,
            "nice applied",
        ));
        events.push(acceleration_member_event(
            43,
            "Editor Helper",
            AccelerationMemberEffect::Nice,
            15,
            ActuatorDecisionOutcome::Applied,
            "nice applied",
        ));
        events.push(acceleration_event(
            "interaction_qos:foreground",
            42,
            15,
            ActuatorDecisionOutcome::Blocked,
            "blocked",
        ));
        let mut calls = 0;

        let forecasts = capture_acceleration_forecasts(&events, |_action_key| {
            calls += 1;
            vec![apollo_engine::engine::decision_ledger::PredictionRecord {
                source: "world-model".to_string(),
                expected_utility: 0.03,
                uncertainty: 0.2,
                horizon_cycles: 30,
                ..Default::default()
            }]
        });
        let attached = events.attach_predictions(&forecasts);

        assert_eq!(calls, 1);
        assert_eq!(attached, 2);
        assert!(events.as_slice()[0]
            .proposal
            .predictions
            .iter()
            .any(|prediction| prediction.source == "world-model"));
        assert!(events.as_slice()[2].proposal.predictions.is_empty());
        assert_eq!(
            forecasts.keys().next().map(String::as_str),
            Some("interaction_qos:nice")
        );
    }

    #[test]
    fn renewal_is_noop_and_authoritative_io_denial_is_vetoed() {
        assert_eq!(lease_renewal_outcome(), ActuatorDecisionOutcome::NoOp);
        assert_eq!(
            contextual_io_outcome(ContextualActionBias {
                score: -0.8,
                authoritative: true,
                model_observations: 12,
                ..ContextualActionBias::default()
            }),
            Some(ActuatorDecisionOutcome::Vetoed)
        );
        assert_eq!(contextual_io_outcome(ContextualActionBias::default()), None);
    }

    #[test]
    fn missing_crash_durable_preimage_is_not_a_model_veto() {
        assert_eq!(
            acceleration_native_veto_reason(false, false, "policy"),
            Some("policy")
        );
        assert_eq!(
            acceleration_native_veto_reason(true, false, "policy"),
            Some("exact native undo WAL unavailable")
        );
        assert_eq!(acceleration_native_veto_reason(true, true, "policy"), None);
    }

    #[test]
    fn contextual_acceleration_tuning_is_bounded_and_cannot_grant_io_authority() {
        let positive = ContextualActionBias {
            score: 1.0,
            model_observations: 20,
            authoritative: true,
            ..ContextualActionBias::default()
        };
        let negative = ContextualActionBias {
            score: -1.0,
            model_observations: 20,
            authoritative: true,
            ..ContextualActionBias::default()
        };
        let preliminary_negative = ContextualActionBias {
            authoritative: false,
            ..negative
        };

        assert_eq!(LeaseTtlBand::from_bias(positive), LeaseTtlBand::Long);
        assert_eq!(LeaseTtlBand::from_bias(negative), LeaseTtlBand::Short);
        assert_eq!(
            LeaseTtlBand::Long.ttl(InteractionReason::Input),
            Duration::from_millis(1_760)
        );
        assert_eq!(
            LeaseTtlBand::Short.ttl(InteractionReason::Input),
            Duration::from_millis(1_440)
        );
        assert!(contextual_io_release_allowed(positive));
        assert!(!contextual_io_release_allowed(negative));
        assert!(contextual_io_release_allowed(preliminary_negative));
    }

    #[test]
    fn scheduler_metadata_is_the_only_source_of_qos_arm_variation() {
        let broker = AccelerationLeaseBroker::default();
        let neutral = ContextualActionBias::default();
        for _ in 0..24 {
            assert_eq!(
                broker.preview_ttl_band(neutral, None, None),
                LeaseTtlDecision {
                    band: LeaseTtlBand::Standard,
                    exploratory: false,
                    companion_influenced: false,
                }
            );
        }
        for (arm, band) in [
            (
                apollo_engine::engine::exploration_scheduler::ExplorationArm::InteractionQosShort,
                LeaseTtlBand::Short,
            ),
            (
                apollo_engine::engine::exploration_scheduler::ExplorationArm::InteractionQosStandard,
                LeaseTtlBand::Standard,
            ),
            (
                apollo_engine::engine::exploration_scheduler::ExplorationArm::InteractionQosLong,
                LeaseTtlBand::Long,
            ),
        ] {
            assert_eq!(
                broker.preview_ttl_band(neutral, None, Some(arm)),
                LeaseTtlDecision {
                    band,
                    exploratory: true,
                    companion_influenced: false,
                }
            );
            let ttl = band.ttl(InteractionReason::AppLaunch);
            assert!((Duration::from_millis(4_500)..=Duration::from_millis(5_500)).contains(&ttl));
            assert!(ttl < MAX_CONTINUOUS_LEASE);
        }
    }

    #[test]
    fn rejected_scheduler_probe_falls_back_to_stable_ttl() {
        let broker = AccelerationLeaseBroker::default();
        let neutral = ContextualActionBias::default();
        let failed_preview = broker.preview_ttl_band(
            neutral,
            None,
            Some(apollo_engine::engine::exploration_scheduler::ExplorationArm::InteractionQosShort),
        );
        assert!(failed_preview.exploratory);
        assert_eq!(failed_preview.band, LeaseTtlBand::Short);
        assert_eq!(
            broker.preview_ttl_band(neutral, None, None),
            LeaseTtlDecision {
                band: LeaseTtlBand::Standard,
                exploratory: false,
                companion_influenced: false,
            }
        );
    }

    #[test]
    fn learned_parameter_choice_requires_separated_confidence_intervals() {
        assert_eq!(
            select_distinct_ttl_band(vec![(LeaseTtlBand::Long, 0.02, 0.04, 0.95)]),
            None
        );
        assert_eq!(
            select_distinct_ttl_band(vec![
                (LeaseTtlBand::Long, 0.03, 0.05, 0.95),
                (LeaseTtlBand::Standard, 0.02, 0.04, 0.95),
            ]),
            None
        );
        assert_eq!(
            select_distinct_ttl_band(vec![
                (LeaseTtlBand::Long, 0.05, 0.06, 0.95),
                (LeaseTtlBand::Standard, 0.01, 0.02, 0.95),
                (LeaseTtlBand::Short, -0.02, 0.0, 0.95),
            ]),
            Some(LeaseTtlBand::Long)
        );
    }

    fn entry(pid: u32, ppid: u32, name: &str, cpu: f32) -> ProcessEntry {
        ProcessEntry {
            pid,
            ppid,
            name: name.to_string(),
            cpu_usage: cpu,
            memory_bytes: 1_000_000,
        }
    }

    /// Darwin's PID_MAX is 99999, so a pid above it can never name a live
    /// process and a fixture built on one cannot collide with the host.
    ///
    /// This matters because `select_acceleration_family` is not pure: it
    /// consults the real process table through
    /// `acceleration_pid_is_apple_owned`. On a booted Mac the low range these
    /// fixtures used to occupy belongs to early system daemons — pid 401 is
    /// `loginwindow`, which is Apple-owned — so "rustc" was silently rejected
    /// as a protected member and the assertion on member count passed or
    /// failed according to what the host happened to be running. Observed
    /// 2026-08-23: failing on main, deterministic-looking, environment-bound.
    const fn fixture_pid(n: u32) -> u32 {
        900_000 + n
    }

    fn snapshot(pid: u32, name: &str, cpu: f32) -> ProcessSnapshot {
        ProcessSnapshot {
            pid,
            name: name.to_string(),
            cpu_percent: cpu,
            rss_bytes: 1_000_000,
            is_zombie: false,
            secs_since_foreground: 0,
            secs_since_user_interaction: 0,
            has_network: false,
            has_gui_window: false,
            wakeups_per_sec: 0.0,
            parent_alive: true,
            process_uptime_secs: 10,
            faults_total: 0,
            pageins_total: 0,
            is_translated: false,
            mach_port_count: 0,
            cpu_contention: None,
            is_app_bundle: false,
        }
    }

    #[test]
    fn hid_reset_emits_one_short_input_signal() {
        let fluidity = FluidityState::new();
        let mut controller = AccelerationLeaseBroker::default();

        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Idle, 8.0),
            None
        );
        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Idle, 0.2),
            Some(InteractionReason::Input)
        );
        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Idle, 0.5),
            None
        );
    }

    #[test]
    fn build_only_signals_on_starting_edge() {
        let fluidity = FluidityState::new();
        let mut controller = AccelerationLeaseBroker::default();

        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Starting, 0.0),
            Some(InteractionReason::BuildStart)
        );
        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Active, 0.1),
            None
        );
        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Finishing, 0.2),
            None
        );
    }

    #[test]
    fn launch_has_priority_over_window_and_input() {
        let mut fluidity = FluidityState::new();
        let mut controller = AccelerationLeaseBroker::default();
        controller.select_reason(&fluidity, BuildPhase::Idle, 9.0);
        fluidity.windowserver_cpu_spike = true;
        fluidity.launch_active = true;

        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Starting, 0.0),
            Some(InteractionReason::AppLaunch)
        );
    }

    #[test]
    fn sustained_launch_and_window_levels_emit_only_once() {
        let mut fluidity = FluidityState::new();
        let mut controller = AccelerationLeaseBroker::default();
        fluidity.launch_active = true;
        fluidity.windowserver_cpu_spike = true;

        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Idle, 1.0),
            Some(InteractionReason::AppLaunch)
        );
        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Idle, 1.1),
            None,
            "sustained levels are state, not fresh acceleration events"
        );

        fluidity.launch_active = false;
        fluidity.windowserver_cpu_spike = false;
        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Idle, 1.2),
            None
        );
        fluidity.windowserver_cpu_spike = true;
        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Idle, 1.3),
            Some(InteractionReason::WindowOperation)
        );
    }

    #[test]
    fn invalid_idle_sample_does_not_poison_reset_detection() {
        let fluidity = FluidityState::new();
        let mut controller = AccelerationLeaseBroker::default();
        controller.select_reason(&fluidity, BuildPhase::Idle, 7.0);

        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Idle, f64::NAN),
            None
        );
        assert_eq!(
            controller.select_reason(&fluidity, BuildPhase::Idle, 0.0),
            None
        );
    }

    #[test]
    fn chromium_selection_keeps_root_and_active_helpers_only() {
        let tree = ProcessTree::build(&[
            entry(fixture_pid(200), 1, "Google Chrome", 1.0),
            entry(
                fixture_pid(201),
                fixture_pid(200),
                "Google Chrome Helper (Renderer)",
                8.0,
            ),
            entry(
                fixture_pid(202),
                fixture_pid(200),
                "Google Chrome Helper (GPU)",
                3.0,
            ),
            entry(
                fixture_pid(203),
                fixture_pid(200),
                "Google Chrome Helper (Renderer)",
                0.0,
            ),
            entry(fixture_pid(300), 1, "Unrelated App", 90.0),
        ]);
        let snapshots = vec![
            snapshot(fixture_pid(200), "Google Chrome", 1.0),
            snapshot(fixture_pid(201), "Google Chrome Helper (Renderer)", 8.0),
            snapshot(fixture_pid(202), "Google Chrome Helper (GPU)", 3.0),
            snapshot(fixture_pid(203), "Google Chrome Helper (Renderer)", 0.0),
            snapshot(fixture_pid(300), "Unrelated App", 90.0),
        ];

        let selection = select_acceleration_family(
            fixture_pid(200),
            InteractionReason::Input,
            &tree,
            &snapshots,
        )
        .expect("foreground Chrome family");
        let pids: Vec<u32> = selection.members.iter().map(|member| member.pid).collect();

        assert_eq!(selection.family, AccelerationFamily::Chromium);
        assert!(!selection.family.allows_explicit_task_qos());
        assert_eq!(
            pids,
            vec![fixture_pid(200), fixture_pid(201), fixture_pid(202)]
        );
        assert!(
            !pids.contains(&fixture_pid(203)),
            "idle renderer stays under macOS control"
        );
        assert!(
            !pids.contains(&fixture_pid(300)),
            "unrelated process cannot enter lease"
        );
    }

    #[test]
    fn build_selection_prioritizes_compiler_and_stays_bounded() {
        let tree = ProcessTree::build(&[
            entry(fixture_pid(400), 1, "Codex", 1.0),
            entry(fixture_pid(401), fixture_pid(400), "rustc", 12.0),
            entry(fixture_pid(402), fixture_pid(400), "cargo", 6.0),
            entry(fixture_pid(403), fixture_pid(400), "clang", 4.0),
            entry(fixture_pid(404), fixture_pid(400), "worker-a", 80.0),
            entry(fixture_pid(405), fixture_pid(400), "worker-b", 70.0),
        ]);
        let snapshots = vec![
            snapshot(fixture_pid(400), "Codex", 1.0),
            snapshot(fixture_pid(401), "rustc", 12.0),
            snapshot(fixture_pid(402), "cargo", 6.0),
            snapshot(fixture_pid(403), "clang", 4.0),
            snapshot(fixture_pid(404), "worker-a", 80.0),
            snapshot(fixture_pid(405), "worker-b", 70.0),
        ];

        let target = select_build_target(&snapshots).expect("active build target");
        let selection =
            select_acceleration_family(target, InteractionReason::BuildStart, &tree, &snapshots)
                .expect("build family");
        let pids: Vec<u32> = selection.members.iter().map(|member| member.pid).collect();

        assert_eq!(selection.family, AccelerationFamily::General);
        assert!(selection.family.allows_explicit_task_qos());
        assert_eq!(
            target,
            fixture_pid(402),
            "coordinator owns the bounded build lease"
        );
        assert_eq!(selection.root_pid, fixture_pid(402));
        assert_eq!(pids.len(), 3);
        assert!(
            pids.contains(&fixture_pid(401)),
            "compiler role outranks generic workers"
        );
        assert!(
            pids.contains(&fixture_pid(402)),
            "build coordinator remains represented"
        );
        assert!(
            !pids.contains(&fixture_pid(400)),
            "protected parent is not mutated"
        );
        assert!(
            !pids.contains(&fixture_pid(404)),
            "generic workers stay out of build lease"
        );
    }

    #[test]
    fn build_resources_member_limit_bounds_selection() {
        let tree = ProcessTree::build(&[
            entry(fixture_pid(420), 1, "cargo", 5.0),
            entry(fixture_pid(421), fixture_pid(420), "rustc", 30.0),
            entry(fixture_pid(422), fixture_pid(420), "rustc", 20.0),
            entry(fixture_pid(423), fixture_pid(420), "clang", 10.0),
        ]);
        let snapshots = vec![
            snapshot(fixture_pid(420), "cargo", 5.0),
            snapshot(fixture_pid(421), "rustc", 30.0),
            snapshot(fixture_pid(422), "rustc", 20.0),
            snapshot(fixture_pid(423), "clang", 10.0),
        ];
        let target = select_build_target(&snapshots).expect("build target");

        let selection = select_acceleration_family_with_resources(
            target,
            InteractionReason::BuildStart,
            &tree,
            &snapshots,
            build_resources(BuildAccelerationMode::Open, 2),
        )
        .expect("bounded build family");

        assert_eq!(selection.members.len(), 2);
        assert!(selection
            .members
            .iter()
            .any(|member| member.name == "cargo"));
        assert!(selection
            .members
            .iter()
            .any(|member| member.pid == fixture_pid(421)));
    }

    #[test]
    fn blocked_build_resources_cannot_create_or_keep_a_build_lease() {
        let tree = ProcessTree::build(&[entry(fixture_pid(430), 1, "cargo", 10.0)]);
        let snapshots = vec![snapshot(fixture_pid(430), "cargo", 10.0)];
        let blocked = build_resources(BuildAccelerationMode::Blocked, 0);

        assert!(select_acceleration_family_with_resources(
            fixture_pid(430),
            InteractionReason::BuildStart,
            &tree,
            &snapshots,
            blocked,
        )
        .is_none());
        assert!(should_release_for_build_resources(
            Some(InteractionReason::BuildStart),
            1,
            blocked,
        ));
        assert!(!should_release_for_build_resources(
            Some(InteractionReason::AppLaunch),
            1,
            blocked,
        ));

        let limited = build_resources(BuildAccelerationMode::Limited, 1);
        assert!(should_release_for_build_resources(
            Some(InteractionReason::BuildStart),
            4,
            limited,
        ));
        assert!(!should_release_for_build_resources(
            Some(InteractionReason::BuildStart),
            1,
            limited,
        ));
    }

    #[test]
    fn protected_and_system_roots_never_receive_a_lease() {
        let protected_tree = ProcessTree::build(&[entry(500, 1, "WindowServer", 40.0)]);
        let protected_snapshots = vec![snapshot(500, "WindowServer", 40.0)];
        assert!(select_acceleration_family(
            500,
            InteractionReason::Input,
            &protected_tree,
            &protected_snapshots,
        )
        .is_none());

        let launchd_tree = ProcessTree::build(&[entry(1, 0, "launchd", 1.0)]);
        let launchd_snapshots = vec![snapshot(1, "launchd", 1.0)];
        assert!(select_acceleration_family(
            1,
            InteractionReason::Input,
            &launchd_tree,
            &launchd_snapshots,
        )
        .is_none());
    }

    #[test]
    fn bounded_top_k_has_deterministic_tie_breaking() {
        let mut selected = Vec::new();
        for pid in [9, 2, 7, 4, 1, 8] {
            insert_bounded_candidate(
                &mut selected,
                AccelerationCandidate {
                    pid,
                    name: format!("p{pid}"),
                    score: 10.0,
                },
            );
        }
        let pids: Vec<u32> = selected.iter().map(|member| member.pid).collect();
        assert_eq!(pids, vec![1, 2, 4, 7]);
    }

    #[test]
    fn bounded_top_k_deduplicates_pid_and_keeps_best_sample() {
        let mut selected = Vec::new();
        insert_bounded_candidate(
            &mut selected,
            AccelerationCandidate {
                pid: 42,
                name: "first".to_string(),
                score: 1.0,
            },
        );
        insert_bounded_candidate(
            &mut selected,
            AccelerationCandidate {
                pid: 42,
                name: "newer".to_string(),
                score: 2.0,
            },
        );

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "newer");
    }

    #[test]
    fn event_ttls_fit_inside_the_continuous_budget() {
        for reason in [
            InteractionReason::Input,
            InteractionReason::WindowOperation,
            InteractionReason::BuildStart,
            InteractionReason::AppLaunch,
        ] {
            assert!(reason.ttl() <= MAX_CONTINUOUS_LEASE);
            assert!(reason.ttl() <= Duration::from_secs(5));
        }
        assert!(LEASE_COOLDOWN < MAX_CONTINUOUS_LEASE);
    }

    #[test]
    fn nice_fallback_is_mild_and_never_overwrites_existing_boost() {
        assert_eq!(LEASE_NICE, -2);
        assert_eq!(nice_fallback_target(0), Some(-2));
        assert_eq!(nice_fallback_target(10), Some(-2));
        assert_eq!(nice_fallback_target(-1), None);
        assert_eq!(nice_fallback_target(-10), None);
    }

    #[test]
    fn new_nice_writes_require_durable_saga_authorization() {
        let production = include_str!("daemon_cycle_tail.rs")
            .split("mod tests {")
            .next()
            .expect("cycle tail production source");
        let apply = production
            .split("} else if !lane_admission.nice {")
            .nth(1)
            .expect("nice admission branch")
            .split("nice_fallbacks = nice_fallbacks.saturating_add")
            .next()
            .expect("nice apply ends before the fallback counter");
        assert!(apply.contains("durable-saga-nice-authorization-required"));
        assert!(
            !apply.contains("write_nice") && !apply.contains("setpriority"),
            "a new nice write must not run without a saga permit"
        );
        assert!(
            production.contains("let restored = write_nice(member.pid, prior);"),
            "lease end must still restore a nice value this producer owns"
        );
    }
}

/// Drain only after Persist and finish_stage_cycle, under the existing
/// end-of-cycle lock. Earlier drains mixed two cycles and lost the first mean.
pub(super) fn publish_completed_stages(
    metrics: &mut apollo_engine::engine::types::RuntimeMetrics,
    lf: &apollo_engine::engine::lse_counters::LockFreeMetrics,
) {
    let sc_window = lf.drain_stage_count_window();
    let to_avg_ms = |total_window: u64| -> f64 {
        if sc_window > 0 {
            (total_window as f64 / sc_window as f64) / 1_000_000.0
        } else {
            0.0
        }
    };
    let ns_to_ms = |ns: u64| -> f64 { ns as f64 / 1_000_000.0 };
    metrics.stage_sense_avg_ms = to_avg_ms(lf.drain_stage_total_ns(CycleStage::Sense));
    metrics.stage_sense_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::Sense));
    metrics.stage_reason_avg_ms = to_avg_ms(lf.drain_stage_total_ns(CycleStage::Reason));
    metrics.stage_reason_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::Reason));
    metrics.stage_execute_avg_ms = to_avg_ms(lf.drain_stage_total_ns(CycleStage::Execute));
    metrics.stage_execute_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::Execute));
    metrics.stage_learn_avg_ms = to_avg_ms(lf.drain_stage_total_ns(CycleStage::Learn));
    metrics.stage_learn_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::Learn));
    metrics.stage_persist_avg_ms = to_avg_ms(lf.drain_stage_total_ns(CycleStage::Persist));
    metrics.stage_persist_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::Persist));
    let saga_cost = apollo_engine::engine::decision_ledger::last_saga_persist_cost();
    metrics.saga_persist_normalize_ms = ns_to_ms(saga_cost.normalize_ns);
    metrics.saga_persist_encode_ms = ns_to_ms(saga_cost.encode_ns);
    metrics.saga_persist_verify_ms = ns_to_ms(saga_cost.verify_ns);
    metrics.saga_persist_disk_auth_ms = ns_to_ms(saga_cost.disk_auth_ns);
    metrics.saga_persist_hmac_ms = ns_to_ms(saga_cost.hmac_ns);
    metrics.saga_persist_write_sync_ms = ns_to_ms(saga_cost.write_sync_ns);
    metrics.saga_persist_body_bytes = saga_cost.body_bytes;
    metrics.saga_persist_reused_proof = saga_cost.reused_proof;
    metrics.saga_persist_rewrote = saga_cost.rewrote;
    // REASON sub-stages (Phase 0c).
    metrics.stage_reason_signal_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonSignalTick));
    metrics.stage_reason_signal_max_ms =
        ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonSignalTick));
    metrics.stage_reason_neuro_avg_ms = to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonNeuro));
    metrics.stage_reason_neuro_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonNeuro));
    metrics.stage_reason_decide_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonDecide));
    metrics.stage_reason_decide_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonDecide));
    metrics.stage_reason_usercontext_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonUserContext));
    metrics.stage_reason_usercontext_max_ms =
        ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonUserContext));
    metrics.stage_reason_holtwinters_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonHoltWinters));
    metrics.stage_reason_holtwinters_max_ms =
        ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonHoltWinters));
    metrics.stage_reason_pagereclaim_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonPageReclaim));
    metrics.stage_reason_pagereclaim_max_ms =
        ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonPageReclaim));
    metrics.stage_reason_chromium_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonChromium));
    metrics.stage_reason_chromium_max_ms =
        ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonChromium));
    metrics.stage_reason_enrich_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonEnrich));
    metrics.stage_reason_enrich_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonEnrich));
    // Additive instrumentation (2026-06-23): untimed enrich→decide ops.
    metrics.stage_reason_procscan_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonProcScan));
    metrics.stage_reason_procscan_max_ms =
        ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonProcScan));
    metrics.stage_reason_rusage_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonRusage));
    metrics.stage_reason_rusage_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonRusage));
    metrics.stage_reason_signalintel_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::ReasonSignalIntel));
    metrics.stage_reason_signalintel_max_ms =
        ns_to_ms(lf.drain_stage_max_ns(CycleStage::ReasonSignalIntel));
    metrics.stage_learn_saga_persist_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::LearnSagaPersist));
    metrics.stage_learn_saga_persist_max_ms =
        ns_to_ms(lf.drain_stage_max_ns(CycleStage::LearnSagaPersist));
    metrics.stage_learn_tick_avg_ms = to_avg_ms(lf.drain_stage_total_ns(CycleStage::LearnTick));
    metrics.stage_learn_tick_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::LearnTick));
    metrics.stage_learn_neuro_avg_ms = to_avg_ms(lf.drain_stage_total_ns(CycleStage::LearnNeuro));
    metrics.stage_learn_neuro_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::LearnNeuro));
    metrics.stage_learn_metrics_avg_ms =
        to_avg_ms(lf.drain_stage_total_ns(CycleStage::LearnMetrics));
    metrics.stage_learn_metrics_max_ms = ns_to_ms(lf.drain_stage_max_ns(CycleStage::LearnMetrics));
}

/// Context bundle for [`wire_enriched_telemetry`].
///
/// Grouped because the function mutates ~20 fields of `RuntimeMetrics`
/// under a single `state.metrics` lock guard.
pub struct EnrichedTelemetryInputs<'a> {
    /// How long this daemon process has been looping. Published as a metric
    /// and attached to every stall record so the log becomes a time series.
    pub daemon_uptime: Duration,
    pub snapshot: &'a SystemSnapshot,
    pub swap_forecast: &'a SwapForecast,
    pub fluidity_state: &'a FluidityState,
    pub overflow_thresholds: &'a OverflowThresholds,
    pub behavior_interactive_pids: &'a HashSet<u32>,
    pub cog_decision: &'a CognitiveDecision,
    pub cognitive_state: &'a CognitiveState,
    pub lctx: &'a LearningContext<'a>,
    pub causal_qos_upgrades_cycle: u32,
    pub thermal_predicted_throttle: u8,
    pub thermal_seconds_to_throttle: Option<i32>,
    pub thermal_trend_predicted: &'a str,
    /// Number of recent foreground coalitions in the active envelope
    /// (Sprint Coalition 2026-05-10). 0 when nothing is foreground;
    /// 1-3 in steady-state app-switching.
    pub active_coalitions_count: u32,
    /// Lock-free metrics for Phase 0 lock-decomp instrumentation.
    pub lf_metrics: &'a apollo_engine::engine::lse_counters::LockFreeMetrics,
    /// Phase 1.5a (MLP router unblock, 2026-06-27): per-cycle telemetry
    /// archive inputs. None disables the archive for this cycle.
    /// The snapshot append runs AFTER all `m.metrics` assignments in
    /// [`wire_enriched_telemetry`] so the line reflects the same state the
    /// rest of the cycle saw (atomic with the rest of cycle_tail).
    pub metrics_history: Option<MetricsHistoryInputs<'a>>,
}

/// Phase 1.5a per-cycle archive inputs (forwarded to
/// [`apollo_engine::engine::daemon_metrics_history::append_history_snapshot`]).
///
/// `causal_subsystem_debias` is precomputed by the caller
/// (`cognitive_state.meta_cognition.subsystem_debias_multiplier(CausalGraph)`)
/// to keep the archive writer free of MetaCognition dep so it can be unit
/// tested without a live cognitive stack.
pub struct MetricsHistoryInputs<'a> {
    pub writer: &'a mut apollo_engine::engine::daemon_metrics_history::MetricsHistoryWriter,
    pub cycle: u64,
    pub world_model: &'a apollo_engine::engine::world_model::WorldModel,
    pub drift_detector: &'a apollo_engine::engine::nars_belief::DriftDetector,
    pub learnable_params: &'a apollo_engine::engine::learned_state::LearnableParams,
    pub causal_subsystem_debias: f32,
}

/// Everything a stall record needs to be placed in time.
///
/// `stall_candidate_F2` logged `held_max_us` and nothing else. With no cycle
/// and no uptime, 6609 log lines could not answer the one question the
/// operator asked — "does this get worse the longer it runs?" — and the only
/// way to attempt it was to bucket the whole log, which spans two months and
/// 261 restarts and therefore measures code churn rather than aging.
///
/// Deriving the two fields here keeps them out of the `tracing::warn!` call
/// and makes the saturation behaviour testable without a running daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StallContext {
    pub cycle: u64,
    pub uptime_secs: u64,
    pub held_max_us: u64,
}

/// Threshold above which a lock hold is worth a log line. Unchanged from the
/// original inline `> 5000`.
pub const STALL_WARN_HELD_US: u64 = 5_000;

impl StallContext {
    pub fn new(cycle: u64, uptime: Duration, held_max_us: u64) -> Self {
        Self {
            cycle,
            // A monotonic Instant cannot go backwards, but the value still
            // has to survive a machine that has been up for years without
            // wrapping into something meaningless.
            uptime_secs: uptime.as_secs(),
            held_max_us,
        }
    }

    pub fn should_warn(self) -> bool {
        self.held_max_us > STALL_WARN_HELD_US
    }
}

/// Sum RSS (MB) of all currently-frozen PIDs by walking the sysinfo
/// process table.
///
/// CRITICAL — keep this OUTSIDE the metrics god-lock.
///
/// Phase-1 instrumentation (commit 126e44c) captured `stall_candidate_F2`
/// firing 55 times across ~2h with `metrics_lock_held_max_us` peaking
/// at 30ms — a 50x amplification over the steady-state ~559us average.
/// Root cause: `sysinfo::System::process(pid)` locates a PID in O(N)
/// over the ~400-entry process table; doing this N times for N frozen
/// PIDs while holding `state.metrics` blocked every other telemetry
/// consumer (publishers, TUI, audit drain) for the duration.
///
/// Per the project's Lock Scope Minimization rule
/// (`~/.claude/skills/apollo-evolve/references/rust-systems-patterns.md`)
/// never hold a mutex across I/O. Sysinfo lookups are in-memory but
/// O(N) per call — the rule applies even though there is no syscall.
///
/// Brief `state.frozen_state` lock is acquired and released BEFORE the
/// sysinfo walk — no mutex nesting, no I/O under any lock. The cloned
/// `HashMap<u32, _>` is the only data crossing a lock boundary.
///
/// Phase-2a (2026-06-27): the result is passed into
/// [`wire_enriched_telemetry`] as a precomputed `f64`, so the metrics
/// lock is held only for the field-assignment + counter-drain. See
/// `/Users/eduardocortez/hardening-audit-2026-06-24/main-loop-stall-candidates.md`
/// (F2 MED-HIGH).
pub fn compute_frozen_ram_mb(state: &SharedState, collector: &SystemCollector) -> f64 {
    let frozen_pids = state.frozen_state.lock_recover().clone();
    let sys = collector.system();
    sum_frozen_ram_mb(&frozen_pids, sys)
}

/// Pure, testable sum of frozen-process RSS in MiB.
///
/// Extracted so the Lock-Scope-Minimization refactor (compute_frozen_ram_mb)
/// has a unit-testable pure core: callers pass the already-cloned PIDs map
/// and a `&sysinfo::System` reference; this function does the O(N) walk only.
///
/// Bit-equivalent to the inlined formula the cycle_tail function used before
/// the split: `filter_map(sys.process) | map(.memory()/1MiB) | sum | .max(0)`.
/// The unit test in the same file (`tests` module at the bottom) verifies
/// this equivalence against hand-computed expected values, including empty
/// input, missing PIDs, and negative-result clamping.
fn sum_frozen_ram_mb<V>(frozen_pids: &HashMap<u32, V>, sys: &sysinfo::System) -> f64 {
    frozen_pids
        .keys()
        .filter_map(|pid| sys.process(sysinfo::Pid::from_u32(*pid)))
        .map(|p| p.memory() as f64 / (1024.0 * 1024.0))
        .sum::<f64>()
        .max(0.0)
}

#[inline]
fn ns_to_ceil_us(ns: u64) -> u64 {
    ns.div_ceil(1_000)
}

/// Wire enriched telemetry + UCHS neurocognitive metrics into
/// `RuntimeMetrics` under a single `state.metrics` lock guard.
///
/// Fields written here can only be computed in the main loop where
/// `swap_forecast`, `sys`, and per-cycle cognitive state are in scope.
///
/// Pre-conditions:
/// - `fluidity_state.windowserver_cpu_ema` has been updated this cycle
///   (via `fluidity_state.observe()` inside the proc-snapshot block).
/// - `cog_decision` is this cycle's fresh neurocognitive decision.
/// - `run_neurocognitive_tick` has already mutated `cognitive_state`.
/// - `frozen_ram_mb` has been precomputed by [`compute_frozen_ram_mb`]
///   BEFORE the lock is acquired (see that fn's doc for the why).
///
/// Post-conditions:
/// - `state.metrics.metrics.*` has ~20 fields refreshed.
/// - `state.frozen_state` is NOT touched here — the caller pre-snapshotted
///   it into `frozen_ram_mb`.
pub fn wire_enriched_telemetry(
    state: &SharedState,
    frozen_ram_mb: f64,
    inputs: &mut EnrichedTelemetryInputs<'_>,
) {
    let mut m = state.metrics.lock_recover();
    // SwapTrend — previously computed but never exposed.
    m.metrics.swap_trend = format!("{:?}", inputs.swap_forecast.swap_trend);
    // WindowServer CPU — use EMA from FluidityState (already computed
    // each cycle in the proc_snaps block). More stable than raw sample.
    m.metrics.windowserver_cpu_pct = inputs.fluidity_state.windowserver_cpu_ema;
    // Occupancy, not relieved compressor_pressure: relief can zero the
    // actuation signal while the compressor still holds hundreds of MB.
    m.metrics.compressed_memory_ratio = inputs
        .snapshot
        .pressure
        .compressor_occupancy
        .clamp(0.0, 1.0);
    // Frozen RAM: precomputed by the caller via `compute_frozen_ram_mb`
    // BEFORE this lock was taken. Under pressure, walking the sysinfo
    // process table for ~N frozen PIDs scaled to 30ms (Phase-1 F2 trace)
    // — keeping it out of the metrics god-lock is the Phase-2a fix.
    m.metrics.frozen_ram_mb = frozen_ram_mb;
    // cycles_high_pressure — consecutive cycles above bg_pressure.
    let bg_threshold = inputs.overflow_thresholds.bg_pressure;
    if inputs.snapshot.pressure.memory_pressure > bg_threshold {
        m.metrics.cycles_high_pressure = m.metrics.cycles_high_pressure.saturating_add(1);
    } else {
        m.metrics.cycles_high_pressure = 0;
    }
    // behavior_interactive_pid_count — how many PIDs learned dynamically.
    m.metrics.behavior_interactive_pid_count = inputs.behavior_interactive_pids.len();
    // The effective threshold already includes the RL offset and final floors.
    m.metrics.rl_threshold_current = bg_threshold;
    // ── UCHS / Neurocognitive metrics (8 cognitive modules) ──────────
    m.metrics.uchs_composite = inputs.cog_decision.uchs_composite;
    m.metrics.uchs_grade = inputs.cognitive_state.health.grade.clone();
    m.metrics.uchs_recovery_mode = inputs.cognitive_state.health.recovery_mode;
    m.metrics.epistemic_uncertainty = inputs.cognitive_state.epistemic.composite;
    m.metrics.epistemic_level = inputs.cognitive_state.epistemic.level_label().to_string();
    // Sprint Coalition 2026-05-10 metrics — guard-tower over-protection
    // signal (6th component of epistemic composite) + active-coalition
    // envelope size. Surfaces whether the new layered protection from
    // commits a381c6b..1ab6bdb is actually firing in production.
    m.metrics.guard_overprotection = inputs.cognitive_state.epistemic.guard_overprotection;
    m.metrics.active_coalitions_count = inputs.active_coalitions_count;
    // Phase 0 lock-decomp baseline (2026-05-10). Average and max use the
    // same publish window; mixing a lifetime average with an interval max
    // can produce avg > max and misdiagnose contention.
    let lf = inputs.lf_metrics;
    let ((wc, ws, wm), (hc, hs, hm)) = lf.drain_metrics_lock_window_ns();
    m.metrics.metrics_lock_wait_avg_us = if wc > 0 {
        (ws as f64 / wc as f64) / 1000.0
    } else {
        0.0
    };
    m.metrics.metrics_lock_wait_max_us = ns_to_ceil_us(wm);
    m.metrics.metrics_lock_held_avg_us = if hc > 0 {
        (hs as f64 / hc as f64) / 1000.0
    } else {
        0.0
    };
    m.metrics.metrics_lock_held_max_us = ns_to_ceil_us(hm);
    m.metrics.meta_confidence = inputs.cognitive_state.meta_cognition.meta_confidence;
    m.metrics.meta_total_observations = inputs.cognitive_state.meta_cognition.total_observations();
    m.metrics.meta_calibrated_subsystems = inputs
        .cognitive_state
        .meta_cognition
        .calibrated_subsystems() as u64;
    m.metrics.meta_calibration_ready = inputs.cognitive_state.meta_cognition.calibration_ready();
    m.metrics.humble_mode = inputs.cog_decision.humble_mode;
    m.metrics.adversarial_pass_rate =
        inputs.cognitive_state.adversarial.lifetime_pass_rate() as f32;
    m.metrics.adversarial_safety_alert = inputs.cog_decision.safety_alert;
    m.metrics.cognitive_snr = inputs.cognitive_state.reward_bus.signal_to_noise();
    m.metrics.self_eval_quality = inputs.cognitive_state.self_evaluator.evaluator_trust();
    m.metrics.reptile_cached_workloads = inputs.cognitive_state.reptile.cached_workloads();
    m.metrics.drift_early_warning = inputs.lctx.outcome_tracker.drift_detector.early_warning();
    m.metrics.adaptive_depth = inputs.cognitive_state.adaptive.depth().as_str().to_string();
    m.metrics.adaptive_deficient_engine = inputs
        .cognitive_state
        .adaptive
        .diagnosis()
        .deficient
        .clone()
        .unwrap_or_default();
    m.metrics.adaptive_strategy = inputs
        .cognitive_state
        .adaptive
        .diagnosis()
        .strategy
        .as_str()
        .to_string();
    m.metrics.adaptive_knowledge_units = inputs.cognitive_state.adaptive.knowledge_units() as u64;
    m.metrics.adaptive_quarantined = inputs.cognitive_state.adaptive.quarantined();
    m.metrics.adaptive_exogenous_rejects = inputs.cognitive_state.adaptive.exogenous_rejects();
    m.metrics.adaptive_curriculum_regime = inputs
        .cognitive_state
        .adaptive
        .curriculum_regime()
        .unwrap_or(0);
    m.metrics.adaptive_prediction_error = inputs.cognitive_state.adaptive.prediction_error_ema();
    m.metrics.adaptive_layout = inputs
        .cognitive_state
        .adaptive
        .layout()
        .as_str()
        .to_string();
    m.metrics.adaptive_curriculum_collecting = inputs.cognitive_state.adaptive.curriculum_active();
    // Causal QoS upgrades this cycle (FreezeProcess → ThrottleProcess).
    m.metrics.causal_qos_upgrades_cycle = inputs.causal_qos_upgrades_cycle;
    // Predictive thermal state from ThermalManager (previously discarded).
    // seconds_to_throttle: null = no forecast, 0 = throttling now, >0 = seconds of headroom.
    m.metrics.thermal_predicted_throttle = inputs.thermal_predicted_throttle;
    m.metrics.thermal_seconds_to_throttle = inputs.thermal_seconds_to_throttle;
    m.metrics.thermal_trend_predicted = inputs.thermal_trend_predicted.to_string();
    // Phase-1 stall-candidate F2 (audit 2026-06-24): the original sysinfo
    // walk is now outside this lock. Later spikes exposed two remaining
    // amplifiers below: cloning all RuntimeMetrics and logging the warning
    // before releasing the guard. The compact snapshot + post-unlock warning
    // keep this threshold useful without contributing to it. [F2 MED-HIGH] per
    // /Users/eduardocortez/hardening-audit-2026-06-24/main-loop-stall-candidates.md
    //
    // Capture for post-unlock logging. Emitting the warning while holding the
    // very lock it diagnoses can amplify one slow acquisition into another.
    m.metrics.daemon_uptime_secs = inputs.daemon_uptime.as_secs();
    let stall = StallContext::new(
        m.metrics.cycles,
        inputs.daemon_uptime,
        m.metrics.metrics_lock_held_max_us,
    );

    // ── Phase 1.5a per-cycle telemetry archive (2026-06-27) ──────────────
    // Append a JSONL line to /var/lib/apollo/runtime_metrics_history.jsonl
    // AFTER all m.metrics assignments above. The 16-d feature vector is
    // built from the freshly-stored RuntimeMetrics + the caller's
    // world_model / drift_detector / learnable_params. Failure is
    // best-effort: log + return Err (the caller decides). Cycle is never
    // blocked — `append_history_snapshot` does its own fsync budget and
    // bails out on I/O error without panicking. Unblocks the MLP router
    // PR (Phase 1 CV collapsed to majority-class baseline because
    // runtime_metrics.json is a single snapshot, not a time series).
    // ponytail: minimum that works, no decision-path mutation.
    //
    // Prepare only the compact 16-d history payload while the snapshot is
    // consistent. Cloning all of RuntimeMetrics here copied large vectors and
    // strings under the global lock even though the archive never uses them.
    let prepared_history = inputs.metrics_history.as_ref().map(|mh| {
        apollo_engine::engine::daemon_metrics_history::prepare_history_snapshot(
            &m.metrics,
            mh.causal_subsystem_debias,
            mh.world_model,
            mh.drift_detector,
            mh.learnable_params,
        )
    });
    drop(m); // release the metrics lock before any I/O (Lock Scope Minimization)

    if stall.should_warn() {
        // `cycle` and `uptime_secs` are the whole point: without them a stall
        // line cannot be placed against process age, and the log spans months
        // and hundreds of restarts.
        tracing::warn!(
            target: "apollo.stall_candidate",
            held_max_us = stall.held_max_us,
            cycle = stall.cycle,
            uptime_secs = stall.uptime_secs,
            "stall_candidate_F2: metrics lock held >5ms this cycle"
        );
    }

    if let (Some(mh), Some(snapshot)) = (inputs.metrics_history.as_mut(), prepared_history.as_ref())
    {
        if let Err(e) = mh.writer.append(mh.cycle, snapshot) {
            // Mirror the append_failure path inside append_history_snapshot:
            // the function has ALREADY bumped FAILED_WRITES + emitted warn.
            // Surface here only for diagnosability; cycle continues.
            tracing::debug!(
                target: "apollo.metrics_history",
                cycle = mh.cycle,
                error = %e,
                "cycle_tail: metrics_history append surfaced Err (already counted)"
            );
        }
    }
}

/// Context bundle for [`run_periodic_stage`].
///
/// A thin wrapper over [`PeriodicContext`]'s owned (non-`lctx`) fields —
/// keeps the main-loop call-site from re-listing every path and counter.
pub struct PeriodicStageInputs<'a> {
    pub cycle_count: u64,
    pub current_pressure: f64,
    pub workload_mode: &'a str,
    pub skills_path: &'a Path,
    pub hop_groups_path: &'a Path,
    pub signal_intel_path: &'a Path,
    pub learned_state_path: &'a Path,
    pub persist_generations: u32,
    pub last_restore_quality: Option<f64>,
    pub pending_trial_skill: Option<(String, f64)>,
}

/// Run the periodic maintenance stage (% 100 / % 500 / % 7200 gates).
///
/// Delegates to [`run_periodic`] with a freshly-constructed
/// [`PeriodicContext`]. The % 500 GC (experience compression, weight
/// prune, skill GC + persist) runs here; the % 100 persist and
/// rule-induction remain inline in main.rs above this call (they need
/// SharedState access); the % 7200 hourly GC also remains inline
/// (binary-local types: `cache_warmer`, `io_shaper`,
/// `temporal_predictor`).
///
/// Side effect: persists `optimization_skills.json` when the % 500
/// gate fires and new GC work occurred.
pub fn run_periodic_stage<'a>(
    inputs: PeriodicStageInputs<'a>,
    lctx: &mut LearningContext<'a>,
) -> PeriodicResult {
    let mut pctx = PeriodicContext {
        cycle_count: inputs.cycle_count,
        current_pressure: inputs.current_pressure,
        workload_mode: inputs.workload_mode,
        skills_path: inputs.skills_path,
        hop_groups_path: inputs.hop_groups_path,
        signal_intel_path: inputs.signal_intel_path,
        learned_state_path: inputs.learned_state_path,
        persist_generations: inputs.persist_generations,
        last_restore_quality: inputs.last_restore_quality,
        pending_trial_skill: inputs.pending_trial_skill,
        lctx,
    };
    run_periodic(&mut pctx)
}

/// S10 consumer: drain expired effect-decay observations, re-read each
/// observable, bump `effect_decay_detected_total` on disagreement.
///
/// Called once per main-loop cycle from the daemon tail. Bounded by
/// RING_CAP=64 (effect_decay module-level constant).
///
/// Wake-grace: callers MUST pass a `seconds_since_wake` value > 30
/// (or skip the call entirely) since immediately after wake the
/// kernel may not have reapplied tier hints — false-positive
/// disagreements would inflate the counter. The daemon's wake
/// tracking is in main.rs; this function trusts the caller.
///
/// FIX-3 wire (2026-06-07): forwards the observation into
/// `report_disagreement_with` so hard-protected disagreements feed
/// the 5-minute sliding window, then consults
/// `poke_rollback_guard_via_decay` once per cycle. When the window
/// crosses `HARD_PROTECTED_DECAY_THRESHOLD` and the rollback guard
/// has eligible shifts + no active cooldown, this is the path that
/// auto-reverts `zone_alpha` / `rl_pressure_bands[2]` to their
/// pre-shift values. Without this caller, the wire was dormant —
/// `poke_rollback_guard_via_decay` had zero invocations in the daemon.
fn read_effect_observation(
    kind: apollo_engine::engine::effect_decay::ObsKind,
    pid: u32,
    key: Option<&str>,
) -> Option<i64> {
    use apollo_engine::engine::effect_decay::ObsKind;

    match kind {
        ObsKind::JetsamTier => {
            apollo_engine::engine::jetsam_control::get_priority(pid).map(|value| value as i64)
        }
        ObsKind::Sysctl => key
            .and_then(apollo_engine::engine::sysctl_direct::read_numeric)
            .map(|value| value.value),
        ObsKind::MachPolicy => None,
    }
}

pub fn drain_effect_decay(
    state: &SharedState,
    lp: &mut apollo_engine::engine::learned_state::LearnableParams,
) {
    let expired = {
        let mut w = state.effect_decay.lock_recover();
        w.drain_expired(std::time::Instant::now())
    };
    if expired.is_empty() {
        // Still consult the rollback guard — a previously-recorded
        // hard-protected disagreement window may have just crossed the
        // threshold even on a cycle with no new expirations.
        let (hp_count, hp_pids) = {
            let mut w = state.effect_decay.lock_recover();
            let now = std::time::Instant::now();
            (
                w.hard_protected_decay_count_5min(now),
                w.hard_protected_decay_pids(now),
            )
        };
        apollo_engine::engine::learned_state::poke_rollback_guard_via_decay(lp, hp_count, &hp_pids);
        return;
    }
    {
        let mut watchdog = state.effect_decay.lock_recover();
        for obs in expired {
            use apollo_engine::engine::effect_decay::ObsKind;
            // FIX-3-v2 (Round 3, Option B): MachPolicy attempts on
            // hard-protected processes ARE the disagreement signal — Apollo
            // trying to mutate a Chromium-protected process under pressure is
            // itself anomalous; no Mach FFI re-read needed.
            //
            // Round-4 (2026-06-07): route through `record_hp_mach_attempt`
            // (NOT report_disagreement_with) so the HP MachPolicy path bumps
            // its dedicated counter `effect_decay_hp_mach_attempts_total`,
            // leaving `effect_decay_detected_total` reserved for the
            // Jetsam/Sysctl re-read-disagreement baseline 27. Without the
            // split, baseline comparisons in metrics_to_watch are invalidated
            // because the same counter would mix two distinct signals.
            if matches!(obs.kind, ObsKind::MachPolicy) {
                if obs.hard_protected {
                    watchdog.record_hp_mach_attempt(&obs);
                }
                // Non-hard-protected MachPolicy: producer-side re-read
                // deferred — see banner. Skip.
                continue;
            }
            if matches!(obs.kind, ObsKind::JetsamTier)
                && !obs.can_read_process(ProcessIdentity::birth_for_pid(obs.pid))
            {
                continue;
            }
            let live = read_effect_observation(obs.kind, obs.pid, obs.key.as_deref());
            if let Some(actual) = live {
                if actual != obs.value_post {
                    watchdog.report_disagreement_with(&obs);
                }
            }
        }
    }
    // FIX-3 wire: consult the rollback guard once per cycle AFTER the
    // drain loop has updated the hard-protected sliding window. The
    // watchdog borrow is released above so we can re-lock it here for
    // the count/pids snapshot without deadlock.
    let (hp_count, hp_pids) = {
        let mut w = state.effect_decay.lock_recover();
        let now = std::time::Instant::now();
        (
            w.hard_protected_decay_count_5min(now),
            w.hard_protected_decay_pids(now),
        )
    };
    apollo_engine::engine::learned_state::poke_rollback_guard_via_decay(lp, hp_count, &hp_pids);
}

#[cfg(test)]
mod tests {
    #[test]
    fn pass21_acceleration_lease_cannot_ignore_checkpointed_old_pid_undo() {
        use super::acceleration_native_slot_conflict;
        use apollo_engine::engine::effect_ledger::{AppliedEffect, EffectLedger};
        use std::time::Duration;
        let pid = 8_018_111;
        let prior = (56_021, 5);
        let recycled = (56_022, 5);
        for effect in [
            AppliedEffect::TaskQoS { pid },
            AppliedEffect::Nice { pid, prior: 4 },
        ] {
            let mut ledger = EffectLedger::new();
            ledger.record(
                effect,
                Duration::from_secs(22),
                prior,
                "acceleration lease: nice fallback",
            );
            let (restored, stats) = EffectLedger::restore(ledger.persisted());
            assert_eq!(stats.restored, 1);
            assert!(
                acceleration_native_slot_conflict(&effect, recycled, false, |slots, birth| {
                    restored.actuator_slots_admit_birth(slots, birth)
                }),
                "birth-B cannot call XNU while birth-A owns a replayed rollback"
            );
            assert!(
                !acceleration_native_slot_conflict(&effect, recycled, false, |slots, birth| {
                    EffectLedger::new().actuator_slots_admit_birth(slots, birth)
                }),
                "an empty physical slot stays available"
            );
            assert!(
                acceleration_native_slot_conflict(&effect, prior, true, |slots, birth| {
                    restored.actuator_slots_admit_birth(slots, birth)
                }),
                "live prior owner is still a conflict for a second acceleration lease"
            );
            assert_eq!(restored.len(), 1);
        }
    }
    use super::{
        acceleration_event, apply_companion_attention, attach_companion_attention,
        companion_attention_advice, decide_acceleration_lanes, evaluate_reflex_reasoning,
        ns_to_ceil_us, read_effect_observation, reflex_advice_from_bias,
        reflex_decision_allows_actuation, select_acceleration_reason, sum_frozen_ram_mb,
        AccelerationHint, AccelerationHintKind, AccelerationLeaseBroker, CompanionAttentionAdvice,
        Duration, InteractionReason, LeaseTtlBand, LeaseTtlDecision, ReflexModelSignals,
        ReflexReasoningAdvice, ReflexReasoningPayload, StallContext, STALL_WARN_HELD_US,
    };
    use apollo_engine::engine::decision_ledger::{
        ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
    };
    use apollo_engine::engine::process_identity::ProcessIdentity;
    use apollo_engine::engine::reflex::{ReflexRolloutPhase, ReflexSafetyContext, ReflexSource};
    use apollo_engine::engine::world_model::{ContextualActionBias, WorldModel};
    use std::collections::HashMap;
    use sysinfo::System;

    #[test]
    fn qos_canary_preaction_reservation_precedes_both_actual_effect_and_control() {
        // Enforce real owner ordering, not a standalone helper that can pass
        // while the live path still takes a lease before capturing baseline.
        let live = include_str!("daemon_cycle_tail.rs");
        let owner = live
            .split("fn update_acceleration_lease_inner(")
            .nth(1)
            .expect("QoS owner")
            .split("pub fn update_acceleration_lease(")
            .next()
            .expect("owner boundary");
        let preaction = owner
            .find("open_canary_window(request)")
            .expect("preaction reservation must be called inside owner");
        let withholding = owner
            .find("confirm_control_honoured()")
            .expect("control must be deliberate and confirmed after reservation");
        let lease = owner
            .find("let (acquired, identity_recheck_failed) = acquire_acceleration_lease(")
            .expect("lease acquired only after reservation");
        assert!(preaction < withholding && withholding < lease);
        assert!(owner[preaction..withholding].contains("cancel_unserved_arm"));
        assert!(owner[preaction..withholding].contains("window_reserved"));
        let daemon = include_str!("main.rs");
        let call = daemon
            .find("daemon_cycle_tail::update_acceleration_lease(")
            .expect("real daemon QoS call");
        let later_events = daemon[call..]
            .find("cycle_decision_events.extend_buffer(&acceleration_output.decision_events)")
            .expect("owner events consumed after its callback");
        assert!(daemon[call..call + later_events].contains("open_lab_utility_window_preaction("));
        assert!(!daemon[call + later_events..]
            .split("// Snapshot causal QoS preferences")
            .next()
            .unwrap_or_default()
            .contains("open_lab_utility_window_preaction("));
    }

    /// A stall line has to say *when* it happened, or the log cannot answer
    /// whether the daemon degrades with uptime. 6609 of them could not.
    #[test]
    fn a_stall_record_can_be_placed_in_time() {
        let s = StallContext::new(100_000, Duration::from_secs(26 * 3600), 20_155);
        assert_eq!(s.cycle, 100_000);
        assert_eq!(s.uptime_secs, 93_600);
        assert!(s.should_warn(), "20ms is well past the 5ms threshold");
    }

    /// The threshold itself must not move — this is instrumentation, not a
    /// policy change. 5000 us is what the inline check used.
    #[test]
    fn the_stall_warn_threshold_is_unchanged() {
        assert_eq!(STALL_WARN_HELD_US, 5_000);
        assert!(!StallContext::new(1, Duration::ZERO, 5_000).should_warn());
        assert!(StallContext::new(1, Duration::ZERO, 5_001).should_warn());
        assert!(!StallContext::new(1, Duration::ZERO, 250).should_warn());
    }

    /// Cycle zero and a machine up for years both have to produce a usable
    /// record rather than a panic or a wrapped value.
    #[test]
    fn stall_record_extremes_stay_representable() {
        let cold = StallContext::new(0, Duration::ZERO, 6_000);
        assert_eq!((cold.cycle, cold.uptime_secs), (0, 0));
        assert!(cold.should_warn());

        let ancient = StallContext::new(u64::MAX, Duration::from_secs(10 * 365 * 86_400), 1);
        assert_eq!(ancient.uptime_secs, 315_360_000);
        assert!(!ancient.should_warn());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sysctl_decay_reread_supports_native_64_bit_values() {
        let expected = apollo_engine::engine::sysctl_direct::read_numeric("hw.memsize")
            .expect("hw.memsize must be readable")
            .value;
        let observed = read_effect_observation(
            apollo_engine::engine::effect_decay::ObsKind::Sysctl,
            0,
            Some("hw.memsize"),
        );

        assert_eq!(observed, Some(expected));
    }

    #[test]
    fn lock_max_rounds_sub_microsecond_samples_up() {
        assert_eq!(ns_to_ceil_us(0), 0);
        assert_eq!(ns_to_ceil_us(1), 1);
        assert_eq!(ns_to_ceil_us(1_000), 1);
        assert_eq!(ns_to_ceil_us(1_001), 2);
    }

    /// Bit-equivalence + edge cases for the Lock-Scope-Minimization
    /// refactor. The pure core (`sum_frozen_ram_mb`) is testable without
    /// constructing a `SharedState` or seeding `SystemCollector` — `System::new()`
    /// has no processes, so `sys.process(pid)` returns None and filter_map
    /// drops everything, giving us the empty / not-found paths cleanly.

    #[test]
    fn sum_frozen_ram_mb_empty_map_returns_zero() {
        // Edge case: no frozen PIDs. The original inlined code also returned 0.
        // `sum::<f64>()` over empty iterator = 0.0; `.max(0.0)` clamps.
        let sys = System::new();
        let frozen: HashMap<u32, ()> = HashMap::new();
        let result = sum_frozen_ram_mb(&frozen, &sys);
        assert!(
            (result - 0.0).abs() < f64::EPSILON,
            "empty frozen_state must produce 0.0, got {result}"
        );
    }

    #[test]
    fn sum_frozen_ram_mb_pids_not_in_system_returns_zero() {
        // Edge case: frozen_state has PIDs, but the test System has no
        // process entries (System::new() enumerates nothing by default).
        // The filter_map drops every pid; sum is 0.
        // This is the BEHAVIOR that lets us keep using System::new() in tests
        // without a live process table.
        let sys = System::new();
        let mut frozen: HashMap<u32, ()> = HashMap::new();
        frozen.insert(1234u32, ());
        frozen.insert(5678u32, ());
        frozen.insert(99999u32, ());
        let result = sum_frozen_ram_mb(&frozen, &sys);
        assert!(
            (result - 0.0).abs() < f64::EPSILON,
            "PIDs not in sys.process must produce 0.0 via filter_map drop, got {result}"
        );
    }

    #[test]
    fn sum_frozen_ram_mb_max_zero_clamp_is_a_noop_for_nonneg_sum() {
        // The .max(0.0) clamp at the end protects against a hypothetical
        // rounding negative (f64::sum of nonneg values cannot go negative in
        // practice, but the original code had the clamp so we must preserve
        // it). Verify the clamp does not alter a nonneg result.
        let sys = System::new();
        let frozen: HashMap<u32, ()> = HashMap::new();
        let result = sum_frozen_ram_mb(&frozen, &sys);
        assert!(result >= 0.0, "result must be >= 0.0, got {result}");
    }

    #[test]
    fn sum_frozen_ram_mb_only_consumes_keys_not_values() {
        // The pure core is generic over the value type V, so a HashMap with
        // any payload (e.g. FrozenEntry once we wanted to test that) works.
        // This test pins the API contract: callers don't need to materialize
        // FrozenEntry to compute the sum.
        let sys = System::new();
        let mut frozen: HashMap<u32, Vec<String>> = HashMap::new();
        frozen.insert(1u32, vec!["some".to_string(), "payload".to_string()]);
        frozen.insert(2u32, vec![]);
        let result = sum_frozen_ram_mb(&frozen, &sys);
        // Still 0 because System::new() has no processes; the value types
        // are irrelevant to the sum (filter_map only reads .memory()).
        assert!(
            (result - 0.0).abs() < f64::EPSILON,
            "value type must be ignored, got {result}"
        );
    }

    #[test]
    fn reflex_shadow_never_changes_legacy_actuation() {
        use apollo_engine::engine::reflex::{ReflexBlocker, ReflexDecision, ReflexRolloutPhase};

        for decision in [
            ReflexDecision::Shadow,
            ReflexDecision::Admit,
            ReflexDecision::Veto(ReflexBlocker::DecisiveModelVeto),
            ReflexDecision::Skipped(ReflexBlocker::IdentityMismatch),
        ] {
            assert!(reflex_decision_allows_actuation(
                decision,
                ReflexRolloutPhase::Shadow,
            ));
        }
    }

    #[test]
    fn active_reflex_blocks_vetoes_and_skips() {
        use apollo_engine::engine::reflex::{ReflexBlocker, ReflexDecision, ReflexRolloutPhase};

        assert!(reflex_decision_allows_actuation(
            ReflexDecision::Admit,
            ReflexRolloutPhase::Active,
        ));
        assert!(!reflex_decision_allows_actuation(
            ReflexDecision::Veto(ReflexBlocker::DecisiveModelVeto),
            ReflexRolloutPhase::Active,
        ));
        assert!(!reflex_decision_allows_actuation(
            ReflexDecision::Skipped(ReflexBlocker::IdentityMismatch),
            ReflexRolloutPhase::Active,
        ));
    }

    #[test]
    fn interaction_reasons_map_to_typed_reflex_triggers() {
        use apollo_engine::engine::reflex::ReflexTrigger;

        assert_eq!(
            InteractionReason::Input.reflex_trigger(),
            ReflexTrigger::Input
        );
        assert_eq!(
            InteractionReason::WindowOperation.reflex_trigger(),
            ReflexTrigger::WindowOperation
        );
        assert_eq!(
            InteractionReason::BuildStart.reflex_trigger(),
            ReflexTrigger::BuildStart
        );
        assert_eq!(
            InteractionReason::AppLaunch.reflex_trigger(),
            ReflexTrigger::AppLaunch
        );
        assert_eq!(
            InteractionReason::WebNavigation.reflex_trigger(),
            ReflexTrigger::WebNavigation
        );
        assert_eq!(
            InteractionReason::NetworkActivity.reflex_trigger(),
            ReflexTrigger::NetworkActivity
        );
    }

    #[test]
    fn flow_hint_supersedes_plain_input_but_not_launch_or_build() {
        let hint = AccelerationHint {
            kind: AccelerationHintKind::NetworkActivity,
            target_pid: 42,
            ttl_ms: 1_200,
        };
        assert_eq!(
            select_acceleration_reason(Some(InteractionReason::Input), Some(hint)),
            Some(InteractionReason::NetworkActivity)
        );
        assert_eq!(
            select_acceleration_reason(Some(InteractionReason::AppLaunch), Some(hint)),
            Some(InteractionReason::AppLaunch)
        );
        assert_eq!(
            select_acceleration_reason(Some(InteractionReason::BuildStart), Some(hint)),
            Some(InteractionReason::BuildStart)
        );
    }

    #[test]
    fn compact_model_signals_support_but_do_not_authorize_reflexes() {
        let advice = evaluate_reflex_reasoning(ReflexReasoningPayload {
            world_model: WorldModel::default(),
            workload: "interactive".to_string(),
            signals: ReflexModelSignals {
                nars_reliability: 0.95,
                mpc_urgency: 0.80,
                mpc_recommendation: 2,
                causal_confidence: 0.90,
                markov_confidence: 0.75,
                survival_interaction_qos_support: true,
                survival_interactive_io_support: true,
            },
        });

        assert!(advice.sources.contains(&ReflexSource::Nars));
        assert!(advice.sources.contains(&ReflexSource::Mpc));
        assert!(advice.sources.contains(&ReflexSource::Causal));
        assert!(advice.sources.contains(&ReflexSource::Markov));
        assert!(!advice.sources.contains(&ReflexSource::Survival));
        assert!(advice.survival_interaction_qos_support);
        assert!(advice.survival_interactive_io_support);
        assert_eq!(advice.learned_ttl_band, Some(LeaseTtlBand::Long));
        let bounded = reflex_advice_from_bias(advice.interaction_bias, &advice.sources);
        assert!(!bounded.authoritative);
    }

    #[test]
    fn companion_attention_requires_a_live_pair_for_the_foreground_anchor() {
        let triples = vec![
            ("Editor".to_string(), "Terminal".to_string(), 0.42),
            ("Mail".to_string(), "Calendar".to_string(), 0.49),
        ];

        let advice = companion_attention_advice(Some("Editor"), 17, &triples)
            .expect("the foreground anchor has qualified live support");

        assert_eq!(advice.anchor, "Editor");
        assert_eq!(advice.cycle, 17);
        assert_eq!(advice.live_pairs, 1);
        assert!((advice.score - 0.42).abs() < f32::EPSILON);
        assert!(companion_attention_advice(Some("Browser"), 17, &triples).is_none());
    }

    #[test]
    fn companion_attention_only_promotes_short_to_standard_when_fresh_and_matching() {
        let advice = CompanionAttentionAdvice {
            anchor: "Editor".to_string(),
            cycle: 21,
            score: 0.42,
            live_pairs: 2,
        };
        let short = LeaseTtlDecision {
            band: LeaseTtlBand::Short,
            exploratory: false,
            companion_influenced: false,
        };

        let promoted = apply_companion_attention(short, None, Some(&advice), "Editor", 21);
        assert_eq!(promoted.band, LeaseTtlBand::Standard);
        assert!(promoted.companion_influenced);

        let stale = apply_companion_attention(short, None, Some(&advice), "Editor", 23);
        assert_eq!(stale.band, LeaseTtlBand::Short);
        assert!(!stale.companion_influenced);

        let wrong_target = apply_companion_attention(short, None, Some(&advice), "Terminal", 21);
        assert_eq!(wrong_target.band, LeaseTtlBand::Short);
        assert!(!wrong_target.companion_influenced);

        let exploratory = apply_companion_attention(
            LeaseTtlDecision {
                band: LeaseTtlBand::Short,
                exploratory: true,
                companion_influenced: false,
            },
            None,
            Some(&advice),
            "Editor",
            21,
        );
        assert_eq!(exploratory.band, LeaseTtlBand::Short);
        assert!(!exploratory.companion_influenced);

        let long = apply_companion_attention(
            LeaseTtlDecision {
                band: LeaseTtlBand::Long,
                exploratory: false,
                companion_influenced: false,
            },
            None,
            Some(&advice),
            "Editor",
            21,
        );
        assert_eq!(long.band, LeaseTtlBand::Long);
        assert!(!long.companion_influenced);

        let evidence_backed_short = apply_companion_attention(
            short,
            Some(LeaseTtlBand::Short),
            Some(&advice),
            "Editor",
            21,
        );
        assert_eq!(evidence_backed_short.band, LeaseTtlBand::Short);
        assert!(
            !evidence_backed_short.companion_influenced,
            "CompanionGraph must never overturn a mature short-TTL conclusion"
        );
    }

    #[test]
    fn companion_attention_is_attached_only_to_existing_acceleration_events() {
        let advice = CompanionAttentionAdvice {
            anchor: "Editor".to_string(),
            cycle: 31,
            score: 0.44,
            live_pairs: 1,
        };
        let mut events = CycleDecisionEvents::default();
        events.push(acceleration_event(
            "interaction_qos:foreground",
            42,
            31,
            ActuatorDecisionOutcome::Applied,
            "existing action",
        ));
        events.push(ActuatorDecisionEvent::local(
            "freeze:background",
            "pid:77",
            31,
            ActuatorDecisionOutcome::Applied,
            "test",
            "unrelated action",
        ));
        events.push(acceleration_event(
            "interaction_qos:foreground",
            42,
            30,
            ActuatorDecisionOutcome::Applied,
            "stale action",
        ));
        events.push(acceleration_event(
            "io_shaping:interactive_release",
            42,
            31,
            ActuatorDecisionOutcome::NoOp,
            "no kernel change",
        ));

        let attachment = attach_companion_attention(&mut events, &advice);

        assert_eq!(attachment.attached, 2);
        assert!(attachment.applied);
        assert_eq!(
            events.len(),
            4,
            "the adviser must never manufacture an action"
        );
        assert_eq!(events.as_slice()[0].proposal.adviser_contributions.len(), 1);
        assert_eq!(
            events.as_slice()[0].proposal.adviser_contributions[0].adviser,
            "companion-graph"
        );
        assert!(events.as_slice()[1]
            .proposal
            .adviser_contributions
            .is_empty());
        assert!(events.as_slice()[2]
            .proposal
            .adviser_contributions
            .is_empty());
        assert_eq!(events.as_slice()[3].proposal.adviser_contributions.len(), 1);
    }

    #[test]
    fn acceleration_lanes_use_all_three_closed_catalog_actions() {
        let mut broker = AccelerationLeaseBroker::new(true, 500, "adaptive-multicore");
        broker.admission = apollo_engine::engine::reflex::ReflexBroker::active_for_test();
        let identity = ProcessIdentity {
            pid: 42,
            start_sec: 100,
            start_usec: 7,
            name: "Editor".to_string(),
        };
        let safety = ReflexSafetyContext {
            identity_present: true,
            identity_start_nonzero: true,
            identity_recheck_ok: true,
            capability_available: true,
            ..ReflexSafetyContext::default()
        };
        let lanes = decide_acceleration_lanes(
            &mut broker,
            Some(&identity),
            InteractionReason::Input,
            7,
            1_600,
            safety,
            &ReflexReasoningAdvice::default(),
        );

        assert_eq!(broker.phase(), ReflexRolloutPhase::Active);
        assert!(lanes.task_qos);
        assert!(lanes.nice);
        assert!(lanes.io_release);
        assert_eq!(broker.admission.counters().proposed, 3);
        assert_eq!(broker.admission.counters().admitted, 3);
    }

    #[test]
    fn decisive_io_model_can_only_veto_the_io_lane() {
        let mut broker = AccelerationLeaseBroker::new(true, 500, "adaptive-multicore");
        broker.admission = apollo_engine::engine::reflex::ReflexBroker::active_for_test();
        let identity = ProcessIdentity {
            pid: 42,
            start_sec: 100,
            start_usec: 7,
            name: "Editor".to_string(),
        };
        let safety = ReflexSafetyContext {
            identity_present: true,
            identity_start_nonzero: true,
            identity_recheck_ok: true,
            capability_available: true,
            ..ReflexSafetyContext::default()
        };
        let advice = ReflexReasoningAdvice {
            io_bias: ContextualActionBias {
                score: -0.8,
                model_observations: 100,
                authoritative: true,
                ..ContextualActionBias::default()
            },
            survival_interactive_io_support: true,
            ..ReflexReasoningAdvice::default()
        };

        let lanes = decide_acceleration_lanes(
            &mut broker,
            Some(&identity),
            InteractionReason::Input,
            8,
            1_600,
            safety,
            &advice,
        );

        assert!(lanes.task_qos);
        assert!(lanes.nice);
        assert!(!lanes.io_release);
        assert_eq!(broker.admission.counters().vetoed, 1);
    }

    #[test]
    fn survival_support_without_an_existing_identity_creates_no_reflex() {
        let mut broker = AccelerationLeaseBroker::new(true, 500, "adaptive-multicore");
        broker.admission = apollo_engine::engine::reflex::ReflexBroker::active_for_test();
        let lanes = decide_acceleration_lanes(
            &mut broker,
            None,
            InteractionReason::Input,
            9,
            1_600,
            ReflexSafetyContext::default(),
            &ReflexReasoningAdvice {
                survival_interaction_qos_support: true,
                survival_interactive_io_support: true,
                ..ReflexReasoningAdvice::default()
            },
        );

        assert!(!lanes.task_qos);
        assert!(!lanes.nice);
        assert!(!lanes.io_release);
        assert_eq!(broker.admission.counters().proposed, 0);
    }

    #[test]
    fn survival_support_cannot_cross_protected_or_thermal_gates() {
        let identity = ProcessIdentity {
            pid: 42,
            start_sec: 100,
            start_usec: 7,
            name: "Editor".to_string(),
        };
        let advice = ReflexReasoningAdvice {
            survival_interaction_qos_support: true,
            survival_interactive_io_support: true,
            ..ReflexReasoningAdvice::default()
        };
        for safety in [
            ReflexSafetyContext {
                identity_present: true,
                identity_start_nonzero: true,
                identity_recheck_ok: true,
                capability_available: true,
                target_protected: true,
                ..ReflexSafetyContext::default()
            },
            ReflexSafetyContext {
                identity_present: true,
                identity_start_nonzero: true,
                identity_recheck_ok: true,
                capability_available: true,
                thermal_force_ecores: true,
                ..ReflexSafetyContext::default()
            },
        ] {
            let mut broker = AccelerationLeaseBroker::new(true, 500, "adaptive-multicore");
            broker.admission = apollo_engine::engine::reflex::ReflexBroker::active_for_test();
            let lanes = decide_acceleration_lanes(
                &mut broker,
                Some(&identity),
                InteractionReason::Input,
                10,
                1_600,
                safety,
                &advice,
            );
            assert!(!lanes.task_qos);
            assert!(!lanes.nice);
            assert!(!lanes.io_release);
        }
    }
}

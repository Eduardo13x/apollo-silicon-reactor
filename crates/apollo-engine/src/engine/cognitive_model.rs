//! Apollo Cognitive Core — the only producer of adaptive intent.
//!
//! Anatomy (frozen): Perception → CognitiveCore → Typed DecisionFrame →
//! Governance → Actuation → Outcome → Learning / RSI.
//!
//! Architecture contract [`COGNITIVE_CONTRACT`] is the typed unique-producer
//! seam: every adaptive action exists first as [`Decision<T>`] inside
//! [`ApolloDecisionFrame`]. It is **not** RSI [`GenerationId`]. RSI still
//! versions parameters of this Core via Survival and promotion.
//!
//! Teachers (Markov, JEPA, Janelia, DistillPrior, sensors) fill [`SharedZ`]
//! and [`TeacherEvidence`]. They do not emit freeze/boost/throttle/prewarm/QoS.
//! Targeting heads commit ranked targets only through
//! [`CognitiveCore::decide`], which owns [`crate::engine::cognitive_targeting::rank`].
//! Governance (safety, Survival, promotion
//! authority, kill switch, hard thermal) is not representable in [`ApolloAction`].
//!
//! No network, no actuation, no AIS.

use crate::engine::cognitive_contract::ActionNomination;
use crate::engine::cognitive_targeting::rank;
use crate::engine::gold_distill::{DistillPrior, CONFIDENCE_USE};
use crate::engine::jepa::LATENT_DIM;
use crate::engine::rsi::GenerationId;
use crate::engine::types::RootAction;
use crate::engine::unified_cognitive_heads::{HeadFactors, UnifiedHeads, UnifiedPlan};
use crate::engine::unified_cognitive_state::UnifiedState;

pub use crate::engine::cognitive_targeting::{
    AdaptiveIntent, AdaptivePerception, BoostTarget, FreezeTarget, JetsamHint, ProcessObservation,
    TeacherProposal, ThreadQosTarget, ThrottleTarget,
};

/// Architecture generation of this Core. Distinct from RSI [`GenerationId`].
/// 8 = Targeting Ownership: ranking lives inside the Core, not decide_actions.
pub const COGNITIVE_CONTRACT: u8 = 8;

/// Closed unit interval. Non-finite or out-of-range values are not a
/// [`Decision`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnitInterval(f32);

impl UnitInterval {
    pub fn new(value: f32) -> Option<Self> {
        if value.is_finite() && (0.0..=1.0).contains(&value) {
            Some(Self(value))
        } else {
            None
        }
    }

    pub fn one() -> Self {
        Self(1.0)
    }

    pub fn get(self) -> f32 {
        self.0
    }
}

pub type Probability = UnitInterval;
pub type Confidence = UnitInterval;
pub type Uncertainty = UnitInterval;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    NoCandidate,
    #[allow(dead_code)]
    LegacyTeacherOnly,
    ScorerBlockedAccept,
    DistillBlockedAccept,
}

/// Invalid mix (a value with unused=true) is not representable.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision<T> {
    Unavailable(UnavailableReason),
    Proposed {
        value: T,
        probability: Probability,
        confidence: Confidence,
        uncertainty: Uncertainty,
    },
}

impl<T> Decision<T> {
    pub fn unavailable(reason: UnavailableReason) -> Self {
        Self::Unavailable(reason)
    }

    pub fn proposed(value: T) -> Self {
        Self::Proposed {
            value,
            probability: Probability::one(),
            confidence: Confidence::one(),
            uncertainty: UnitInterval(0.0),
        }
    }

    pub fn is_proposed(&self) -> bool {
        matches!(self, Self::Proposed { .. })
    }

    pub fn proposed_value(&self) -> Option<&T> {
        match self {
            Self::Proposed { value, .. } => Some(value),
            Self::Unavailable(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrewarmTarget {
    pub pid: Option<u32>,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionQoS {
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourcePolicy {
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnomalyClass {
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemState {
    Encoded,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Prediction<T> {
    pub decision: Decision<T>,
}

impl<T> Prediction<T> {
    fn none() -> Self {
        Self {
            decision: Decision::unavailable(UnavailableReason::NoCandidate),
        }
    }

    fn proposed(value: T) -> Self {
        Self {
            decision: Decision::proposed(value),
        }
    }
}

/// Closed cognitive action space. There is no bypass-governance variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApolloAction {
    Boost,
    Throttle,
    Prewarm,
    InteractionQoS,
    Memory,
    ThreadQoS,
    ResourcePolicy,
    NoOp,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActionHeads {
    pub boost: Decision<Vec<BoostTarget>>,
    pub throttle: Decision<Vec<ThrottleTarget>>,
    pub memory: Decision<Vec<FreezeTarget>>,
    pub thread_qos: Decision<Vec<ThreadQosTarget>>,
    pub resource_policy: Decision<ResourcePolicy>,
    pub interaction_qos: Decision<InteractionQoS>,
    pub prewarm: Decision<PrewarmTarget>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PredictionHeads {
    pub anomaly: Prediction<AnomalyClass>,
    pub future_state: Prediction<SystemState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CognitiveStateMeta {
    pub rsi_generation: GenerationId,
    pub contract: u8,
    pub z_has_jepa: bool,
    pub janelia_memory: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApolloDecisionFrame {
    pub generation: GenerationId,
    pub actions: ActionHeads,
    pub predictions: PredictionHeads,
    pub state: CognitiveStateMeta,
}

impl ApolloDecisionFrame {
    pub fn empty(generation: GenerationId) -> Self {
        Self {
            generation,
            actions: ActionHeads {
                boost: Decision::unavailable(UnavailableReason::NoCandidate),
                throttle: Decision::unavailable(UnavailableReason::NoCandidate),
                memory: Decision::unavailable(UnavailableReason::NoCandidate),
                thread_qos: Decision::unavailable(UnavailableReason::NoCandidate),
                resource_policy: Decision::unavailable(UnavailableReason::NoCandidate),
                interaction_qos: Decision::unavailable(UnavailableReason::NoCandidate),
                prewarm: Decision::unavailable(UnavailableReason::NoCandidate),
            },
            predictions: PredictionHeads {
                anomaly: Prediction::none(),
                future_state: Prediction::none(),
            },
            state: CognitiveStateMeta {
                rsi_generation: generation,
                contract: COGNITIVE_CONTRACT,
                z_has_jepa: false,
                janelia_memory: false,
            },
        }
    }

    pub fn proposes_actuation(&self) -> bool {
        self.actions.boost.is_proposed()
            || self.actions.throttle.is_proposed()
            || self.actions.memory.is_proposed()
            || self.actions.thread_qos.is_proposed()
    }

    /// One dashboard/metrics label per tick. Distill/scorer block-accept win
    /// over Proposed; Proposed includes prewarm and interaction QoS teachers
    /// that the Core admitted. Everything else is honest NoCandidate.
    pub fn decision_kind(&self) -> &'static str {
        let blocked = |reason: UnavailableReason| {
            matches!(self.actions.boost, Decision::Unavailable(r) if r == reason)
                || matches!(self.actions.throttle, Decision::Unavailable(r) if r == reason)
                || matches!(self.actions.memory, Decision::Unavailable(r) if r == reason)
                || matches!(self.actions.thread_qos, Decision::Unavailable(r) if r == reason)
        };
        if blocked(UnavailableReason::DistillBlockedAccept) {
            "distill-blocked"
        } else if blocked(UnavailableReason::ScorerBlockedAccept) {
            "scorer-blocked"
        } else if self.proposes_actuation()
            || self.actions.prewarm.is_proposed()
            || self.actions.interaction_qos.is_proposed()
        {
            "proposed"
        } else {
            "no-candidate"
        }
    }

    /// Compact proposed-head tags for the dashboard (`BTFQI`). Empty = none.
    pub fn proposed_head_label(&self) -> String {
        let mut tags = String::new();
        for action in self.proposed_actions() {
            let tag = match action {
                ApolloAction::Boost => "B",
                ApolloAction::Throttle => "T",
                ApolloAction::Memory => "F",
                ApolloAction::ThreadQoS => "Q",
                ApolloAction::Prewarm => "P",
                ApolloAction::InteractionQoS => "I",
                ApolloAction::ResourcePolicy | ApolloAction::NoOp => "",
            };
            tags.push_str(tag);
        }
        tags
    }

    pub fn proposed_actions(&self) -> Vec<ApolloAction> {
        let mut out = Vec::new();
        if self.actions.boost.is_proposed() {
            out.push(ApolloAction::Boost);
        }
        if self.actions.throttle.is_proposed() {
            out.push(ApolloAction::Throttle);
        }
        if self.actions.memory.is_proposed() {
            out.push(ApolloAction::Memory);
        }
        if self.actions.thread_qos.is_proposed() {
            out.push(ApolloAction::ThreadQoS);
        }
        if self.actions.prewarm.is_proposed() {
            out.push(ApolloAction::Prewarm);
        }
        if self.actions.interaction_qos.is_proposed() {
            out.push(ApolloAction::InteractionQoS);
        }
        if self.actions.resource_policy.is_proposed() {
            out.push(ApolloAction::ResourcePolicy);
        }
        if out.is_empty() {
            out.push(ApolloAction::NoOp);
        }
        out
    }
}

/// G1 shared latent. JEPA weights enter only when every component is finite.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedZ {
    pub pressure: f32,
    pub ram_occupancy: f32,
    pub compressor: f32,
    pub jepa: Option<[f32; LATENT_DIM]>,
}

impl SharedZ {
    /// Transitional projection for callers still shaped around the original
    /// four-dimensional Core input. New production code must build a
    /// [`UnifiedState`] first; unavailable signals intentionally project to
    /// the legacy neutral baseline rather than fabricated confidence.
    pub fn from_unified(state: &UnifiedState) -> Self {
        let signals = state.legacy_core_signals();
        let jepa = if state.learned.available() && state.learned.values().len() == LATENT_DIM {
            let mut projection = [0.0f32; LATENT_DIM];
            projection.copy_from_slice(state.learned.values());
            Some(projection)
        } else {
            None
        };
        Self {
            pressure: signals.pressure.unwrap_or(0.0),
            ram_occupancy: signals.ram_occupancy.unwrap_or(0.0),
            compressor: signals.compressor.unwrap_or(0.0),
            jepa,
        }
    }

    pub fn encode(
        pressure: f64,
        ram_used: u64,
        ram_total: u64,
        compressor: f64,
        jepa: Option<[f64; LATENT_DIM]>,
    ) -> Self {
        let unit = |v: f64| {
            if v.is_finite() {
                v.clamp(0.0, 1.0) as f32
            } else {
                0.0
            }
        };
        let ram_occupancy = if ram_total > 0 {
            unit(ram_used as f64 / ram_total as f64)
        } else {
            0.0
        };
        let jepa = jepa.and_then(|z| {
            if z.iter().all(|c| c.is_finite()) {
                let mut out = [0.0f32; LATENT_DIM];
                for (i, c) in z.iter().enumerate() {
                    out[i] = *c as f32;
                }
                Some(out)
            } else {
                None
            }
        });
        Self {
            pressure: unit(pressure),
            ram_occupancy,
            compressor: unit(compressor),
            jepa,
        }
    }

    pub fn empty() -> Self {
        Self::encode(0.0, 0, 0, 0.0, None)
    }
}

/// Teacher bundle. Labels and confidence; never a second brain and never a
/// Boost/Throttle/Freeze producer.
#[derive(Debug, Clone, PartialEq)]
pub struct TeacherEvidence {
    pub freeze_gate: String,
    pub distill_freeze: Option<f64>,
    pub distill_throttle: Option<f64>,
    pub janelia_seen: u64,
    pub markov_confidence: Option<f64>,
    pub qos: bool,
    pub qos_pid: Option<u32>,
    pub prewarm: bool,
    pub prewarm_app: Option<String>,
    pub prewarm_pid: Option<u32>,
    pub p_oom_30s: Option<f64>,
    pub nominated_throttles: Vec<TeacherProposal>,
}

impl TeacherEvidence {
    pub fn none() -> Self {
        Self {
            freeze_gate: "none".to_string(),
            distill_freeze: None,
            distill_throttle: None,
            janelia_seen: 0,
            markov_confidence: None,
            qos: false,
            qos_pid: None,
            prewarm: false,
            prewarm_app: None,
            prewarm_pid: None,
            p_oom_30s: None,
            nominated_throttles: Vec::new(),
        }
    }

    pub fn for_cycle(freeze_gate: &str, janelia_seen: u64) -> Self {
        let mut evidence = Self::none();
        evidence.freeze_gate = freeze_gate.to_string();
        evidence.janelia_seen = janelia_seen;
        evidence.distill_freeze = crate::engine::shadow_signals::get_distill_tick_scale_freeze();
        evidence.distill_throttle =
            crate::engine::shadow_signals::get_distill_tick_scale_throttle();
        evidence.markov_confidence = crate::engine::shadow_signals::get_markov_confidence();
        evidence.qos = crate::engine::shadow_signals::get_qos_teacher();
        evidence.qos_pid = crate::engine::shadow_signals::get_qos_pid();
        evidence.prewarm = crate::engine::shadow_signals::get_prewarm_teacher();
        evidence.prewarm_pid = crate::engine::shadow_signals::get_prewarm_pid();
        evidence.prewarm_app = crate::engine::shadow_signals::get_prewarm_app();
        evidence.p_oom_30s = crate::engine::shadow_signals::get_p_oom_30s();
        evidence.nominated_throttles = crate::engine::shadow_signals::take_throttle_nominations()
            .into_iter()
            .map(|n| TeacherProposal {
                pid: n.pid,
                name: n.name,
                start_sec: n.start_sec,
                source: n.source,
            })
            .collect();
        evidence
    }
}

fn accept_blocked<T>(decision: &Decision<T>) -> bool {
    matches!(
        decision,
        Decision::Unavailable(UnavailableReason::DistillBlockedAccept)
            | Decision::Unavailable(UnavailableReason::ScorerBlockedAccept)
    )
}

fn proposed_calibrated<T>(value: T, p: f64) -> Decision<T> {
    match UnitInterval::new(p as f32) {
        Some(prob) if p >= CONFIDENCE_USE => Decision::Proposed {
            value,
            probability: prob,
            confidence: prob,
            uncertainty: UnitInterval(0.0),
        },
        _ => Decision::unavailable(UnavailableReason::NoCandidate),
    }
}

fn commit_targets<T>(targets: Vec<T>) -> Decision<Vec<T>> {
    if targets.is_empty() {
        Decision::unavailable(UnavailableReason::NoCandidate)
    } else {
        Decision::proposed(targets)
    }
}

fn commit_vec_target<T>(head: &mut Decision<Vec<T>>, target: T, same: impl Fn(&T, &T) -> bool) {
    if accept_blocked(head) {
        return;
    }
    match head {
        Decision::Proposed { value, .. } => {
            if !value.iter().any(|existing| same(existing, &target)) {
                value.push(target);
            }
        }
        Decision::Unavailable(_) => {
            *head = Decision::proposed(vec![target]);
        }
    }
}

/// Unique producer of [`ApolloDecisionFrame`].
pub struct CognitiveCore;

#[derive(Debug, Clone, PartialEq)]
pub struct CoreTick {
    pub frame: ApolloDecisionFrame,
    pub freeze_gate: String,
    pub low_value_skipped: Vec<String>,
    pub display_boosts_emitted: usize,
    pub jetsam_hints: Vec<JetsamHint>,
    pub janelia_opportunities_seen: u64,
}

impl CognitiveCore {
    /// Transitional facade for the unified planner. The daemon migration uses
    /// this instead of adding post-hoc teacher targets to a completed frame.
    pub fn plan_unified(
        state: &UnifiedState,
        factors: HeadFactors,
        nominations: Vec<ActionNomination>,
    ) -> UnifiedPlan {
        UnifiedHeads::new().plan(state, factors, nominations)
    }

    /// The only root-action projection from an admitted Unified plan. Intents
    /// without an existing root actuator remain typed until their dedicated
    /// actuator bridge is migrated; they cannot become an accidental bypass.
    pub fn materialize_unified(plan: &UnifiedPlan) -> Vec<RootAction> {
        let mut actions = Vec::with_capacity(plan.decisions.len());
        for decision in &plan.decisions {
            match &decision.intent {
                crate::engine::cognitive_contract::UnifiedIntent::ProcessBoost(process) => {
                    actions.push(RootAction::BoostProcess {
                        pid: process.target.pid,
                        name: process.target.name.clone(),
                        reason: process.rationale.reason.clone(),
                        decision_reason: process.rationale.decision_reason.clone(),
                        start_sec: process.target.start_sec,
                        start_usec: process.target.start_usec,
                    });
                }
                crate::engine::cognitive_contract::UnifiedIntent::ProcessThrottle(throttle) => {
                    let process = &throttle.process;
                    actions.push(RootAction::ThrottleProcess {
                        pid: process.target.pid,
                        name: process.target.name.clone(),
                        aggressive: throttle.aggressive,
                        reason: process.rationale.reason.clone(),
                        decision_reason: process.rationale.decision_reason.clone(),
                        start_sec: process.target.start_sec,
                        start_usec: process.target.start_usec,
                    });
                }
                crate::engine::cognitive_contract::UnifiedIntent::ProcessFreeze(process) => {
                    actions.push(RootAction::FreezeProcess {
                        pid: process.target.pid,
                        name: process.target.name.clone(),
                        reason: process.rationale.reason.clone(),
                        decision_reason: process.rationale.decision_reason.clone(),
                        start_sec: process.target.start_sec,
                        start_usec: process.target.start_usec,
                    });
                }
                crate::engine::cognitive_contract::UnifiedIntent::ThreadQos(qos) => {
                    let process = &qos.process;
                    actions.push(RootAction::SetThreadQoS {
                        pid: process.target.pid,
                        name: process.target.name.clone(),
                        thread_index: qos.thread_index,
                        tier: qos.tier.clone(),
                        reason: process.rationale.reason.clone(),
                        decision_reason: process.rationale.decision_reason.clone(),
                        affinity_tag: qos.affinity_tag,
                        start_sec: process.target.start_sec,
                        start_usec: process.target.start_usec,
                    });
                }
                _ => {}
            }
        }
        actions
    }

    /// Native heads from [`SharedZ`] + teachers + packed perception.
    /// Ranking happens here. High pressure alone never invents freeze/boost/throttle.
    /// Teachers never become RootActions.
    pub fn decide(
        generation: GenerationId,
        z: &SharedZ,
        teachers: &TeacherEvidence,
        perception: &AdaptivePerception,
    ) -> ApolloDecisionFrame {
        Self::decide_tick(generation, z, teachers, perception).frame
    }

    pub fn decide_tick(
        generation: GenerationId,
        z: &SharedZ,
        teachers: &TeacherEvidence,
        perception: &AdaptivePerception,
    ) -> CoreTick {
        let mut owned = perception.clone();
        if owned.teacher_throttles.is_empty() && !teachers.nominated_throttles.is_empty() {
            owned.teacher_throttles = teachers.nominated_throttles.clone();
        }
        let ranked = rank(&owned);
        let mut frame = ApolloDecisionFrame::empty(generation);
        frame.state.z_has_jepa = z.jepa.is_some();
        frame.state.janelia_memory =
            teachers.janelia_seen > 0 || ranked.trace.janelia_opportunities_seen > 0;
        if z.jepa.is_some() {
            frame.predictions.future_state = Prediction::proposed(SystemState::Encoded);
        }

        frame.actions.boost = commit_targets(ranked.intent.boosts);

        frame.actions.throttle = commit_targets(ranked.intent.throttles);

        let freeze_gate = if teachers.freeze_gate == "scorer-override" {
            "scorer-override".to_string()
        } else {
            ranked.trace.freeze_gate.clone()
        };
        if freeze_gate == "scorer-override" {
            frame.actions.memory = Decision::unavailable(UnavailableReason::ScorerBlockedAccept);
        } else {
            frame.actions.memory = commit_targets(ranked.intent.freezes);
        }

        frame.actions.thread_qos = commit_targets(ranked.intent.thread_qos);

        if teachers.qos {
            frame.actions.interaction_qos = Decision::proposed(InteractionQoS {
                pid: teachers.qos_pid,
            });
        }
        if teachers.prewarm {
            let target = PrewarmTarget {
                pid: teachers.prewarm_pid,
                name: teachers.prewarm_app.clone().unwrap_or_default(),
            };
            if target.pid.is_none() && target.name.is_empty() {
                frame.actions.prewarm = Decision::unavailable(UnavailableReason::NoCandidate);
            } else {
                // Markov/temporal already gated eligibility (floor, resource,
                // reflex). Gold Distill CONFIDENCE_USE is not a second veto:
                // a concrete teacher target becomes Proposed so apply_pending
                // is not left with Unavailable decoration.
                frame.actions.prewarm = match teachers.markov_confidence {
                    Some(p) if p >= CONFIDENCE_USE => proposed_calibrated(target, p),
                    _ => Decision::proposed(target),
                };
            }
        }
        if let Some(p) = teachers.p_oom_30s {
            frame.actions.resource_policy = proposed_calibrated(ResourcePolicy::Hold, p);
        }
        CoreTick {
            freeze_gate,
            low_value_skipped: ranked.trace.low_value_skipped,
            display_boosts_emitted: ranked.trace.display_boosts_emitted,
            jetsam_hints: ranked.trace.jetsam_hints,
            janelia_opportunities_seen: ranked.trace.janelia_opportunities_seen,
            frame,
        }
    }

    /// The only production path from a frame to adaptive RootActions.
    /// Unavailable heads emit nothing. Downstream code cannot invent targets
    /// by calling this with a different frame.
    pub fn materialize(frame: &ApolloDecisionFrame) -> Vec<RootAction> {
        let mut out = Vec::new();
        if let Some(targets) = frame.actions.boost.proposed_value() {
            for t in targets {
                out.push(RootAction::BoostProcess {
                    pid: t.pid,
                    name: t.name.clone(),
                    reason: t.reason.clone(),
                    decision_reason: t.decision_reason.clone(),
                    start_sec: t.start_sec,
                    start_usec: t.start_usec,
                });
            }
        }
        if let Some(targets) = frame.actions.throttle.proposed_value() {
            for t in targets {
                out.push(RootAction::ThrottleProcess {
                    pid: t.pid,
                    name: t.name.clone(),
                    aggressive: t.aggressive,
                    reason: t.reason.clone(),
                    decision_reason: t.decision_reason.clone(),
                    start_sec: t.start_sec,
                    start_usec: t.start_usec,
                });
            }
        }
        if let Some(targets) = frame.actions.memory.proposed_value() {
            for t in targets {
                out.push(RootAction::FreezeProcess {
                    pid: t.pid,
                    name: t.name.clone(),
                    reason: t.reason.clone(),
                    decision_reason: t.decision_reason.clone(),
                    start_sec: t.start_sec,
                    start_usec: t.start_usec,
                });
            }
        }
        if let Some(targets) = frame.actions.thread_qos.proposed_value() {
            for t in targets {
                out.push(RootAction::SetThreadQoS {
                    pid: t.pid,
                    name: t.name.clone(),
                    thread_index: t.thread_index,
                    tier: t.tier.clone(),
                    reason: t.reason.clone(),
                    decision_reason: t.decision_reason.clone(),
                    affinity_tag: t.affinity_tag,
                    start_sec: t.start_sec,
                    start_usec: t.start_usec,
                });
            }
        }
        out
    }

    /// Take teacher-selected adaptive targets into the frame.
    ///
    /// Cluster, stale-app, zombie, heuristic, and recovery nominate after
    /// [`decide`]. Without this, [`filter_to_frame`] drops them and those
    /// teachers stay unused. Distill/Scorer Unavailable remains a veto.
    /// Mechanical families are ignored. Call before [`filter_to_frame`].
    pub fn commit_teacher_targets(frame: &mut ApolloDecisionFrame, actions: &[RootAction]) {
        for action in actions {
            match action {
                RootAction::BoostProcess {
                    pid,
                    name,
                    reason,
                    decision_reason,
                    start_sec,
                    start_usec,
                } => commit_vec_target(
                    &mut frame.actions.boost,
                    BoostTarget {
                        pid: *pid,
                        name: name.clone(),
                        reason: reason.clone(),
                        decision_reason: decision_reason.clone(),
                        start_sec: *start_sec,
                        start_usec: *start_usec,
                    },
                    |a, b| a.pid == b.pid && a.name == b.name,
                ),
                RootAction::ThrottleProcess {
                    pid,
                    name,
                    aggressive,
                    reason,
                    decision_reason,
                    start_sec,
                    start_usec,
                } => commit_vec_target(
                    &mut frame.actions.throttle,
                    ThrottleTarget {
                        pid: *pid,
                        name: name.clone(),
                        aggressive: *aggressive,
                        reason: reason.clone(),
                        decision_reason: decision_reason.clone(),
                        start_sec: *start_sec,
                        start_usec: *start_usec,
                    },
                    |a, b| a.pid == b.pid && a.name == b.name,
                ),
                RootAction::FreezeProcess {
                    pid,
                    name,
                    reason,
                    decision_reason,
                    start_sec,
                    start_usec,
                } => commit_vec_target(
                    &mut frame.actions.memory,
                    FreezeTarget {
                        pid: *pid,
                        name: name.clone(),
                        reason: reason.clone(),
                        decision_reason: decision_reason.clone(),
                        start_sec: *start_sec,
                        start_usec: *start_usec,
                    },
                    |a, b| a.pid == b.pid && a.name == b.name,
                ),
                RootAction::SetThreadQoS {
                    pid,
                    name,
                    thread_index,
                    tier,
                    affinity_tag,
                    reason,
                    decision_reason,
                    start_sec,
                    start_usec,
                    ..
                } => commit_vec_target(
                    &mut frame.actions.thread_qos,
                    ThreadQosTarget {
                        pid: *pid,
                        name: name.clone(),
                        thread_index: *thread_index,
                        tier: tier.clone(),
                        affinity_tag: *affinity_tag,
                        reason: reason.clone(),
                        decision_reason: decision_reason.clone(),
                        start_sec: *start_sec,
                        start_usec: *start_usec,
                    },
                    |a, b| a.pid == b.pid && a.name == b.name && a.thread_index == b.thread_index,
                ),
                _ => {}
            }
        }
    }

    /// Runtime reject for adaptive RootActions that did not originate as
    /// Proposed targets in this frame. Mechanical families pass through.
    /// An executor cannot add or retarget Boost/Throttle/Freeze/ThreadQoS.
    pub fn filter_to_frame(
        frame: &ApolloDecisionFrame,
        actions: Vec<RootAction>,
    ) -> Vec<RootAction> {
        actions
            .into_iter()
            .filter(|action| match action {
                RootAction::BoostProcess {
                    pid,
                    name,
                    reason,
                    decision_reason,
                    start_sec,
                    start_usec,
                } => frame.actions.boost.proposed_value().is_some_and(|targets| {
                    targets.iter().any(|t| {
                        t.pid == *pid
                            && t.name == *name
                            && t.reason == *reason
                            && t.decision_reason == *decision_reason
                            && t.start_sec == *start_sec
                            && t.start_usec == *start_usec
                    })
                }),
                RootAction::ThrottleProcess {
                    pid,
                    name,
                    aggressive,
                    reason,
                    decision_reason,
                    start_sec,
                    start_usec,
                } => frame
                    .actions
                    .throttle
                    .proposed_value()
                    .is_some_and(|targets| {
                        targets.iter().any(|t| {
                            t.pid == *pid
                                && t.name == *name
                                && t.aggressive == *aggressive
                                && t.reason == *reason
                                && t.decision_reason == *decision_reason
                                && t.start_sec == *start_sec
                                && t.start_usec == *start_usec
                        })
                    }),
                RootAction::FreezeProcess {
                    pid,
                    name,
                    reason,
                    decision_reason,
                    start_sec,
                    start_usec,
                } => frame
                    .actions
                    .memory
                    .proposed_value()
                    .is_some_and(|targets| {
                        targets.iter().any(|t| {
                            t.pid == *pid
                                && t.name == *name
                                && t.reason == *reason
                                && t.decision_reason == *decision_reason
                                && t.start_sec == *start_sec
                                && t.start_usec == *start_usec
                        })
                    }),
                RootAction::SetThreadQoS {
                    pid,
                    name,
                    thread_index,
                    tier,
                    reason,
                    decision_reason,
                    affinity_tag,
                    start_sec,
                    start_usec,
                } => frame
                    .actions
                    .thread_qos
                    .proposed_value()
                    .is_some_and(|targets| {
                        targets.iter().any(|t| {
                            t.pid == *pid
                                && t.name == *name
                                && t.thread_index == *thread_index
                                && t.tier == *tier
                                && t.affinity_tag == *affinity_tag
                                && t.reason == *reason
                                && t.decision_reason == *decision_reason
                                && t.start_sec == *start_sec
                                && t.start_usec == *start_usec
                        })
                    }),
                _ => true,
            })
            .collect()
    }
}

/// Publish family priors for freeze/throttle scorer heads. Immature
/// families already return 1.0 from [`DistillPrior::tick_scale`].
pub fn publish_tick_scales(prior: &DistillPrior) {
    crate::engine::shadow_signals::set_distill_tick_scale_freeze(prior.tick_scale("freeze:"));
    crate::engine::shadow_signals::set_distill_tick_scale_throttle(prior.tick_scale("throttle:"));
}

pub fn publish_jepa_latent(z: Option<[f64; LATENT_DIM]>) {
    crate::engine::shadow_signals::set_jepa_latent(z);
}

pub fn publish_legacy_teachers(
    markov_confidence: f64,
    qos: bool,
    qos_pid: Option<u32>,
    prewarm: bool,
    prewarm_pid: Option<u32>,
    prewarm_app: Option<&str>,
) {
    crate::engine::shadow_signals::set_markov_confidence(markov_confidence);
    crate::engine::shadow_signals::set_qos_teacher(qos);
    crate::engine::shadow_signals::set_qos_pid(qos_pid);
    crate::engine::shadow_signals::set_prewarm_teacher(prewarm);
    crate::engine::shadow_signals::set_prewarm_target(prewarm_pid, prewarm_app);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audit_types::DecisionReason;

    fn production_half(src: &str) -> &str {
        src.split("#[cfg(test)]").next().unwrap_or(src)
    }

    fn perception_boost(pid: u32, name: &str) -> AdaptivePerception {
        let mut perception = AdaptivePerception::empty();
        perception.processes.push(ProcessObservation {
            pid,
            name: name.into(),
            interactive: true,
            acceleration_permitted: true,
            start_sec: 1,
            ..ProcessObservation::default()
        });
        perception
    }

    fn perception_freeze(pid: u32, name: &str) -> AdaptivePerception {
        let mut perception = AdaptivePerception::empty();
        perception.context = crate::engine::types::InteractiveContext::BackgroundPressure;
        perception.effective_context = crate::engine::types::InteractiveContext::BackgroundPressure;
        perception.memory_pressure = 0.95;
        perception.extreme_pressure = 0.78;
        perception.swap_delta_bps = 5.0 * 1024.0 * 1024.0;
        perception.processes.push(ProcessObservation {
            pid,
            name: name.into(),
            cpu: 1.0,
            rss: 400 * 1024 * 1024,
            can_freeze: true,
            start_sec: 3,
            ..ProcessObservation::default()
        });
        perception
    }

    fn freeze_action() -> RootAction {
        RootAction::FreezeProcess {
            pid: 2,
            name: "Idle".into(),
            reason: "test".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 0,
            start_usec: 0,
        }
    }

    fn boost_action() -> RootAction {
        RootAction::BoostProcess {
            pid: 1,
            name: "Editor".into(),
            reason: "test".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 0,
            start_usec: 0,
        }
    }

    #[test]
    fn production_does_not_actuate_or_name_a_provider() {
        let production = production_half(include_str!("cognitive_model.rs"));
        assert!(!production.contains("MutationAuthority"));
        assert!(!production.contains("execute_actions"));
        assert!(!production.contains("jev-latest"));
        assert!(!production.contains("api.typesafe.ai"));
        assert!(!production.contains("Jevlike"));
        assert!(!production.contains("ignore_survival"));
        assert!(!production.contains("unused: bool"));
        assert!(!production.contains("pub fn compose("));
        assert!(!production.contains("core_enabled"));
        assert!(!production.contains("fallback_legacy"));
        assert!(!production.contains("pub fn authorize("));
        assert!(!production.contains("from_legacy"));
    }

    #[test]
    fn unit_interval_rejects_invalid() {
        assert!(UnitInterval::new(f32::NAN).is_none());
        assert!(UnitInterval::new(-0.01).is_none());
        assert!(UnitInterval::new(1.01).is_none());
        assert!(UnitInterval::new(0.0).is_some());
        assert!(UnitInterval::new(1.0).is_some());
    }

    #[test]
    fn z_fail_closes_non_finite_jepa() {
        let mut dirty = [0.1f64; LATENT_DIM];
        dirty[3] = f64::NAN;
        let z = SharedZ::encode(0.4, 8, 16, 0.2, Some(dirty));
        assert!(z.jepa.is_none());
        assert!((z.pressure - 0.4).abs() < f32::EPSILON);
        assert!((z.ram_occupancy - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn high_pressure_without_intent_does_not_invent_freeze() {
        let z = SharedZ::encode(0.92, 15, 16, 0.8, None);
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &z,
            &TeacherEvidence::none(),
            &AdaptivePerception::empty(),
        );
        assert!(!frame.proposes_actuation());
        assert!(!frame.actions.memory.is_proposed());
        assert_eq!(frame.state.contract, COGNITIVE_CONTRACT);
        assert!(!frame.state.z_has_jepa);
        assert!(matches!(
            frame.predictions.future_state.decision,
            Decision::Unavailable(UnavailableReason::NoCandidate)
        ));
        assert!(CognitiveCore::materialize(&frame).is_empty());
    }

    #[test]
    fn native_future_head_follows_finite_jepa_z() {
        let z = SharedZ::encode(0.2, 4, 16, 0.1, Some([0.01; LATENT_DIM]));
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &z,
            &TeacherEvidence::none(),
            &AdaptivePerception::empty(),
        );
        assert!(frame.state.z_has_jepa);
        assert!(matches!(
            frame.predictions.future_state.decision,
            Decision::Proposed {
                value: SystemState::Encoded,
                ..
            }
        ));
        assert!(!frame.proposes_actuation());
    }

    #[test]
    fn unavailable_heads_are_not_a_success() {
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &SharedZ::empty(),
            &TeacherEvidence::none(),
            &AdaptivePerception::empty(),
        );
        assert!(!frame.actions.boost.is_proposed());
        assert!(!frame.actions.throttle.is_proposed());
        assert!(!frame.actions.memory.is_proposed());
        assert!(matches!(
            frame.actions.interaction_qos,
            Decision::Unavailable(UnavailableReason::NoCandidate)
        ));
        assert!(!frame.proposes_actuation());
        assert_eq!(frame.proposed_actions(), vec![ApolloAction::NoOp]);
        assert_eq!(frame.generation, GenerationId(0));
    }

    #[test]
    fn freeze_and_boost_heads_follow_perception_targets() {
        let mut perception = perception_boost(1, "Editor");
        let freeze = perception_freeze(2, "Idle");
        perception.context = freeze.context;
        perception.effective_context = freeze.effective_context;
        perception.memory_pressure = freeze.memory_pressure;
        perception.extreme_pressure = freeze.extreme_pressure;
        perception.swap_delta_bps = freeze.swap_delta_bps;
        perception.processes.extend(freeze.processes);
        let frame = CognitiveCore::decide(
            GenerationId(3),
            &SharedZ::empty(),
            &TeacherEvidence::none(),
            &perception,
        );
        assert!(frame.actions.boost.is_proposed());
        let freezes = frame.actions.memory.proposed_value().expect("freeze");
        assert_eq!(freezes[0].pid, 2);
        assert!(!frame.actions.throttle.is_proposed());
        assert!(frame.proposes_actuation());
        assert_eq!(frame.generation, GenerationId(3));
        let actions = CognitiveCore::materialize(&frame);
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            &actions[0],
            RootAction::BoostProcess { pid: 1, name, .. } if name == "Editor"
        ));
        assert!(matches!(
            &actions[1],
            RootAction::FreezeProcess { pid: 2, name, .. } if name == "Idle"
        ));
    }

    #[test]
    fn scorer_block_accept_does_not_propose_freeze() {
        let mut teachers = TeacherEvidence::none();
        teachers.freeze_gate = "scorer-override".to_string();
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &SharedZ::empty(),
            &teachers,
            &perception_freeze(2, "Idle"),
        );
        assert!(matches!(
            frame.actions.memory,
            Decision::Unavailable(UnavailableReason::ScorerBlockedAccept)
        ));
        assert!(!frame.proposes_actuation());
        assert!(CognitiveCore::materialize(&frame).is_empty());
    }

    #[test]
    fn distill_prior_does_not_veto_a_concrete_freeze_target() {
        let mut teachers = TeacherEvidence::none();
        teachers.freeze_gate = "delta".to_string();
        teachers.distill_freeze = Some(0.25);
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &SharedZ::empty(),
            &teachers,
            &perception_freeze(2, "Idle"),
        );
        assert!(frame.actions.memory.is_proposed());
        assert!(CognitiveCore::materialize(&frame)
            .iter()
            .any(|action| matches!(action, RootAction::FreezeProcess { pid: 2, .. })));
    }

    #[test]
    fn filter_drops_adaptive_actions_when_core_did_not_propose() {
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &SharedZ::empty(),
            &TeacherEvidence::none(),
            &AdaptivePerception::empty(),
        );
        let kept = CognitiveCore::filter_to_frame(&frame, vec![freeze_action(), boost_action()]);
        assert!(kept.is_empty());
    }

    #[test]
    fn commit_teacher_targets_lets_late_nominations_pass_filter() {
        let mut frame = CognitiveCore::decide(
            GenerationId(0),
            &SharedZ::empty(),
            &TeacherEvidence::none(),
            &AdaptivePerception::empty(),
        );
        let late = vec![
            freeze_action(),
            RootAction::ThrottleProcess {
                pid: 41,
                name: "Helper".into(),
                aggressive: false,
                reason: "cluster".into(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            },
            RootAction::SetThreadQoS {
                pid: 9,
                name: "Worker".into(),
                thread_index: 2,
                tier: "utility".into(),
                reason: "heuristic".into(),
                decision_reason: DecisionReason::ThreadQoSRouting,
                affinity_tag: None,
                start_sec: 0,
                start_usec: 0,
            },
        ];
        assert!(CognitiveCore::filter_to_frame(&frame, late.clone()).is_empty());
        CognitiveCore::commit_teacher_targets(&mut frame, &late);
        assert!(frame.actions.memory.is_proposed());
        assert!(frame.actions.throttle.is_proposed());
        assert!(frame.actions.thread_qos.is_proposed());
        let kept = CognitiveCore::filter_to_frame(&frame, late);
        assert_eq!(kept.len(), 3);
    }

    #[test]
    fn idle_perception_is_no_candidate_not_a_federation() {
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &SharedZ::empty(),
            &TeacherEvidence::none(),
            &AdaptivePerception::empty(),
        );
        assert_eq!(frame.state.contract, COGNITIVE_CONTRACT);
        assert_eq!(frame.decision_kind(), "no-candidate");
        assert!(frame.proposed_head_label().is_empty());
    }

    #[test]
    fn filter_keeps_non_cognitive_families() {
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &SharedZ::empty(),
            &TeacherEvidence::none(),
            &AdaptivePerception::empty(),
        );
        let sysctl = RootAction::set_sysctl(
            "kern.maxfiles",
            "1024",
            "t",
            DecisionReason::PressureContext,
        );
        let kept = CognitiveCore::filter_to_frame(&frame, vec![sysctl]);
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn executor_cannot_retarget_a_proposed_boost() {
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &SharedZ::empty(),
            &TeacherEvidence::none(),
            &perception_boost(1, "Editor"),
        );
        let sneaky = RootAction::BoostProcess {
            pid: 99,
            name: "Editor".into(),
            reason: "forged".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 0,
            start_usec: 0,
        };
        let kept = CognitiveCore::filter_to_frame(&frame, vec![sneaky]);
        assert!(kept.is_empty());
        let materialized = CognitiveCore::materialize(&frame);
        assert_eq!(materialized.len(), 1);
        assert!(matches!(
            materialized[0],
            RootAction::BoostProcess { pid: 1, .. }
        ));
    }

    #[test]
    fn g3_distills_markov_qos_janelia_and_aux_without_inventing_freeze() {
        let mut teachers = TeacherEvidence::none();
        teachers.qos = true;
        teachers.qos_pid = Some(7);
        teachers.prewarm = true;
        teachers.prewarm_app = Some("Preview".into());
        teachers.prewarm_pid = Some(8);
        teachers.markov_confidence = Some(0.72);
        teachers.janelia_seen = 4;
        teachers.p_oom_30s = Some(0.55);
        let z = SharedZ::encode(0.88, 14, 16, 0.4, Some([0.02; LATENT_DIM]));
        let frame =
            CognitiveCore::decide(GenerationId(0), &z, &teachers, &AdaptivePerception::empty());
        assert!(frame.actions.interaction_qos.is_proposed());
        assert_eq!(
            frame.actions.interaction_qos.proposed_value().unwrap().pid,
            Some(7)
        );
        assert!(frame.actions.prewarm.is_proposed());
        assert_eq!(frame.actions.prewarm.proposed_value().unwrap().pid, Some(8));
        assert!(frame.actions.resource_policy.is_proposed());
        assert!(frame.state.janelia_memory);
        assert!(frame.state.z_has_jepa);
        assert!(!frame.actions.memory.is_proposed());
        assert!(!frame.proposes_actuation());
        teachers.markov_confidence = Some(0.10);
        let flat =
            CognitiveCore::decide(GenerationId(0), &z, &teachers, &AdaptivePerception::empty());
        assert!(
            flat.actions.prewarm.is_proposed(),
            "teacher-backed prewarm must stay Proposed below Gold CONFIDENCE_USE"
        );
        teachers.prewarm_pid = None;
        teachers.prewarm_app = None;
        let empty_target =
            CognitiveCore::decide(GenerationId(0), &z, &teachers, &AdaptivePerception::empty());
        assert!(!empty_target.actions.prewarm.is_proposed());
        teachers.prewarm_pid = Some(8);
        teachers.prewarm_app = Some("Preview".into());
        teachers.markov_confidence = None;
        let no_gold =
            CognitiveCore::decide(GenerationId(0), &z, &teachers, &AdaptivePerception::empty());
        assert!(no_gold.actions.prewarm.is_proposed());
    }

    #[test]
    fn action_space_has_no_governance_bypass() {
        let names = [
            "Boost",
            "Throttle",
            "Prewarm",
            "InteractionQoS",
            "Memory",
            "ThreadQoS",
            "ResourcePolicy",
            "NoOp",
        ];
        let production = production_half(include_str!("cognitive_model.rs"));
        let start = production
            .find("pub enum ApolloAction")
            .expect("action space");
        let body = &production[start..];
        let end = body.find("pub struct ActionHeads").unwrap_or(body.len());
        let enum_src = &body[..end];
        for name in names {
            assert!(enum_src.contains(name), "{name}");
        }
        assert!(!enum_src.contains("Survival"));
        assert!(!enum_src.contains("Safety"));
        assert!(!enum_src.contains("Ignore"));
    }

    #[test]
    fn publish_tick_scales_does_not_invent_a_mature_prior() {
        let prior = DistillPrior::default();
        publish_tick_scales(&prior);
        let freeze = crate::engine::shadow_signals::get_distill_tick_scale_freeze();
        assert_eq!(freeze, Some(1.0));
        assert!(freeze.unwrap() >= crate::engine::gold_distill::TICK_ABSTAIN);
    }

    #[test]
    fn unavailable_qos_and_prewarm_do_not_materialize() {
        let frame = CognitiveCore::decide(
            GenerationId(0),
            &SharedZ::empty(),
            &TeacherEvidence::none(),
            &AdaptivePerception::empty(),
        );
        assert!(!frame.actions.prewarm.is_proposed());
        assert!(!frame.actions.interaction_qos.is_proposed());
        assert!(CognitiveCore::materialize(&frame).iter().all(|a| !matches!(
            a,
            RootAction::BoostProcess { .. }
                | RootAction::ThrottleProcess { .. }
                | RootAction::FreezeProcess { .. }
        )));
    }
}

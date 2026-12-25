//! Causal recursive self-improvement runtime.
//!
//! Maps Theseus L1–L5 (Duan et al. 2026, arXiv:2609.11873) onto Apollo:
//! L1 executes a prescribed optional-work overlay, L2 selects a Foundry
//! family from replay mix, L3 waits for family-specific replay kinds and
//! distinct canary strata, L4 deploys a generation and withholds it when
//! the environment trips abort, L5 may raise conservative improver knobs
//! (extra canary windows, stricter strategy majority, higher Foundry floor).
//! The decision nucleus (Scoring, Thresholds, Policies, Arbitration,
//! PredictionCalibration) is parameter-only: more cost/uncertainty, tighter
//! overflow bands, REJECT-only override, discounted predictions. StableCore
//! stays refused. HCI does not enter AIS.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::engine::decision_ledger::{ActuatorDecisionEvent, ActuatorDecisionOutcome};
use crate::engine::dream_replay::{DreamBranch, DreamReplay, DreamReplayStatus, DreamScope};
use crate::engine::evolvable::{
    bounded_optional_cadence_source, compile_isolated_rust, CandidateArtifact, EvolvableSurface,
    StableCore,
};
use crate::engine::exploration_scheduler::{ActionClass, ExplorationArm};
use crate::engine::micro_canary::{
    opaque_stratum_hash, ArmDecision, ExpectedEffect, ExperimentIntent, MicroCanary,
};
use crate::engine::reflex::ReflexTrigger;
use crate::engine::reflex_matcher::{
    kind_from_name, kind_on_menu, ReflexMatcher, ReflexPolicy, ReflexPolicyOrigin,
};
use crate::engine::self_improvement_foundry::{
    ImprovementCandidate, ImprovementFamily, ReplayEpisode, ReplayKind, ReplayVerdict,
    SelfImprovementFoundry,
};
use crate::engine::telemetry_medallion::ActuatorFamily;

const RSI_SCHEMA_VERSION: u16 = 2;
const MAX_PERSISTED_BYTES: u64 = 256 * 1024;
const MAX_GENERATIONS: usize = 8;
const MAX_CANDIDATES: usize = 16;
const MAX_SCARS: usize = 32;
const MAX_HYPOTHESIS_BYTES: usize = 240;
const MIN_REPLAY_EPISODES: usize = 4;
// One completed treatment/control pair from the real MicroCanary. A pair is
// the causal unit; EvidencePromotion still refuses a single unpaired sample.
const MIN_CANARY_ARMS: u64 = 1;
const MIN_CANARY_WINDOWS: usize = 2;
/// Same pressure abort the daemon already uses before overlay work.
const RSI_OPTIONAL_PRESSURE: f64 = 0.65;

/// Split observe from admit so a running canary can collect windows under
/// Continuity Protected (media, `max_workers > 0`, speculation off) without
/// unparking Foundry/JEPA-forecast admits or lowering [`MIN_CANARY_WINDOWS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RsiWorkGates {
    pub observe: bool,
    pub admit: bool,
    pub keep_canary_live: bool,
}

pub fn rsi_work_gates(
    enabled: bool,
    memory_pressure: f64,
    kill_switch: bool,
    sleeping: bool,
    speculation_allowed: bool,
    max_workers: usize,
    canary_running: bool,
) -> RsiWorkGates {
    let observe = enabled
        && memory_pressure < RSI_OPTIONAL_PRESSURE
        && !kill_switch
        && !sleeping
        && max_workers > 0;
    RsiWorkGates {
        observe,
        admit: observe && speculation_allowed,
        keep_canary_live: observe && canary_running,
    }
}

impl RsiWorkGates {
    /// Receipts and a running canary follow observation. Admission stays
    /// closed while Continuity withholds speculation, and that closure must
    /// not erase a measurement that observation is still allowed to join.
    pub fn observation_interrupted(self, pressure_valid: bool) -> bool {
        !self.observe || !pressure_valid
    }
}

/// Live-host promotion ceiling. Shared by MutationAuthority and the daemon.
pub const PROMOTION_P95_MS: f64 = 75.0;
const CANDIDATE_TTL_CYCLES: u64 = 10_000;
const MAX_GENERATION_DEPTH: u64 = 8;
/// Theseus Figure 2: the last green frame (improve the improver) stays gray.
const AUTONOMY_CEILING: RsiAutonomyLevel = RsiAutonomyLevel::L5Meta;
/// Max optional-budget shrink used as the HCI denominator (same as overlay clamp).
const HCI_HEADROOM: f64 = 0.50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GenerationId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CandidateId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MutationId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RsiLifecycle {
    Proposed,
    Materializing,
    BuildRejected,
    ReplayRejected,
    Shadow,
    CanaryPending,
    CanaryRunning,
    EvidencePending,
    SurvivalPending,
    PromotionPending,
    Promoted,
    Rejected,
    RolledBack,
    Expired,
}

impl RsiLifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Materializing => "materializing",
            Self::BuildRejected => "build-rejected",
            Self::ReplayRejected => "replay-rejected",
            Self::Shadow => "shadow",
            Self::CanaryPending => "canary-pending",
            Self::CanaryRunning => "canary-running",
            Self::EvidencePending => "evidence-pending",
            Self::SurvivalPending => "survival-pending",
            Self::PromotionPending => "promotion-pending",
            Self::Promoted => "promoted",
            Self::Rejected => "rejected",
            Self::RolledBack => "rolled-back",
            Self::Expired => "expired",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::BuildRejected
                | Self::ReplayRejected
                | Self::Promoted
                | Self::Rejected
                | Self::RolledBack
                | Self::Expired
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProposalOrigin {
    MetaLearn,
    Foundry,
    Janelia,
    Jepa,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GeneratingSignal {
    MetaEffectiveness,
    FoundryOptionalCost,
    JaneliaEligibility,
    CoreQuality,
    JepaResidual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RsiMotive {
    StuckExplore,
    ConvergedSlow,
    OptionalWorkWithoutValue,
    JaneliaEligible,
    PoorlyModeledRegime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RsiEvidenceGrade {
    None,
    Promising,
    Replicated,
    CausallySupported,
    Bounded,
    Safe,
    Promotable,
}

impl RsiEvidenceGrade {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Promising => "promising",
            Self::Replicated => "replicated",
            Self::CausallySupported => "causally-supported",
            Self::Bounded => "bounded",
            Self::Safe => "safe",
            Self::Promotable => "promotable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RollbackReason {
    Regression,
    Crash,
    Thermal,
    Latency,
    Fluidity,
    ConfidenceCollapse,
    Invariant,
    AdverseEvidence,
    Operator,
}

/// Theseus autonomy levels. Operating level is derived from the live loop;
/// the ceiling is compile-time L4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RsiAutonomyLevel {
    #[serde(rename = "l1-execution")]
    L1Execution,
    #[serde(rename = "l2-strategy")]
    L2Strategy,
    #[serde(rename = "l3-experience")]
    L3Experience,
    #[serde(rename = "l4-deployment")]
    L4Deployment,
    #[serde(rename = "l5-meta")]
    L5Meta,
}

impl Default for RsiAutonomyLevel {
    fn default() -> Self {
        Self::L1Execution
    }
}

impl RsiAutonomyLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::L1Execution => "l1-execution",
            Self::L2Strategy => "l2-strategy",
            Self::L3Experience => "l3-experience",
            Self::L4Deployment => "l4-deployment",
            Self::L5Meta => "l5-meta",
        }
    }

    pub fn as_short(self) -> &'static str {
        match self {
            Self::L1Execution => "l1",
            Self::L2Strategy => "l2",
            Self::L3Experience => "l3",
            Self::L4Deployment => "l4",
            Self::L5Meta => "l5",
        }
    }
}

impl RollbackReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Regression => "regression",
            Self::Crash => "crash",
            Self::Thermal => "thermal",
            Self::Latency => "latency",
            Self::Fluidity => "fluidity",
            Self::ConfidenceCollapse => "confidence-collapse",
            Self::Invariant => "invariant",
            Self::AdverseEvidence => "adverse-evidence",
            Self::Operator => "operator",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RsiClock {
    pub cycle: u64,
    pub unix_ms: u64,
}

/// Live survival snapshot presented to [`MutationAuthority`]. None of these
/// values can invent evidence; they can only refuse a promotion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PromotionGuards {
    pub p95_ms: f64,
    pub thermal: bool,
    pub fluidity_degraded: bool,
    pub swap_danger: bool,
    pub survival_health_ok: bool,
    /// A newly accepted C6 EvidencePromotion exists that has not already been
    /// consumed by a committed RSI generation. This is a necessary guard only:
    /// it does not alter canary grade, causal attribution, Survival, or hashes.
    pub promoted_evidence_available: bool,
    /// Scored host UX has a healthy streak at the unchanged latency minimum.
    /// Unmeasured and regressed UX both refuse promotion. This does not change
    /// canary window or evidence minima.
    pub ux_expansion_ready: bool,
}

impl PromotionGuards {
    pub fn nominal() -> Self {
        Self {
            p95_ms: 40.0,
            thermal: false,
            fluidity_degraded: false,
            swap_danger: false,
            survival_health_ok: true,
            promoted_evidence_available: true,
            ux_expansion_ready: true,
        }
    }

    fn promotion_reason(self) -> Option<&'static str> {
        if !self.p95_ms.is_finite() || self.p95_ms >= PROMOTION_P95_MS {
            return Some("p95-guard");
        }
        if self.thermal {
            return Some("thermal-guard");
        }
        if self.fluidity_degraded {
            return Some("fluidity-guard");
        }
        if self.swap_danger {
            return Some("swap-guard");
        }
        if !self.survival_health_ok {
            return Some("survival-not-ready");
        }
        if !self.promoted_evidence_available {
            return Some("promoted-evidence-missing");
        }
        if !self.ux_expansion_ready {
            return Some("ux-guard");
        }
        None
    }
}

impl RsiClock {
    /// A durable clock must survive a daemon restart. Monotonic uptime is only
    /// valid inside one process and would otherwise make restored RSI state
    /// reject every new event until the old uptime had elapsed again.
    pub fn wall_now(cycle: u64) -> Self {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        Self { cycle, unix_ms }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateProposal {
    pub candidate_id: CandidateId,
    pub parent_generation: GenerationId,
    pub origin: ProposalOrigin,
    pub motive: RsiMotive,
    pub generating_signal: GeneratingSignal,
    pub surface: EvolvableSurface,
    pub hypothesis: String,
    pub proposed_delta: f64,
    pub abort_if_thermal: bool,
    pub abort_if_pressure: f64,
    pub estimated_cost: f64,
    pub confidence: f64,
    pub created_cycle: u64,
    pub rust_source: Option<String>,
    pub core_target: Option<StableCore>,
}

impl CandidateProposal {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.hypothesis.trim().is_empty() || self.hypothesis.len() > MAX_HYPOTHESIS_BYTES {
            return Err("hypothesis");
        }
        if !self.proposed_delta.is_finite() || !(-1.0..0.0).contains(&self.proposed_delta) {
            return Err("proposed-delta");
        }
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err("confidence");
        }
        if !self.estimated_cost.is_finite() || self.estimated_cost < 0.0 {
            return Err("estimated-cost");
        }
        if !self.abort_if_pressure.is_finite() || !(0.0..=1.0).contains(&self.abort_if_pressure) {
            return Err("abort-pressure");
        }
        if self.core_target.is_some() {
            return Err("stable-core");
        }
        if (self.surface.is_bounded_meta() || self.surface.is_bounded_core())
            && self.rust_source.is_some()
        {
            return Err("autonomy-ceiling");
        }
        if self.surface.is_forbidden_policy() {
            return Err("autonomy-ceiling");
        }
        if !self.surface.is_parameter_surface() && self.rust_source.is_none() {
            return Err("surface-not-evolvable-yet");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CanaryWindow {
    pub stratum: u64,
    pub treatment_cycles: u64,
    pub control_cycles: u64,
    pub treatment_optional_cost: f64,
    pub control_optional_cost: f64,
    pub treatment_p95_ms: f64,
    pub control_p95_ms: f64,
    pub treatment_thermal: bool,
    pub control_thermal: bool,
    pub treatment_fluidity: f64,
    pub control_fluidity: f64,
    #[serde(default)]
    pub created_cycle: u64,
}

impl Default for CanaryWindow {
    fn default() -> Self {
        Self {
            stratum: 0,
            treatment_cycles: 0,
            control_cycles: 0,
            treatment_optional_cost: 0.0,
            control_optional_cost: 0.0,
            treatment_p95_ms: 0.0,
            control_p95_ms: 0.0,
            treatment_thermal: false,
            control_thermal: false,
            treatment_fluidity: 0.0,
            control_fluidity: 0.0,
            created_cycle: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CanarySample {
    pub treatment_cycles: u64,
    pub control_cycles: u64,
    pub treatment_optional_cost: f64,
    pub control_optional_cost: f64,
    pub treatment_p95_ms: f64,
    pub control_p95_ms: f64,
    pub treatment_thermal: bool,
    pub control_thermal: bool,
    pub treatment_fluidity: f64,
    pub control_fluidity: f64,
    /// Stratum shared by every arm sample currently accumulated. If the host
    /// crosses pressure/thermal/interaction strata before an arm resolves, the
    /// partial pair is censored instead of mixing unlike treatment/control data.
    pub active_stratum: Option<u64>,
    pub last_arm_treatment: Option<bool>,
    pub arm_issue_cycle: u64,
    pub experiment_id: String,
    pub windows: Vec<CanaryWindow>,
}

impl Default for CanarySample {
    fn default() -> Self {
        Self {
            treatment_cycles: 0,
            control_cycles: 0,
            treatment_optional_cost: 0.0,
            control_optional_cost: 0.0,
            treatment_p95_ms: 0.0,
            control_p95_ms: 0.0,
            treatment_thermal: false,
            control_thermal: false,
            treatment_fluidity: 0.0,
            control_fluidity: 0.0,
            active_stratum: None,
            last_arm_treatment: None,
            arm_issue_cycle: 0,
            experiment_id: String::new(),
            windows: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RsiCandidate {
    pub proposal: CandidateProposal,
    pub lifecycle: RsiLifecycle,
    pub artifact: Option<CandidateArtifact>,
    pub replay: Option<ReplayVerdict>,
    pub shadow_recorded: bool,
    pub shadow_counterfactual_cost: f64,
    pub canary: CanarySample,
    pub grade: RsiEvidenceGrade,
    pub independent_metric_ok: bool,
    pub survival_ok: bool,
    pub regression: bool,
    pub mutation_id: Option<MutationId>,
    pub attribution: Option<RsiAttribution>,
    pub last_cycle: u64,
    pub last_unix_ms: u64,
    pub discovery_scope: Option<DreamScope>,
    pub discovery_regime: ReplayKind,
    pub discovery_recorded: bool,
}

impl Default for RsiCandidate {
    fn default() -> Self {
        Self {
            proposal: CandidateProposal {
                candidate_id: CandidateId(0),
                parent_generation: GenerationId(0),
                origin: ProposalOrigin::Foundry,
                motive: RsiMotive::OptionalWorkWithoutValue,
                generating_signal: GeneratingSignal::FoundryOptionalCost,
                surface: EvolvableSurface::OptionalCadence,
                hypothesis: "unset".to_string(),
                proposed_delta: -0.10,
                abort_if_thermal: true,
                abort_if_pressure: 0.65,
                estimated_cost: 0.0,
                confidence: 0.0,
                created_cycle: 0,
                rust_source: None,
                core_target: None,
            },
            lifecycle: RsiLifecycle::Rejected,
            artifact: None,
            replay: None,
            shadow_recorded: false,
            shadow_counterfactual_cost: 0.0,
            canary: CanarySample::default(),
            grade: RsiEvidenceGrade::None,
            independent_metric_ok: false,
            survival_ok: false,
            regression: false,
            mutation_id: None,
            attribution: None,
            last_cycle: 0,
            last_unix_ms: 0,
            discovery_scope: None,
            discovery_regime: ReplayKind::Normal,
            discovery_recorded: false,
        }
    }
}

impl RsiCandidate {
    fn budget_scale(&self) -> f64 {
        (1.0 + self.proposal.proposed_delta).clamp(0.50, 1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RsiGeneration {
    pub id: GenerationId,
    pub parent: Option<GenerationId>,
    pub mutation: Option<MutationId>,
    pub artifact_hash: u64,
    pub delta: f64,
    pub surface: EvolvableSurface,
    pub activated_cycle: u64,
    pub rollback_target: Option<GenerationId>,
    #[serde(default)]
    pub autonomy: RsiAutonomyLevel,
    #[serde(default = "default_abort_thermal")]
    pub abort_if_thermal: bool,
    #[serde(default = "default_abort_pressure")]
    pub abort_if_pressure: f64,
}

fn default_abort_thermal() -> bool {
    true
}

fn default_abort_pressure() -> f64 {
    0.65
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RsiScar {
    pub mutation: MutationId,
    pub artifact_hash: u64,
    pub from: GenerationId,
    pub to: GenerationId,
    pub reason: RollbackReason,
    pub cycle: u64,
}

/// Durable answer to "what change produced what result". Not an
/// `AttributedOutcome`: that type is sealed in `credit_assignment`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RsiAttribution {
    pub experiment_id: String,
    pub metric_name: String,
    pub treatment_value: f64,
    pub control_value: f64,
    pub treatment_cycles: u64,
    pub control_cycles: u64,
    pub confounders: Vec<String>,
    pub created_cycle: u64,
    #[serde(default)]
    pub candidate_id: u64,
    #[serde(default)]
    pub artifact_hash: u64,
    #[serde(default)]
    pub parent_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RsiStatus {
    pub enabled: bool,
    pub active_generation: u64,
    pub parent_generation: Option<u64>,
    pub lifecycle: String,
    pub pending: u64,
    pub in_shadow: u64,
    pub in_canary: u64,
    pub rejected: u64,
    pub promoted: u64,
    pub rollbacks: u64,
    pub evidence_grade: String,
    pub mutations_this_hour: u64,
    pub last_causal_improvement: Option<u64>,
    pub last_rejection: String,
    pub overlay_scale: f64,
    /// Why a durable generation is not live. Empty when idle or already
    /// promoted. Never a sticky policy slogan.
    pub promotion_blocker: String,
    /// Theseus operating level of the live loop (`l1-execution` … `l5-meta`).
    pub autonomy: String,
    /// Compile-time ceiling. Bounded L5 and the decision nucleus are live;
    /// StableCore stays refused.
    pub autonomy_ceiling: String,
    /// Headroom-Closed Index analog, 0–100. Not copied into AIS.
    pub hci: u8,
    pub hci_basis: String,
    pub experience_need: String,
    pub strategy_family: String,
    pub dream: DreamReplayStatus,
    /// Open candidate identity. Zero when idle.
    #[serde(default)]
    pub candidate_id: u64,
    #[serde(default)]
    pub canary_windows: u64,
    #[serde(default)]
    pub canary_windows_needed: u64,
    /// Completed paired-canary evidence only. These exclude the in-progress
    /// arm so consumers never mistake a half-window for benchmark evidence.
    #[serde(default)]
    pub canary_treatment_cycles: u64,
    #[serde(default)]
    pub canary_control_cycles: u64,
    #[serde(default)]
    pub canary_treatment_p95_ms: f64,
    #[serde(default)]
    pub canary_control_p95_ms: f64,
    #[serde(default)]
    pub canary_treatment_fluidity: f64,
    #[serde(default)]
    pub canary_control_fluidity: f64,
    #[serde(default)]
    pub canary_treatment_thermal: bool,
    #[serde(default)]
    pub canary_control_thermal: bool,
    /// `pending` until attribution exists; then `supported`.
    #[serde(default)]
    pub causal: String,
    #[serde(default)]
    pub bounded: bool,
    #[serde(default)]
    pub survival_ok: bool,
    #[serde(default)]
    pub shadow_ok: bool,
    #[serde(default)]
    pub artifact_hash_ok: bool,
    /// Why a running canary is not closing a window. Empty once a real
    /// optional-work arm is credited. Never a substitute for a window.
    #[serde(default)]
    pub canary_hold: String,
}

impl Default for RsiStatus {
    fn default() -> Self {
        Self {
            enabled: true,
            active_generation: 0,
            parent_generation: None,
            lifecycle: "idle".to_string(),
            pending: 0,
            in_shadow: 0,
            in_canary: 0,
            rejected: 0,
            promoted: 0,
            rollbacks: 0,
            evidence_grade: RsiEvidenceGrade::None.as_str().to_string(),
            mutations_this_hour: 0,
            last_causal_improvement: None,
            last_rejection: String::new(),
            overlay_scale: 1.0,
            promotion_blocker: String::new(),
            autonomy: RsiAutonomyLevel::L1Execution.as_str().to_string(),
            autonomy_ceiling: AUTONOMY_CEILING.as_str().to_string(),
            hci: 0,
            hci_basis: "open".to_string(),
            experience_need: String::new(),
            strategy_family: "none".to_string(),
            dream: DreamReplayStatus::default(),
            candidate_id: 0,
            canary_windows: 0,
            canary_windows_needed: MIN_CANARY_WINDOWS as u64,
            canary_treatment_cycles: 0,
            canary_control_cycles: 0,
            canary_treatment_p95_ms: 0.0,
            canary_control_p95_ms: 0.0,
            canary_treatment_fluidity: 0.0,
            canary_control_fluidity: 0.0,
            canary_treatment_thermal: false,
            canary_control_thermal: false,
            causal: "pending".to_string(),
            bounded: false,
            survival_ok: false,
            shadow_ok: false,
            artifact_hash_ok: false,
            canary_hold: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedRsi {
    schema_version: u16,
    enabled: bool,
    active: GenerationId,
    generations: Vec<RsiGeneration>,
    candidates: Vec<RsiCandidate>,
    scars: Vec<RsiScar>,
    next_candidate: u64,
    next_mutation: u64,
    mutations_this_hour: u64,
    hour_started_unix_ms: u64,
    last_unix_ms: u64,
    compile_budget_remaining: u8,
    last_causal_improvement: Option<u64>,
    last_rejection: String,
    #[serde(default)]
    promoted_evidence_consumed_total: u64,
    #[serde(default)]
    episodes: Vec<ReplayEpisode>,
}

#[derive(Debug, Clone, Copy)]
struct MetaKnobs {
    extra_canary_windows: u8,
    strategy_majority_q: u8,
    foundry_cost_floor_ms: f64,
}

impl Default for MetaKnobs {
    fn default() -> Self {
        Self {
            extra_canary_windows: 0,
            strategy_majority_q: 50,
            foundry_cost_floor_ms: 4.0,
        }
    }
}

impl MetaKnobs {
    fn from_generation(surface: EvolvableSurface, delta: f64) -> Self {
        if !surface.is_bounded_meta() || !delta.is_finite() {
            return Self::default();
        }
        let magnitude = (-delta).clamp(0.0, 0.50);
        match surface {
            EvolvableSurface::ExperimentStrategy => Self {
                extra_canary_windows: ((magnitude / 0.10).round() as u8).clamp(1, 2),
                ..Self::default()
            },
            EvolvableSurface::LearningOperators => Self {
                strategy_majority_q: (50.0 + magnitude * 50.0).round() as u8,
                ..Self::default()
            },
            EvolvableSurface::CandidateGeneration => Self {
                foundry_cost_floor_ms: (4.0 + magnitude * 20.0).clamp(4.0, 8.0),
                ..Self::default()
            },
            _ => Self::default(),
        }
    }
}

/// Conservative decision-nucleus knobs. Every field is an *increase* in
/// caution: more cost/uncertainty, a higher accept bar, tighter overflow
/// bands, a closer REJECT-only override, discounted predictions.
/// None of these can make PolicyScorer override a gate-reject.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CoreKnobs {
    pub lambda_cost_add: f64,
    pub lambda_unc_add: f64,
    pub threshold_add: f64,
    pub tighten: f64,
    pub reject_relax: f64,
    pub prediction_discount: f64,
}

impl Default for CoreKnobs {
    fn default() -> Self {
        Self {
            lambda_cost_add: 0.0,
            lambda_unc_add: 0.0,
            threshold_add: 0.0,
            tighten: 0.0,
            reject_relax: 0.0,
            prediction_discount: 0.0,
        }
    }
}

impl CoreKnobs {
    fn from_generation(surface: EvolvableSurface, delta: f64) -> Self {
        if !surface.is_bounded_core() || !delta.is_finite() {
            return Self::default();
        }
        let magnitude = (-delta).clamp(0.0, 0.50);
        match surface {
            EvolvableSurface::Scoring => Self {
                lambda_cost_add: (magnitude * 0.50).clamp(0.0, 0.25),
                lambda_unc_add: (magnitude * 0.30).clamp(0.0, 0.15),
                ..Self::default()
            },
            EvolvableSurface::Thresholds => Self {
                tighten: (magnitude * 0.30).clamp(0.0, 0.03),
                ..Self::default()
            },
            EvolvableSurface::Policies => Self {
                threshold_add: (magnitude * 0.50).clamp(0.0, 0.05),
                ..Self::default()
            },
            EvolvableSurface::Arbitration => Self {
                reject_relax: (magnitude * 0.50).clamp(0.0, 0.05),
                ..Self::default()
            },
            EvolvableSurface::PredictionCalibration => Self {
                prediction_discount: (magnitude * 0.30).clamp(0.0, 0.15),
                ..Self::default()
            },
            _ => Self::default(),
        }
    }

    pub fn is_active(self) -> bool {
        self.lambda_cost_add > 0.0
            || self.lambda_unc_add > 0.0
            || self.threshold_add > 0.0
            || self.tighten > 0.0
            || self.reject_relax > 0.0
            || self.prediction_discount > 0.0
    }
}

#[derive(Debug, Clone)]
pub struct RsiRuntime {
    enabled: bool,
    active: GenerationId,
    generations: Vec<RsiGeneration>,
    candidates: Vec<RsiCandidate>,
    scars: Vec<RsiScar>,
    next_candidate: u64,
    next_mutation: u64,
    mutations_this_hour: u64,
    hour_started_unix_ms: u64,
    last_unix_ms: u64,
    compile_budget_remaining: u8,
    last_causal_improvement: Option<u64>,
    last_rejection: String,
    /// Monotonic count of accepted EvidencePromotion records already consumed
    /// by committed generations. Durable so restart cannot reuse one promotion
    /// as authority for another generation.
    promoted_evidence_consumed_total: u64,
    foundry: SelfImprovementFoundry,
    canary: MicroCanary,
    episodes: Vec<ReplayEpisode>,
    environment_thermal: bool,
    environment_pressure: f64,
    dream: DreamReplay,
    dream_admission_allowed: bool,
    /// Live SurvE health. Not persisted: a restored runtime re-reads it.
    survival_health_ok: bool,
    /// Diagnostic only. Not persisted and not a window.
    canary_hold: String,
    /// Live capability graph revision. Not persisted: boot rebinds it
    /// before Foundry rebuild so a cycle number is never stored as revision.
    capability_revision: u64,
}

impl Default for RsiRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl RsiRuntime {
    pub fn new() -> Self {
        let mut canary = MicroCanary::new(1);
        canary.enable();
        Self {
            enabled: true,
            active: GenerationId(0),
            generations: vec![RsiGeneration {
                id: GenerationId(0),
                parent: None,
                mutation: None,
                artifact_hash: 0,
                delta: 0.0,
                surface: EvolvableSurface::OptionalCadence,
                activated_cycle: 0,
                rollback_target: None,
                autonomy: RsiAutonomyLevel::L1Execution,
                abort_if_thermal: true,
                abort_if_pressure: 0.65,
            }],
            candidates: Vec::new(),
            scars: Vec::new(),
            next_candidate: 1,
            next_mutation: 1,
            mutations_this_hour: 0,
            hour_started_unix_ms: 0,
            last_unix_ms: 0,
            compile_budget_remaining: 0,
            last_causal_improvement: None,
            last_rejection: String::new(),
            promoted_evidence_consumed_total: 0,
            foundry: SelfImprovementFoundry::default(),
            canary,
            episodes: Vec::new(),
            environment_thermal: false,
            environment_pressure: 0.0,
            dream: DreamReplay::default(),
            dream_admission_allowed: false,
            survival_health_ok: true,
            canary_hold: String::new(),
            capability_revision: 1,
        }
    }

    pub fn set_survival_health_ok(&mut self, ok: bool) {
        self.survival_health_ok = ok;
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.dream_admission_allowed = false;
            if let Some(scope) = self.dream.scope() {
                self.dream.set_context(scope, false);
            }
        }
    }

    pub fn set_discovery_context(&mut self, scope: DreamScope, allowed: bool) {
        self.capability_revision = scope.capability_revision;
        self.dream_admission_allowed = allowed && self.enabled;
        self.dream.set_context(scope, self.dream_admission_allowed);
    }

    fn foundry_capability_revision(&self) -> u64 {
        self.capability_revision
    }

    /// All producers are queried before admission so Foundry cannot hide JEPA.
    /// This chooses investigation order only; it does not advance evidence gates.
    pub fn admit_next_proposal(
        &mut self,
        proposals: [Option<CandidateProposal>; 4],
        clock: RsiClock,
    ) -> Result<Option<CandidateId>, &'static str> {
        self.observe_clock(clock)?;
        if !self.enabled || !self.dream_admission_allowed || self.open_count() > 0 {
            return Ok(None);
        }
        let mut eligible = [false; 4];
        for proposal in proposals.iter().flatten() {
            if proposal.validate().is_ok() {
                if let Some(branch) = discovery_branch(proposal) {
                    eligible[branch.index()] = true;
                }
            }
        }
        let regime = self.episodes.last().map(|e| e.kind).unwrap_or_default();
        let selected = self.dream.choose(eligible, regime).or_else(|| {
            // Unknown installation identity disables replay, not baseline RSI.
            [
                DreamBranch::Foundry,
                DreamBranch::Core,
                DreamBranch::Meta,
                DreamBranch::Jepa,
            ]
            .into_iter()
            .find(|branch| eligible[branch.index()])
        });
        let proposal = proposals
            .into_iter()
            .flatten()
            .find(|proposal| proposal.validate().is_ok() && discovery_branch(proposal) == selected);
        proposal
            .map(|proposal| self.ingest_proposal(proposal, clock))
            .transpose()
    }

    pub fn set_compile_budget(&mut self, budget: u8) {
        self.compile_budget_remaining = budget;
    }

    pub fn active_generation(&self) -> GenerationId {
        self.active
    }

    pub fn canary_running(&self) -> bool {
        self.open_candidate()
            .is_some_and(|c| c.lifecycle == RsiLifecycle::CanaryRunning)
    }

    fn current_lifecycle(&self) -> &'static str {
        self.open_candidate()
            .map_or("idle", |c| c.lifecycle.as_str())
    }

    pub fn promoted_evidence_consumed_total(&self) -> u64 {
        self.promoted_evidence_consumed_total
    }

    /// Bind a successful MutationAuthority transaction to the C6 promotion
    /// inventory observed immediately before it. Callers must invoke this
    /// before the same atomic RSI checkpoint that commits the generation.
    pub fn consume_promoted_evidence_through(&mut self, accepted_total: u64) {
        self.promoted_evidence_consumed_total =
            self.promoted_evidence_consumed_total.max(accepted_total);
    }

    pub fn next_generation_id(&self) -> GenerationId {
        GenerationId(
            self.generations
                .iter()
                .map(|generation| generation.id.0)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        )
    }

    pub fn rollback_target(&self) -> Option<GenerationId> {
        self.generations
            .iter()
            .find(|generation| generation.id == self.active)
            .and_then(|generation| generation.rollback_target)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn foundry(&self) -> &SelfImprovementFoundry {
        &self.foundry
    }

    pub fn foundry_mut(&mut self) -> &mut SelfImprovementFoundry {
        &mut self.foundry
    }

    fn rebuild_foundry_advisories(&mut self) {
        let capability_revision = self.foundry_capability_revision();
        for candidate in &self.candidates {
            if let Some(artifact) = candidate.artifact.as_ref() {
                if let Some(family) = artifact.surface.foundry_family() {
                    let _ = self.foundry.submit_advisory(
                        artifact.candidate_id,
                        family,
                        candidate.proposal.proposed_delta,
                        candidate.proposal.created_cycle,
                        capability_revision,
                    );
                }
            }
        }
    }

    /// Restore Shadow advisories. A missing or corrupt checkpoint rebuilds
    /// from RSI artifacts at the live capability revision and grants no
    /// authority. A valid checkpoint keeps the revision it conserved.
    pub fn restore_foundry_checkpoint(&mut self, path: &Path) {
        match SelfImprovementFoundry::load(path) {
            Ok(foundry) => self.foundry = foundry,
            Err(_) => self.foundry = SelfImprovementFoundry::default(),
        }
        self.rebuild_foundry_advisories();
    }

    pub fn persist_foundry_checkpoint(&self, path: &Path) -> io::Result<()> {
        self.foundry.persist_atomic(path)
    }

    pub fn canary_arm_key(&self) -> Option<(u64, u64, bool)> {
        let c = self.open_candidate()?;
        if c.lifecycle != RsiLifecycle::CanaryRunning {
            return None;
        }
        Some((
            c.proposal.candidate_id.0,
            c.canary.arm_issue_cycle,
            c.canary.last_arm_treatment?,
        ))
    }

    pub fn censor_stale_arm(&mut self, cycle: u64, interrupted: bool) {
        for c in &mut self.candidates {
            if c.lifecycle == RsiLifecycle::CanaryRunning
                && (interrupted || cycle.saturating_sub(c.canary.arm_issue_cycle) > 4)
            {
                c.canary.last_arm_treatment = None;
                if interrupted {
                    reset_arm_totals(&mut c.canary);
                }
            }
        }
    }

    pub fn optional_budget_scale(&self) -> f64 {
        if self.environment_blocks_overlay() {
            return 1.0;
        }
        if let Some(candidate) = self.open_candidate() {
            if candidate.lifecycle == RsiLifecycle::CanaryRunning {
                if candidate.canary.last_arm_treatment == Some(true)
                    && candidate.proposal.surface.foundry_family().is_some()
                {
                    return candidate.budget_scale();
                }
                return self.parent_scale();
            }
        }
        self.parent_scale()
    }

    fn environment_blocks_overlay(&self) -> bool {
        let Some(generation) = self
            .generations
            .iter()
            .find(|generation| generation.id == self.active)
        else {
            return false;
        };
        if generation.id.0 == 0 {
            return false;
        }
        if generation.abort_if_thermal && self.environment_thermal {
            return true;
        }
        self.environment_pressure >= generation.abort_if_pressure
    }

    pub fn note_environment(&mut self, thermal: bool, pressure: f64) {
        self.environment_thermal = thermal;
        self.environment_pressure = if pressure.is_finite() { pressure } else { 1.0 };
    }

    pub fn foundry_cost_floor_ms(&self) -> f64 {
        self.live_meta().foundry_cost_floor_ms
    }

    fn ancestor_generations(&self) -> Vec<&RsiGeneration> {
        let mut chain = Vec::new();
        let mut id = self.active;
        for _ in 0..MAX_GENERATION_DEPTH {
            let Some(generation) = self
                .generations
                .iter()
                .find(|generation| generation.id == id)
            else {
                break;
            };
            chain.push(generation);
            let Some(parent) = generation.parent else {
                break;
            };
            if parent == id {
                break;
            }
            id = parent;
        }
        chain
    }

    fn parent_family(&self) -> ImprovementFamily {
        self.ancestor_generations()
            .into_iter()
            .find_map(|generation| generation.surface.foundry_family())
            .unwrap_or(ImprovementFamily::OptionalCadence)
    }

    /// Live Foundry family whose overlay the Value scheduler should apply.
    /// Control arms and G0 keep the parent family so a candidate cannot
    /// steer jobs before its treatment arm is on.
    pub fn overlay_family(&self) -> ImprovementFamily {
        if let Some(candidate) = self.open_candidate() {
            if candidate.lifecycle == RsiLifecycle::CanaryRunning
                && candidate.canary.last_arm_treatment == Some(true)
            {
                return candidate
                    .proposal
                    .surface
                    .foundry_family()
                    .unwrap_or(ImprovementFamily::OptionalCadence);
            }
        }
        self.parent_family()
    }

    fn live_meta(&self) -> MetaKnobs {
        self.ancestor_generations()
            .into_iter()
            .find(|generation| generation.surface.is_bounded_meta())
            .map(|generation| MetaKnobs::from_generation(generation.surface, generation.delta))
            .unwrap_or_default()
    }

    fn treatment_core_candidate(&self) -> Option<&RsiCandidate> {
        let candidate = self.open_candidate()?;
        if candidate.lifecycle == RsiLifecycle::CanaryRunning
            && candidate.canary.last_arm_treatment == Some(true)
            && candidate.proposal.surface.is_bounded_core()
        {
            Some(candidate)
        } else {
            None
        }
    }

    /// Live decision-nucleus overlay. Control arms, G0, and aborting
    /// environments keep identity (all zeros).
    pub fn core_knobs(&self) -> CoreKnobs {
        if self.environment_blocks_overlay() || !self.enabled {
            return CoreKnobs::default();
        }
        if let Some(candidate) = self.treatment_core_candidate() {
            return CoreKnobs::from_generation(
                candidate.proposal.surface,
                candidate.proposal.proposed_delta,
            );
        }
        self.ancestor_generations()
            .into_iter()
            .find(|generation| generation.surface.is_bounded_core())
            .map(|generation| CoreKnobs::from_generation(generation.surface, generation.delta))
            .unwrap_or_default()
    }

    fn required_windows(&self, surface: EvolvableSurface) -> usize {
        if surface.is_bounded_meta() {
            MIN_CANARY_WINDOWS
        } else {
            MIN_CANARY_WINDOWS.saturating_add(usize::from(self.live_meta().extra_canary_windows))
        }
    }

    /// Theseus L5: propose a conservative improver change after a scar or a
    /// live object-level generation. Never rust, never StableCore.
    pub fn meta_proposal(&self, cycle: u64) -> Option<CandidateProposal> {
        if !self.enabled || self.open_count() > 0 {
            return None;
        }
        if self.active.0 == 0 && self.scars.is_empty() {
            return None;
        }
        if self
            .generations
            .iter()
            .any(|generation| generation.id == self.active && generation.surface.is_bounded_meta())
        {
            return None;
        }
        if self.candidates.iter().any(|candidate| {
            candidate.proposal.surface.is_bounded_meta()
                && cycle.saturating_sub(candidate.proposal.created_cycle) < 1_000
        }) {
            return None;
        }
        let (surface, hypothesis) = if !self.scars.is_empty() {
            (
                EvolvableSurface::ExperimentStrategy,
                "rollback scar: require an extra canary window before the next overlay",
            )
        } else {
            (
                EvolvableSurface::LearningOperators,
                "deployed overlay: raise the L2 majority bar so strategy switches slower",
            )
        };
        Some(CandidateProposal {
            candidate_id: CandidateId(0),
            parent_generation: self.active,
            origin: ProposalOrigin::MetaLearn,
            motive: RsiMotive::ConvergedSlow,
            generating_signal: GeneratingSignal::MetaEffectiveness,
            surface,
            hypothesis: hypothesis.to_string(),
            proposed_delta: -0.10,
            abort_if_thermal: true,
            abort_if_pressure: 0.65,
            estimated_cost: 1.0,
            confidence: 0.35,
            created_cycle: cycle,
            rust_source: None,
            core_target: None,
        })
    }

    /// JEPA residual / OOD can ask for a tighter prediction-calibration
    /// knob. Foundry still has to compile it; MutationAuthority still
    /// has to promote it.
    pub fn jepa_proposal(
        &self,
        cycle: u64,
        residual_ema: f64,
        novelty: f64,
        ood: bool,
    ) -> Option<CandidateProposal> {
        if !self.enabled || self.open_count() > 0 {
            return None;
        }
        if !(0.0..=1.0).contains(&residual_ema) || !(0.0..=1.0).contains(&novelty) {
            return None;
        }
        if residual_ema < 0.20 && !ood {
            return None;
        }
        if self.candidates.iter().any(|candidate| {
            candidate.proposal.origin == ProposalOrigin::Jepa
                && cycle.saturating_sub(candidate.proposal.created_cycle) < 1_000
        }) {
            return None;
        }
        Some(CandidateProposal {
            candidate_id: CandidateId(0),
            parent_generation: self.active,
            origin: ProposalOrigin::Jepa,
            motive: RsiMotive::PoorlyModeledRegime,
            generating_signal: GeneratingSignal::JepaResidual,
            surface: EvolvableSurface::PredictionCalibration,
            hypothesis: format!("jepa residual={residual_ema:.2} novelty={novelty:.2} ood={ood}"),
            proposed_delta: -0.10,
            abort_if_thermal: true,
            abort_if_pressure: 0.65,
            estimated_cost: 1.0,
            confidence: 0.30,
            created_cycle: cycle,
            rust_source: None,
            core_target: None,
        })
    }

    /// A matcher pending kind may occupy the JEPA discovery slot. Surface is
    /// the existing Policies nucleus; the kind lives in the hypothesis so the
    /// candidate schema stays closed. MutationAuthority still has to promote
    /// it before the matcher live table can change.
    pub fn reflex_policy_proposal(
        &self,
        cycle: u64,
        pending_kind: Option<&str>,
    ) -> Option<CandidateProposal> {
        if !self.enabled || self.open_count() > 0 {
            return None;
        }
        let kind = pending_kind.and_then(kind_from_name)?;
        if !kind_on_menu(kind) {
            return None;
        }
        if self.candidates.iter().any(|candidate| {
            candidate.proposal.hypothesis.starts_with("reflex-policy:")
                && cycle.saturating_sub(candidate.proposal.created_cycle) < 1_000
        }) {
            return None;
        }
        Some(CandidateProposal {
            candidate_id: CandidateId(0),
            parent_generation: self.active,
            origin: ProposalOrigin::Jepa,
            motive: RsiMotive::PoorlyModeledRegime,
            generating_signal: GeneratingSignal::JepaResidual,
            surface: EvolvableSurface::Policies,
            hypothesis: format!("reflex-policy:{}", kind.as_str()),
            proposed_delta: -0.10,
            abort_if_thermal: true,
            abort_if_pressure: 0.65,
            estimated_cost: 1.0,
            confidence: 0.30,
            created_cycle: cycle,
            rust_source: None,
            core_target: None,
        })
    }

    fn parent_scale(&self) -> f64 {
        self.ancestor_generations()
            .into_iter()
            .find(|generation| generation.surface.foundry_family().is_some())
            .map(|generation| (1.0 + generation.delta).clamp(0.50, 1.0))
            .unwrap_or(1.0)
    }

    /// Theseus object-level nucleus: conservative PolicyScorer / overflow
    /// / arbitration / prediction change after a live overlay or a scar.
    /// Never rust, never StableCore.
    pub fn core_proposal(&self, cycle: u64) -> Option<CandidateProposal> {
        if !self.enabled || self.open_count() > 0 {
            return None;
        }
        if self.active.0 == 0 && self.scars.is_empty() {
            return None;
        }
        if self
            .generations
            .iter()
            .any(|generation| generation.id == self.active && generation.surface.is_bounded_core())
        {
            return None;
        }
        if self.candidates.iter().any(|candidate| {
            candidate.proposal.surface.is_bounded_core()
                && cycle.saturating_sub(candidate.proposal.created_cycle) < 1_000
        }) {
            return None;
        }
        let family =
            select_improvement_strategy_with(&self.episodes, self.live_meta().strategy_majority_q);
        let (surface, hypothesis) = if !self.scars.is_empty() {
            (
                EvolvableSurface::Scoring,
                "rollback scar: raise scorer cost/uncertainty so false-positive actuation stays blocked",
            )
        } else if family == ImprovementFamily::ComputeRouting {
            (
                EvolvableSurface::Thresholds,
                "pressure-heavy replay: tighten overflow bands within existing floors",
            )
        } else if family == ImprovementFamily::ExplorationRate {
            (
                EvolvableSurface::Arbitration,
                "stutter-heavy replay: move REJECT-only override closer to the gate-accept",
            )
        } else {
            (
                EvolvableSurface::PredictionCalibration,
                "deployed overlay: discount predicted benefit so the nucleus stays humble",
            )
        };
        Some(CandidateProposal {
            candidate_id: CandidateId(0),
            parent_generation: self.active,
            origin: ProposalOrigin::MetaLearn,
            motive: RsiMotive::ConvergedSlow,
            generating_signal: GeneratingSignal::CoreQuality,
            surface,
            hypothesis: hypothesis.to_string(),
            proposed_delta: -0.10,
            abort_if_thermal: true,
            abort_if_pressure: 0.65,
            estimated_cost: 1.0,
            confidence: 0.35,
            created_cycle: cycle,
            rust_source: None,
            core_target: None,
        })
    }

    pub fn overlay_decision_event(&self, cycle: u64) -> Option<ActuatorDecisionEvent> {
        let candidate = self.open_candidate()?;
        if candidate.lifecycle != RsiLifecycle::CanaryRunning {
            return None;
        }
        let id = candidate.proposal.candidate_id.0;
        let key = format!("rsi:{}@delta", candidate.proposal.surface.as_str());
        match candidate.canary.last_arm_treatment {
            Some(true) => Some(ActuatorDecisionEvent::imported(
                key,
                format!("candidate:{id}"),
                cycle,
                ActuatorDecisionOutcome::Applied,
                "canary treatment overlay",
            )),
            Some(false) => Some(ActuatorDecisionEvent::imported(
                format!("rsi:{}@delta", candidate.proposal.surface.as_str()),
                format!("candidate:{id}"),
                cycle,
                ActuatorDecisionOutcome::NoOp,
                "canary control withheld",
            )),
            None => None,
        }
    }

    pub fn ingest_proposal(
        &mut self,
        mut proposal: CandidateProposal,
        clock: RsiClock,
    ) -> Result<CandidateId, &'static str> {
        self.observe_clock(clock)?;
        if !self.enabled {
            return Err("rsi-disabled");
        }
        proposal.candidate_id = CandidateId(self.next_candidate);
        proposal.parent_generation = self.active;
        proposal.created_cycle = clock.cycle;
        proposal.validate()?;
        if self
            .scars
            .iter()
            .any(|scar| scar.reason == RollbackReason::Invariant)
            && proposal.core_target.is_some()
        {
            return Err("scarred-core");
        }
        if self.candidates.iter().any(|existing| {
            existing.proposal.hypothesis == proposal.hypothesis && !existing.lifecycle.is_terminal()
        }) {
            return Err("duplicate-hypothesis");
        }
        if self.open_count() >= 1 {
            return Err("concurrent-cap");
        }
        let id = proposal.candidate_id;
        self.next_candidate = self.next_candidate.saturating_add(1);
        self.push_candidate(RsiCandidate {
            proposal,
            lifecycle: RsiLifecycle::Proposed,
            last_cycle: clock.cycle,
            last_unix_ms: clock.unix_ms,
            discovery_scope: self.dream.scope(),
            discovery_regime: self.episodes.last().map(|e| e.kind).unwrap_or_default(),
            ..RsiCandidate::default()
        });
        Ok(id)
    }

    pub fn materialize(
        &mut self,
        candidate_id: CandidateId,
        clock: RsiClock,
        workdir: Option<&Path>,
    ) -> Result<RsiLifecycle, &'static str> {
        self.observe_clock(clock)?;
        let index = self.index_of(candidate_id)?;
        if self.candidates[index].lifecycle != RsiLifecycle::Proposed {
            return Err("not-proposed");
        }
        self.candidates[index].lifecycle = RsiLifecycle::Materializing;
        let proposal = self.candidates[index].proposal.clone();
        let artifact = if let Some(source) = proposal.rust_source.as_ref() {
            if self.compile_budget_remaining == 0 {
                self.fail(index, RsiLifecycle::BuildRejected, "compile-budget", clock);
                return Ok(RsiLifecycle::BuildRejected);
            }
            let Some(dir) = workdir else {
                self.fail(index, RsiLifecycle::BuildRejected, "compile-workdir", clock);
                return Ok(RsiLifecycle::BuildRejected);
            };
            self.compile_budget_remaining = self.compile_budget_remaining.saturating_sub(1);
            match compile_isolated_rust(
                proposal.candidate_id.0,
                proposal.parent_generation.0,
                proposal.surface,
                source,
                dir,
                proposal.proposed_delta,
            ) {
                Ok(artifact) if artifact.build_ok && artifact.tests_ok => {
                    if let Some(family) = proposal.surface.foundry_family() {
                        let _ = self.foundry.submit_advisory(
                            proposal.candidate_id.0,
                            family,
                            proposal.proposed_delta,
                            clock.cycle,
                            self.foundry_capability_revision(),
                        );
                    }
                    artifact
                }
                Ok(_) => {
                    self.fail(index, RsiLifecycle::BuildRejected, "rust-tests", clock);
                    return Ok(RsiLifecycle::BuildRejected);
                }
                Err(reason) => {
                    self.fail(index, RsiLifecycle::BuildRejected, reason, clock);
                    return Ok(RsiLifecycle::BuildRejected);
                }
            }
        } else if proposal.surface.is_bounded_meta() || proposal.surface.is_bounded_core() {
            match CandidateArtifact::parameter(
                proposal.candidate_id.0,
                proposal.parent_generation.0,
                proposal.surface,
                proposal.proposed_delta,
            ) {
                Ok(artifact) => artifact,
                Err(reason) => {
                    self.fail(index, RsiLifecycle::BuildRejected, reason, clock);
                    return Ok(RsiLifecycle::BuildRejected);
                }
            }
        } else {
            let family = proposal.surface.foundry_family().ok_or("no-family")?;
            match self.foundry.submit_advisory(
                proposal.candidate_id.0,
                family,
                proposal.proposed_delta,
                clock.cycle,
                self.foundry_capability_revision(),
            ) {
                Ok(advisory) => CandidateArtifact::parameter(
                    proposal.candidate_id.0,
                    proposal.parent_generation.0,
                    proposal.surface,
                    advisory.proposed_delta,
                )?,
                Err(reason) => {
                    self.fail(index, RsiLifecycle::BuildRejected, reason, clock);
                    return Ok(RsiLifecycle::BuildRejected);
                }
            }
        };
        if artifact.artifact_hash == 0 {
            self.fail(index, RsiLifecycle::BuildRejected, "zero-hash", clock);
            return Ok(RsiLifecycle::BuildRejected);
        }
        self.candidates[index].artifact = Some(artifact);
        self.candidates[index].lifecycle = RsiLifecycle::Materializing;
        self.touch(index, clock);
        Ok(RsiLifecycle::Materializing)
    }

    pub fn replay(
        &mut self,
        candidate_id: CandidateId,
        episodes: &[ReplayEpisode],
        clock: RsiClock,
    ) -> Result<RsiLifecycle, &'static str> {
        self.observe_clock(clock)?;
        let index = self.index_of(candidate_id)?;
        if self.candidates[index].lifecycle != RsiLifecycle::Materializing {
            return Err("not-materialized");
        }
        let safe: Vec<ReplayEpisode> = episodes
            .iter()
            .copied()
            .filter(|episode| episode.safe)
            .collect();
        if safe.len() < MIN_REPLAY_EPISODES {
            self.fail(
                index,
                RsiLifecycle::ReplayRejected,
                "replay-coverage",
                clock,
            );
            return Ok(RsiLifecycle::ReplayRejected);
        }
        let surface = self.candidates[index].proposal.surface;
        if let Some(need) = required_replay_kind(surface) {
            if !safe.iter().any(|episode| episode.kind == need) {
                self.touch(index, clock);
                return Ok(RsiLifecycle::Materializing);
            }
        }
        let Some(artifact) = self.candidates[index].artifact.clone() else {
            return Err("missing-artifact");
        };
        if surface.is_bounded_meta() || surface.is_bounded_core() {
            self.candidates[index].replay = Some(ReplayVerdict::AdvisoryValidated);
            self.candidates[index].lifecycle = RsiLifecycle::Shadow;
            self.candidates[index].grade = RsiEvidenceGrade::Promising;
            self.touch(index, clock);
            return Ok(RsiLifecycle::Shadow);
        }
        let advisory = ImprovementCandidate {
            id: artifact.candidate_id,
            family: artifact
                .surface
                .foundry_family()
                .unwrap_or(ImprovementFamily::OptionalCadence),
            proposed_delta: self.candidates[index].proposal.proposed_delta,
            created_cycle: self.candidates[index].proposal.created_cycle,
            capability_revision: self.foundry_capability_revision(),
        };
        let verdict = self.foundry.evaluate_replay(&advisory, &safe);
        self.candidates[index].replay = Some(verdict);
        match verdict {
            ReplayVerdict::AdvisoryValidated => {
                self.candidates[index].lifecycle = RsiLifecycle::Shadow;
                self.candidates[index].grade = RsiEvidenceGrade::Promising;
                self.touch(index, clock);
                Ok(RsiLifecycle::Shadow)
            }
            _ => {
                self.fail(
                    index,
                    RsiLifecycle::ReplayRejected,
                    "replay-rejected",
                    clock,
                );
                Ok(RsiLifecycle::ReplayRejected)
            }
        }
    }

    pub fn record_shadow(
        &mut self,
        candidate_id: CandidateId,
        counterfactual_cost: f64,
        clock: RsiClock,
    ) -> Result<RsiLifecycle, &'static str> {
        self.observe_clock(clock)?;
        let index = self.index_of(candidate_id)?;
        if self.candidates[index].lifecycle != RsiLifecycle::Shadow {
            return Err("not-shadow");
        }
        if !counterfactual_cost.is_finite() {
            return Err("shadow-cost");
        }
        self.candidates[index].shadow_recorded = true;
        self.candidates[index].shadow_counterfactual_cost = counterfactual_cost;
        self.candidates[index].lifecycle = RsiLifecycle::CanaryPending;
        self.touch(index, clock);
        Ok(RsiLifecycle::CanaryPending)
    }

    pub fn start_canary(
        &mut self,
        candidate_id: CandidateId,
        clock: RsiClock,
    ) -> Result<RsiLifecycle, &'static str> {
        self.observe_clock(clock)?;
        let index = self.index_of(candidate_id)?;
        if self.candidates[index].lifecycle != RsiLifecycle::CanaryPending {
            return Err("not-canary-pending");
        }
        if !self.candidates[index].shadow_recorded {
            return Err("shadow-missing");
        }
        let intent_id = format!("rsi-{}", candidate_id.0);
        self.arm_private_canary(index, &intent_id, clock)?;
        self.candidates[index].canary.experiment_id = intent_id;
        self.candidates[index].lifecycle = RsiLifecycle::CanaryRunning;
        self.touch(index, clock);
        Ok(RsiLifecycle::CanaryRunning)
    }

    pub fn canary_tick(
        &mut self,
        candidate_id: CandidateId,
        sample: CanaryTickSample,
        clock: RsiClock,
    ) -> Result<RsiLifecycle, &'static str> {
        self.observe_clock(clock)?;
        let index = self.index_of(candidate_id)?;
        if self.candidates[index].lifecycle != RsiLifecycle::CanaryRunning {
            return Err("not-canary-running");
        }
        if clock.cycle <= self.candidates[index].proposal.created_cycle {
            return Err("stale-canary-window");
        }
        if !sample.p95_ms.is_finite()
            || !sample.optional_cost_ms.is_finite()
            || !sample.fluidity.is_finite()
            || !sample.pressure.is_finite()
        {
            self.touch(index, clock);
            return Ok(self.candidates[index].lifecycle);
        }
        if sample.pressure >= self.candidates[index].proposal.abort_if_pressure
            || (self.candidates[index].proposal.abort_if_thermal && sample.thermal)
        {
            self.fail(index, RsiLifecycle::Rejected, "canary-abort", clock);
            return Ok(RsiLifecycle::Rejected);
        }
        let window_stratum = sample.window_stratum();
        if !sample.competing_actuation && sample.optional_work_ran {
            if self.candidates[index]
                .canary
                .active_stratum
                .is_some_and(|previous| previous != window_stratum)
            {
                reset_arm_totals(&mut self.candidates[index].canary);
                self.candidates[index].canary.last_arm_treatment = None;
            }
            let previous_arm = self.candidates[index].canary.last_arm_treatment;
            if let Some(treatment) = previous_arm {
                let active_stratum = self.candidates[index].canary.active_stratum;
                if active_stratum.is_some_and(|active| active != window_stratum) {
                    reset_arm_totals(&mut self.candidates[index].canary);
                    self.candidates[index].canary.last_arm_treatment = None;
                } else {
                    self.candidates[index].canary.active_stratum = Some(window_stratum);
                    self.accumulate_arm(index, treatment, &sample);
                    self.candidates[index].canary.last_arm_treatment = None;
                }
            }
            let offer_stratum = opaque_stratum_hash(&["rsi-overlay", "optional-cadence"]);
            let offer = self.canary.offer_with_stratum(
                ActuatorFamily::InteractionQos,
                ActionClass::InteractionForeground,
                ExplorationArm::InteractionQosStandard,
                "rsi:optional-cadence@delta",
                offer_stratum,
                1,
                clock.cycle,
            );
            match offer {
                ArmDecision::Treatment { .. } => {
                    self.canary_hold.clear();
                    self.candidates[index].canary.active_stratum = Some(window_stratum);
                    self.candidates[index].canary.last_arm_treatment = Some(true);
                    self.candidates[index].canary.arm_issue_cycle = clock.cycle;
                }
                ArmDecision::WithholdAsControl { .. } => {
                    self.canary_hold.clear();
                    self.candidates[index].canary.active_stratum = Some(window_stratum);
                    self.candidates[index].canary.last_arm_treatment = Some(false);
                    self.candidates[index].canary.arm_issue_cycle = clock.cycle;
                    self.canary.confirm_control_honoured();
                }
                ArmDecision::Proceed => {}
            }
        }
        if self.candidates[index].canary.treatment_cycles >= MIN_CANARY_ARMS
            && self.candidates[index].canary.control_cycles >= MIN_CANARY_ARMS
        {
            let already = self.candidates[index]
                .canary
                .windows
                .iter()
                .any(|window| window.stratum == window_stratum);
            if already {
                reset_arm_totals(&mut self.candidates[index].canary);
                self.candidates[index].canary.last_arm_treatment = None;
                let intent_id = self.candidates[index].canary.experiment_id.clone();
                let _ = self.arm_private_canary(index, &intent_id, clock);
            } else {
                let surface = self.candidates[index].proposal.surface;
                let window =
                    snapshot_window(&self.candidates[index].canary, window_stratum, clock.cycle);
                self.candidates[index].canary.windows.push(window);
                reset_arm_totals(&mut self.candidates[index].canary);
                let needed = self.required_windows(surface);
                if self.candidates[index].canary.windows.len() >= needed {
                    self.candidates[index].lifecycle = RsiLifecycle::EvidencePending;
                    self.candidates[index].grade = RsiEvidenceGrade::Replicated;
                } else {
                    let intent_id = self.candidates[index].canary.experiment_id.clone();
                    let _ = self.arm_private_canary(index, &intent_id, clock);
                }
            }
        }
        self.touch(index, clock);
        Ok(self.candidates[index].lifecycle)
    }

    pub fn attribute_and_survive(
        &mut self,
        candidate_id: CandidateId,
        clock: RsiClock,
    ) -> Result<RsiLifecycle, &'static str> {
        self.observe_clock(clock)?;
        let index = self.index_of(candidate_id)?;
        match self.candidates[index].lifecycle {
            RsiLifecycle::EvidencePending => self.attribute_at(index, clock),
            RsiLifecycle::SurvivalPending => self.survive_at(index, clock),
            _ => Err("not-evidence-pending"),
        }
    }

    fn attribute_at(
        &mut self,
        index: usize,
        clock: RsiClock,
    ) -> Result<RsiLifecycle, &'static str> {
        let generating = self.candidates[index].proposal.generating_signal;
        let surface = self.candidates[index].proposal.surface;
        let nucleus_surface = surface.is_bounded_meta() || surface.is_bounded_core();
        let canary = self.candidates[index].canary.clone();
        if canary.windows.len() < self.required_windows(surface) {
            self.fail(index, RsiLifecycle::Rejected, "windows-incomplete", clock);
            return Ok(RsiLifecycle::Rejected);
        }
        let mut regression = false;
        let mut any_independent = false;
        let mut all_independent = true;
        for window in &canary.windows {
            let treatment_cost = mean(window.treatment_optional_cost, window.treatment_cycles);
            let control_cost = mean(window.control_optional_cost, window.control_cycles);
            let treatment_p95 = mean(window.treatment_p95_ms, window.treatment_cycles);
            let control_p95 = mean(window.control_p95_ms, window.control_cycles);
            let treatment_fluidity = mean(window.treatment_fluidity, window.treatment_cycles);
            let control_fluidity = mean(window.control_fluidity, window.control_cycles);
            let window_independent = match generating {
                GeneratingSignal::CoreQuality | GeneratingSignal::JepaResidual => {
                    treatment_p95 <= control_p95 + 0.5 && !window.treatment_thermal
                }
                GeneratingSignal::MetaEffectiveness | GeneratingSignal::JaneliaEligibility
                    if nucleus_surface =>
                {
                    treatment_p95 <= control_p95 + 0.5 && !window.treatment_thermal
                }
                GeneratingSignal::MetaEffectiveness | GeneratingSignal::JaneliaEligibility => {
                    treatment_cost + 0.05 < control_cost
                }
                GeneratingSignal::FoundryOptionalCost => treatment_p95 + 0.5 <= control_p95,
            };
            any_independent |= window_independent;
            all_independent &= window_independent;
            let latency_ok = treatment_p95 <= control_p95 * 1.05 + 0.5;
            let fluidity_ok = treatment_fluidity + 0.02 >= control_fluidity;
            let thermal_ok = !window.treatment_thermal;
            if !latency_ok || !fluidity_ok || !thermal_ok {
                regression = true;
            }
        }
        if any_independent && !all_independent {
            self.fail(index, RsiLifecycle::Rejected, "window-contradiction", clock);
            return Ok(RsiLifecycle::Rejected);
        }
        let treatment_cost = canary
            .windows
            .iter()
            .map(|window| mean(window.treatment_optional_cost, window.treatment_cycles))
            .sum::<f64>()
            / canary.windows.len() as f64;
        let control_cost = canary
            .windows
            .iter()
            .map(|window| mean(window.control_optional_cost, window.control_cycles))
            .sum::<f64>()
            / canary.windows.len() as f64;
        let treatment_p95 = canary
            .windows
            .iter()
            .map(|window| mean(window.treatment_p95_ms, window.treatment_cycles))
            .sum::<f64>()
            / canary.windows.len() as f64;
        let control_p95 = canary
            .windows
            .iter()
            .map(|window| mean(window.control_p95_ms, window.control_cycles))
            .sum::<f64>()
            / canary.windows.len() as f64;
        let treatment_fluidity = canary
            .windows
            .iter()
            .map(|window| mean(window.treatment_fluidity, window.treatment_cycles))
            .sum::<f64>()
            / canary.windows.len() as f64;
        let control_fluidity = canary
            .windows
            .iter()
            .map(|window| mean(window.control_fluidity, window.control_cycles))
            .sum::<f64>()
            / canary.windows.len() as f64;
        let treatment_cycles: u64 = canary
            .windows
            .iter()
            .map(|window| window.treatment_cycles)
            .sum();
        let control_cycles: u64 = canary
            .windows
            .iter()
            .map(|window| window.control_cycles)
            .sum();
        self.candidates[index].independent_metric_ok = all_independent;
        self.candidates[index].regression = regression;
        self.candidates[index].lifecycle = RsiLifecycle::SurvivalPending;
        if regression {
            self.candidates[index].survival_ok = false;
            self.fail(index, RsiLifecycle::Rejected, "survival-regression", clock);
            return Ok(RsiLifecycle::Rejected);
        }
        if !all_independent {
            self.fail(
                index,
                RsiLifecycle::Rejected,
                "same-signal-self-reward",
                clock,
            );
            return Ok(RsiLifecycle::Rejected);
        }
        let metric_name = match generating {
            GeneratingSignal::FoundryOptionalCost
            | GeneratingSignal::CoreQuality
            | GeneratingSignal::JepaResidual => "cycle-p95-ms",
            GeneratingSignal::MetaEffectiveness | GeneratingSignal::JaneliaEligibility => {
                "optional-cost-ms"
            }
        };
        let (treatment_value, control_value) = match generating {
            GeneratingSignal::FoundryOptionalCost
            | GeneratingSignal::CoreQuality
            | GeneratingSignal::JepaResidual => (treatment_p95, control_p95),
            GeneratingSignal::MetaEffectiveness | GeneratingSignal::JaneliaEligibility => {
                (treatment_cost, control_cost)
            }
        };
        let mut confounders = Vec::new();
        if canary
            .windows
            .iter()
            .any(|window| window.treatment_thermal || window.control_thermal)
        {
            confounders.push("thermal".to_string());
        }
        if treatment_fluidity + 0.02 < control_fluidity {
            confounders.push("fluidity".to_string());
        }
        let artifact_hash = self.candidates[index]
            .artifact
            .as_ref()
            .map(|artifact| artifact.artifact_hash)
            .unwrap_or(0);
        self.candidates[index].attribution = Some(RsiAttribution {
            experiment_id: canary.experiment_id.clone(),
            metric_name: metric_name.to_string(),
            treatment_value,
            control_value,
            treatment_cycles,
            control_cycles,
            confounders,
            created_cycle: clock.cycle,
            candidate_id: self.candidates[index].proposal.candidate_id.0,
            artifact_hash,
            parent_generation: self.candidates[index].proposal.parent_generation.0,
        });
        self.candidates[index].grade = RsiEvidenceGrade::CausallySupported;
        if self.candidates[index]
            .artifact
            .as_ref()
            .is_some_and(|a| a.manifest.is_admissible())
            && self.generations.iter().any(|g| g.id == self.active)
        {
            self.candidates[index].grade = RsiEvidenceGrade::Bounded;
        }
        self.touch(index, clock);
        Ok(self.candidates[index].lifecycle)
    }

    fn survive_at(&mut self, index: usize, clock: RsiClock) -> Result<RsiLifecycle, &'static str> {
        if self.candidates[index].attribution.is_none() {
            self.fail(
                index,
                RsiLifecycle::Rejected,
                "causal-support-missing",
                clock,
            );
            return Ok(RsiLifecycle::Rejected);
        }
        if self.candidates[index].regression || !self.candidates[index].independent_metric_ok {
            self.fail(index, RsiLifecycle::Rejected, "survival-incomplete", clock);
            return Ok(RsiLifecycle::Rejected);
        }
        if !self.survival_health_ok {
            self.candidates[index].survival_ok = false;
            self.last_rejection = "survival-not-ready".to_string();
            self.touch(index, clock);
            return Ok(RsiLifecycle::SurvivalPending);
        }
        let treatment_cycles: u64 = self.candidates[index]
            .canary
            .windows
            .iter()
            .map(|window| window.treatment_cycles)
            .sum();
        self.candidates[index].survival_ok = true;
        if self.candidates[index].grade == RsiEvidenceGrade::CausallySupported
            && self.candidates[index]
                .artifact
                .as_ref()
                .is_some_and(|a| a.manifest.is_admissible())
            && self.generations.iter().any(|g| g.id == self.active)
        {
            self.candidates[index].grade = RsiEvidenceGrade::Bounded;
        }
        if self.candidates[index].survival_ok && !self.candidates[index].regression {
            self.candidates[index].grade = RsiEvidenceGrade::Safe;
        }
        if self.candidates[index].grade == RsiEvidenceGrade::Safe
            && self.candidates[index].independent_metric_ok
            && treatment_cycles >= MIN_CANARY_ARMS
            && self.candidates[index].replay == Some(ReplayVerdict::AdvisoryValidated)
            && self.candidates[index].shadow_recorded
        {
            self.candidates[index].grade = RsiEvidenceGrade::Promotable;
        }
        self.candidates[index].lifecycle = RsiLifecycle::PromotionPending;
        // The survival hold is over. A reason from that hold, or from an
        // earlier candidate, is not why this one is waiting for authority.
        self.last_rejection.clear();
        self.touch(index, clock);
        Ok(self.candidates[index].lifecycle)
    }

    pub fn rollback(
        &mut self,
        reason: RollbackReason,
        clock: RsiClock,
    ) -> Result<GenerationId, &'static str> {
        self.observe_clock(clock)?;
        let current = self
            .generations
            .iter()
            .find(|generation| generation.id == self.active)
            .cloned()
            .ok_or("missing-generation")?;
        let target = current.rollback_target.unwrap_or(GenerationId(0));
        if target == self.active && self.active != GenerationId(0) {
            return Err("no-rollback-target");
        }
        if let Some(mutation) = current.mutation {
            self.push_scar(RsiScar {
                mutation,
                artifact_hash: current.artifact_hash,
                from: current.id,
                to: target,
                reason,
                cycle: clock.cycle,
            });
        }
        self.active = target;
        if let Some(index) = self
            .candidates
            .iter()
            .position(|candidate| candidate.mutation_id == current.mutation)
        {
            self.candidates[index].lifecycle = RsiLifecycle::RolledBack;
            self.dream
                .invalidate_candidate(self.candidates[index].proposal.candidate_id.0);
            self.touch(index, clock);
        }
        Ok(target)
    }

    pub fn expire_stale(&mut self, clock: RsiClock) {
        if self.observe_clock(clock).is_err() {
            return;
        }
        let mut i = 0;
        while i < self.candidates.len() {
            let stale = !self.candidates[i].lifecycle.is_terminal()
                && clock
                    .cycle
                    .saturating_sub(self.candidates[i].proposal.created_cycle)
                    >= CANDIDATE_TTL_CYCLES;
            if stale {
                self.fail(i, RsiLifecycle::Expired, "expired", clock);
            }
            i += 1;
        }
    }

    /// Overlay the daemon should apply to optional work this cycle.
    pub fn status(&self) -> RsiStatus {
        let open = self.open_candidate();
        let (hci, hci_basis) = self.headroom_closed_index();
        let candidate_id = open.map(|c| c.proposal.candidate_id.0).unwrap_or(0);
        let canary_windows = open.map(|c| c.canary.windows.len() as u64).unwrap_or(0);
        let surface = open.map(|c| c.proposal.surface);
        let causal_supported = open.is_some_and(|c| c.attribution.is_some());
        let bounded = open.is_some_and(|c| {
            c.artifact
                .as_ref()
                .is_some_and(|artifact| artifact.manifest.is_admissible())
        }) && self.generations.iter().any(|g| g.id == self.active);
        let survival_ok = open.is_some_and(|c| c.survival_ok);
        let shadow_ok = open.is_some_and(|c| c.shadow_recorded);
        let artifact_hash_ok = open.is_some_and(|c| {
            c.artifact
                .as_ref()
                .is_some_and(|artifact| artifact.artifact_hash != 0)
        });
        let canary_windows_needed = surface
            .map(|s| self.required_windows(s) as u64)
            .unwrap_or(MIN_CANARY_WINDOWS as u64);
        let (
            canary_treatment_cycles,
            canary_control_cycles,
            canary_treatment_p95_ms,
            canary_control_p95_ms,
            canary_treatment_fluidity,
            canary_control_fluidity,
            canary_treatment_thermal,
            canary_control_thermal,
        ) = open
            .filter(|candidate| !candidate.canary.windows.is_empty())
            .map(|candidate| {
                let windows = &candidate.canary.windows;
                let window_count = windows.len() as f64;
                (
                    windows.iter().map(|window| window.treatment_cycles).sum(),
                    windows.iter().map(|window| window.control_cycles).sum(),
                    windows
                        .iter()
                        .map(|window| mean(window.treatment_p95_ms, window.treatment_cycles))
                        .sum::<f64>()
                        / window_count,
                    windows
                        .iter()
                        .map(|window| mean(window.control_p95_ms, window.control_cycles))
                        .sum::<f64>()
                        / window_count,
                    windows
                        .iter()
                        .map(|window| mean(window.treatment_fluidity, window.treatment_cycles))
                        .sum::<f64>()
                        / window_count,
                    windows
                        .iter()
                        .map(|window| mean(window.control_fluidity, window.control_cycles))
                        .sum::<f64>()
                        / window_count,
                    windows.iter().any(|window| window.treatment_thermal),
                    windows.iter().any(|window| window.control_thermal),
                )
            })
            .unwrap_or((0, 0, 0.0, 0.0, 0.0, 0.0, false, false));
        RsiStatus {
            enabled: self.enabled,
            active_generation: self.active.0,
            parent_generation: self
                .generations
                .iter()
                .find(|generation| generation.id == self.active)
                .and_then(|generation| generation.parent.map(|id| id.0)),
            lifecycle: open
                .map(|candidate| candidate.lifecycle.as_str().to_string())
                .unwrap_or_else(|| "idle".to_string()),
            pending: self.count_in(&[
                RsiLifecycle::Proposed,
                RsiLifecycle::Materializing,
                RsiLifecycle::PromotionPending,
            ]),
            in_shadow: self.count_in(&[RsiLifecycle::Shadow]),
            in_canary: self.count_in(&[RsiLifecycle::CanaryPending, RsiLifecycle::CanaryRunning]),
            rejected: self.count_in(&[
                RsiLifecycle::Rejected,
                RsiLifecycle::BuildRejected,
                RsiLifecycle::ReplayRejected,
                RsiLifecycle::Expired,
            ]),
            promoted: self.generations.len().saturating_sub(1) as u64,
            rollbacks: self.scars.len() as u64,
            evidence_grade: open
                .map(|candidate| candidate.grade.as_str().to_string())
                .unwrap_or_else(|| RsiEvidenceGrade::None.as_str().to_string()),
            mutations_this_hour: self.mutations_this_hour,
            last_causal_improvement: self.last_causal_improvement,
            last_rejection: self.last_rejection.clone(),
            overlay_scale: self.optional_budget_scale(),
            promotion_blocker: self.compute_blocker(),
            autonomy: self.operating_autonomy().as_str().to_string(),
            autonomy_ceiling: AUTONOMY_CEILING.as_str().to_string(),
            hci,
            hci_basis,
            experience_need: self.experience_need(),
            strategy_family: self.strategy_family(),
            dream: self.dream.status(),
            candidate_id,
            canary_windows,
            canary_windows_needed,
            canary_treatment_cycles,
            canary_control_cycles,
            canary_treatment_p95_ms,
            canary_control_p95_ms,
            canary_treatment_fluidity,
            canary_control_fluidity,
            canary_treatment_thermal,
            canary_control_thermal,
            causal: if causal_supported {
                "supported".to_string()
            } else {
                "pending".to_string()
            },
            bounded,
            survival_ok,
            shadow_ok,
            artifact_hash_ok,
            canary_hold: self.canary_hold.clone(),
        }
    }

    /// Record why the running canary received no scoreable arm.
    /// A credited arm clears it. This does not open a window.
    pub fn note_canary_hold(&mut self, reason: &'static str) {
        self.canary_hold = match reason {
            ""
            | "work-receipt-missing"
            | "presentation-unobserved"
            | "overhead-budget"
            | "no-optional-work"
            | "competing-actuation"
            | "continuity" => reason.to_string(),
            _ => "other".to_string(),
        };
    }

    fn operating_autonomy(&self) -> RsiAutonomyLevel {
        if let Some(generation) = self
            .generations
            .iter()
            .find(|generation| generation.id == self.active)
        {
            if generation.id.0 > 0 {
                return if generation.surface.is_bounded_meta() {
                    RsiAutonomyLevel::L5Meta
                } else {
                    RsiAutonomyLevel::L4Deployment
                };
            }
        }
        let Some(candidate) = self.open_candidate() else {
            return RsiAutonomyLevel::L1Execution;
        };
        if candidate.proposal.surface.is_bounded_meta() {
            return RsiAutonomyLevel::L5Meta;
        }
        match candidate.lifecycle {
            RsiLifecycle::CanaryPending
            | RsiLifecycle::CanaryRunning
            | RsiLifecycle::EvidencePending
            | RsiLifecycle::SurvivalPending
            | RsiLifecycle::PromotionPending => RsiAutonomyLevel::L3Experience,
            RsiLifecycle::Proposed | RsiLifecycle::Materializing | RsiLifecycle::Shadow => {
                RsiAutonomyLevel::L2Strategy
            }
            _ => RsiAutonomyLevel::L1Execution,
        }
    }

    fn headroom_closed_index(&self) -> (u8, String) {
        if !self.enabled {
            return (0, "disabled".to_string());
        }
        if self.active.0 > 0 {
            let meta = self.live_meta();
            let extra = f64::from(meta.extra_canary_windows) / 2.0;
            let majority = f64::from(meta.strategy_majority_q.saturating_sub(50)) / 25.0;
            let floor = (meta.foundry_cost_floor_ms - 4.0) / 4.0;
            let core = self.core_knobs();
            let nucleus = (core.lambda_cost_add / 0.25)
                .max(core.lambda_unc_add / 0.15)
                .max(core.threshold_add / 0.05)
                .max(core.tighten / 0.03)
                .max(core.reject_relax / 0.05)
                .max(core.prediction_discount / 0.15);
            let foundry = ((1.0 - self.parent_scale()) / HCI_HEADROOM).clamp(0.0, 1.0);
            let closed = extra
                .max(majority)
                .max(floor)
                .max(nucleus)
                .max(foundry)
                .clamp(0.0, 1.0);
            return ((closed * 100.0).round() as u8, "generation".to_string());
        }
        if self.open_candidate().is_some() {
            return (0, "in-pipeline".to_string());
        }
        (0, "open".to_string())
    }

    fn experience_need(&self) -> String {
        let Some(candidate) = self.open_candidate() else {
            return String::new();
        };
        if matches!(
            candidate.lifecycle,
            RsiLifecycle::Proposed | RsiLifecycle::Materializing
        ) {
            if self.episodes.len() < MIN_REPLAY_EPISODES {
                return "replay".to_string();
            }
            if let Some(need) = required_replay_kind(candidate.proposal.surface) {
                let has_kind = self
                    .episodes
                    .iter()
                    .any(|episode| episode.safe && episode.kind == need);
                if !has_kind {
                    return match need {
                        ReplayKind::Stutter => "replay-stutter".to_string(),
                        ReplayKind::Pressure | ReplayKind::Memory => "replay-pressure".to_string(),
                        ReplayKind::Thermal => "replay-thermal".to_string(),
                        _ => "replay".to_string(),
                    };
                }
            }
        }
        if matches!(
            candidate.lifecycle,
            RsiLifecycle::CanaryPending | RsiLifecycle::CanaryRunning
        ) && candidate.canary.windows.len() < self.required_windows(candidate.proposal.surface)
        {
            return "distinct-stratum".to_string();
        }
        String::new()
    }

    fn strategy_family(&self) -> String {
        if let Some(candidate) = self.open_candidate() {
            return candidate.proposal.surface.as_str().to_string();
        }
        self.generations
            .iter()
            .find(|generation| generation.id == self.active)
            .map(|generation| generation.surface.as_str().to_string())
            .unwrap_or_else(|| "none".to_string())
    }

    /// L2: pick a Foundry family from recent replay mix. Empty history stays
    /// optional-cadence so an idle host does not invent a strategy.
    pub fn select_strategy(&self) -> ImprovementFamily {
        select_improvement_strategy_with(&self.episodes, self.live_meta().strategy_majority_q)
    }

    fn compute_blocker(&self) -> String {
        if !self.enabled {
            return "disabled".to_string();
        }
        if self.active.0 > 0 {
            return String::new();
        }
        let Some(candidate) = self.open_candidate() else {
            return self.last_rejection.clone();
        };
        let needed = self.required_windows(candidate.proposal.surface);
        match candidate.lifecycle {
            RsiLifecycle::Proposed | RsiLifecycle::Materializing => {
                let need = self.experience_need();
                if !need.is_empty() {
                    need
                } else {
                    "materializing".to_string()
                }
            }
            RsiLifecycle::Shadow => "shadow-registration-missing".to_string(),
            RsiLifecycle::CanaryPending => {
                if candidate.shadow_recorded {
                    "canary-pending".to_string()
                } else {
                    "shadow-registration-missing".to_string()
                }
            }
            RsiLifecycle::CanaryRunning => {
                if candidate.canary.windows.len() < needed {
                    "insufficient-canary-windows".to_string()
                } else {
                    "causal-support-missing".to_string()
                }
            }
            RsiLifecycle::EvidencePending => "causal-support-missing".to_string(),
            RsiLifecycle::SurvivalPending => "survival-not-ready".to_string(),
            RsiLifecycle::PromotionPending => {
                if candidate.grade != RsiEvidenceGrade::Promotable {
                    if candidate.attribution.is_none() {
                        "causal-support-missing".to_string()
                    } else if !candidate.shadow_recorded {
                        "shadow-registration-missing".to_string()
                    } else if !candidate.survival_ok {
                        "survival-not-ready".to_string()
                    } else if candidate.proposal.parent_generation != self.active {
                        "generation-mismatch".to_string()
                    } else if candidate
                        .artifact
                        .as_ref()
                        .map(|artifact| artifact.artifact_hash == 0)
                        .unwrap_or(true)
                    {
                        "artifact-hash-mismatch".to_string()
                    } else {
                        "not-promotable".to_string()
                    }
                } else if !self.last_rejection.is_empty() {
                    // Every authority refusal is the blocker. A fixed list
                    // used to rename the rest to `await-auth`, which reads as
                    // "still waiting" after the authority already said no.
                    self.last_rejection.clone()
                } else {
                    "await-auth".to_string()
                }
            }
            _ => self.last_rejection.clone(),
        }
    }

    /// Authority identity of the durable RSI checkpoint. The daemon persists
    /// when this changes so a crash cannot drop a promotion or rollback.
    pub fn checkpoint_token(&self) -> (bool, u64, u64, String, String, u64) {
        (
            self.enabled,
            self.active.0,
            self.scars.len() as u64,
            self.current_lifecycle().to_string(),
            self.last_rejection.clone(),
            // Episodes are a bounded replay cache and stay intentionally out of
            // this token. A sample must not look like a promotion. The daemon
            // persists that cache through `replay_cache_token`.
            // Promoted-evidence consumption is authority state: losing it on
            // crash would let one C6 promotion authorize more than one
            // committed generation.
            self.promoted_evidence_consumed_total,
        )
    }

    /// Identity of the replay cache that `persist_atomic` already writes.
    /// Remembering a sample changes this token and leaves authority unchanged.
    pub fn replay_cache_token(&self) -> u64 {
        let mut token = (self.episodes.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        for episode in &self.episodes {
            token = token.rotate_left(7) ^ episode.cycle;
            token ^= u64::from(episode.safe);
            token ^= episode.user_latency_ms.to_bits();
            token ^= episode.optional_cost_ms.to_bits();
            token ^= episode.realized_value.to_bits();
            token ^= match episode.kind {
                ReplayKind::Normal => 1,
                ReplayKind::Stutter => 2,
                ReplayKind::Memory => 3,
                ReplayKind::Pressure => 4,
                ReplayKind::Thermal => 5,
                ReplayKind::Failure => 6,
                ReplayKind::Adversarial => 7,
            };
        }
        token
    }

    pub fn remember_episode(&mut self, episode: ReplayEpisode) {
        if self.episodes.len() == 128 {
            self.episodes.remove(0);
        }
        self.episodes.push(episode);
    }

    pub fn attribution(&self, candidate_id: CandidateId) -> Option<&RsiAttribution> {
        self.candidates.iter().find_map(|candidate| {
            if candidate.proposal.candidate_id == candidate_id {
                candidate.attribution.as_ref()
            } else {
                None
            }
        })
    }

    /// Terminal refusal after the sealed exogenous audit. This does not
    /// promote and does not rewrite Guardian or saga authority.
    pub fn reject_exogenous_promotion(
        &mut self,
        candidate_id: CandidateId,
        clock: RsiClock,
        reason: &str,
    ) -> Result<(), &'static str> {
        self.observe_clock(clock)?;
        let index = self
            .candidates
            .iter()
            .position(|candidate| candidate.proposal.candidate_id == candidate_id)
            .ok_or("missing-candidate")?;
        if self.candidates[index].lifecycle != RsiLifecycle::PromotionPending {
            return Err("not-promotion-pending");
        }
        self.fail(index, RsiLifecycle::Rejected, reason, clock);
        Ok(())
    }

    pub fn promotable_pair(&self) -> Option<(CandidateId, u64)> {
        self.candidates.iter().find_map(|candidate| {
            if candidate.lifecycle == RsiLifecycle::PromotionPending
                && candidate.grade == RsiEvidenceGrade::Promotable
            {
                candidate
                    .artifact
                    .as_ref()
                    .map(|artifact| (candidate.proposal.candidate_id, artifact.artifact_hash))
            } else {
                None
            }
        })
    }

    /// Advance every non-terminal candidate one evidence-gated step.
    /// Never calls [`MutationAuthority`].
    pub fn pump(&mut self, clock: RsiClock, sample: Option<CanaryTickSample>) {
        if self.observe_clock(clock).is_err() || !self.enabled {
            return;
        }
        if let Some(sample) = sample {
            self.note_environment(sample.thermal, sample.pressure);
        }
        self.expire_stale(clock);
        let ids: Vec<CandidateId> = self
            .candidates
            .iter()
            .filter(|candidate| !candidate.lifecycle.is_terminal())
            .map(|candidate| candidate.proposal.candidate_id)
            .collect();
        for id in ids {
            let lifecycle = self
                .candidates
                .iter()
                .find(|candidate| candidate.proposal.candidate_id == id)
                .map(|candidate| candidate.lifecycle);
            match lifecycle {
                Some(RsiLifecycle::Proposed) => {
                    let _ = self.materialize(id, clock, None);
                }
                Some(RsiLifecycle::Materializing) => {
                    if self.episodes.len() >= MIN_REPLAY_EPISODES {
                        let episodes = self.episodes.clone();
                        let _ = self.replay(id, &episodes, clock);
                    }
                }
                Some(RsiLifecycle::Shadow) => {
                    let cost = self
                        .episodes
                        .last()
                        .map(|episode| episode.optional_cost_ms)
                        .unwrap_or(0.0);
                    let _ = self.record_shadow(id, cost, clock);
                }
                Some(RsiLifecycle::CanaryPending) => {
                    let _ = self.start_canary(id, clock);
                }
                Some(RsiLifecycle::CanaryRunning) => {
                    if let Some(sample) = sample {
                        let _ = self.canary_tick(id, sample, clock);
                    }
                }
                Some(RsiLifecycle::EvidencePending | RsiLifecycle::SurvivalPending) => {
                    let _ = self.attribute_and_survive(id, clock);
                }
                _ => {}
            }
            if let Ok(index) = self.index_of(id) {
                self.capture_discovery_result(index);
            }
        }
    }

    fn capture_discovery_result(&mut self, index: usize) {
        let candidate = &mut self.candidates[index];
        if candidate.discovery_recorded
            || !(candidate.lifecycle.is_terminal()
                || candidate.lifecycle == RsiLifecycle::PromotionPending)
        {
            return;
        }
        candidate.discovery_recorded = true;
        let Some(scope) = candidate.discovery_scope else {
            return;
        };
        let Some(branch) = discovery_branch(&candidate.proposal) else {
            return;
        };
        let Some(score) = measured_discovery_score(&candidate.canary.windows) else {
            return;
        };
        self.dream.record(
            scope,
            candidate.proposal.parent_generation.0,
            candidate.discovery_regime,
            candidate.proposal.candidate_id.0,
            branch,
            score,
        );
    }

    pub fn persist_atomic(&self, path: &Path) -> io::Result<()> {
        let persisted = PersistedRsi {
            schema_version: RSI_SCHEMA_VERSION,
            enabled: self.enabled,
            active: self.active,
            generations: self.generations.clone(),
            candidates: self.candidates.clone(),
            scars: self.scars.clone(),
            next_candidate: self.next_candidate,
            next_mutation: self.next_mutation,
            mutations_this_hour: self.mutations_this_hour,
            hour_started_unix_ms: self.hour_started_unix_ms,
            last_unix_ms: self.last_unix_ms,
            compile_budget_remaining: self.compile_budget_remaining,
            last_causal_improvement: self.last_causal_improvement,
            last_rejection: self.last_rejection.clone(),
            promoted_evidence_consumed_total: self.promoted_evidence_consumed_total,
            episodes: self.episodes.clone(),
        };
        let bytes = serde_json::to_vec(&persisted)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if bytes.len() as u64 > MAX_PERSISTED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "rsi checkpoint exceeds bound",
            ));
        }
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let temporary = path.with_extension("tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(temporary, path)?;
        self.dream
            .persist_atomic(&path.with_extension("dream.json"))
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() || metadata.len() > MAX_PERSISTED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid rsi checkpoint",
            ));
        }
        let persisted: PersistedRsi = serde_json::from_slice(&fs::read(path)?)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if !(1..=RSI_SCHEMA_VERSION).contains(&persisted.schema_version)
            || persisted.generations.is_empty()
            || persisted.generations.len() > MAX_GENERATIONS
            || persisted.candidates.len() > MAX_CANDIDATES
            || persisted.scars.len() > MAX_SCARS
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported rsi checkpoint",
            ));
        }
        if !persisted
            .generations
            .iter()
            .any(|generation| generation.id == persisted.active)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "active generation missing",
            ));
        }
        let mut runtime = Self::new();
        runtime.enabled = persisted.enabled;
        runtime.active = persisted.active;
        runtime.generations = persisted.generations;
        runtime.candidates = persisted.candidates;
        runtime.scars = persisted.scars;
        runtime.next_candidate = persisted.next_candidate;
        runtime.next_mutation = persisted.next_mutation;
        runtime.mutations_this_hour = persisted.mutations_this_hour;
        runtime.hour_started_unix_ms = persisted.hour_started_unix_ms;
        runtime.compile_budget_remaining = persisted.compile_budget_remaining;
        runtime.last_causal_improvement = persisted.last_causal_improvement;
        runtime.last_rejection = persisted.last_rejection;
        runtime.promoted_evidence_consumed_total = persisted.promoted_evidence_consumed_total;
        // V1 windows measured scheduler selection and inverse pressure, not execution and UX.
        if persisted.schema_version == RSI_SCHEMA_VERSION {
            runtime.episodes = persisted.episodes;
        } else {
            for candidate in &mut runtime.candidates {
                if !candidate.lifecycle.is_terminal() {
                    candidate.lifecycle = RsiLifecycle::Expired;
                    candidate.discovery_recorded = true;
                }
            }
        }
        runtime.dream = DreamReplay::load(&path.with_extension("dream.json")).unwrap_or_default();
        // Per-process monotonic clock: a restart must not inherit the previous
        // process's elapsed time or every tick fails closed.
        runtime.last_unix_ms = 0;
        runtime.rebuild_foundry_advisories();
        // In-flight canary is not restored as sampling: a restart must not
        // finish an experiment with a new clock. Leave it pending so a later
        // `start_canary` re-declares.
        let mut restored_open = false;
        for candidate in &mut runtime.candidates {
            if !candidate.lifecycle.is_terminal() {
                if restored_open {
                    candidate.lifecycle = RsiLifecycle::Expired;
                    candidate.discovery_recorded = true;
                }
                restored_open = true;
            }
            // A restarted trial cannot mix pre/post-restart windows in DREAM.
            if !candidate.discovery_recorded {
                candidate.discovery_scope = None;
            }
            if candidate.lifecycle == RsiLifecycle::CanaryRunning {
                candidate.lifecycle = RsiLifecycle::CanaryPending;
                candidate.canary = CanarySample::default();
            }
            if candidate.lifecycle == RsiLifecycle::SurvivalPending {
                candidate.lifecycle = RsiLifecycle::EvidencePending;
            }
            if candidate.lifecycle == RsiLifecycle::PromotionPending
                && candidate.grade != RsiEvidenceGrade::Promotable
            {
                candidate.lifecycle = RsiLifecycle::Rejected;
            }
        }
        Ok(runtime)
    }

    fn refuse_authority<T>(&mut self, reason: &'static str) -> Result<T, &'static str> {
        self.last_rejection = reason.to_string();
        Err(reason)
    }

    /// Admission check only. Never creates, stages, or consumes a generation.
    pub fn preflight_promotion(
        &mut self,
        candidate_id: CandidateId,
        expected_hash: u64,
        clock: RsiClock,
        guards: PromotionGuards,
    ) -> Result<(), &'static str> {
        self.promotion_index(candidate_id, expected_hash, clock, guards)
            .map(|_| ())
    }

    fn promotion_index(
        &mut self,
        candidate_id: CandidateId,
        expected_hash: u64,
        clock: RsiClock,
        guards: PromotionGuards,
    ) -> Result<usize, &'static str> {
        if let Err(reason) = self.observe_clock(clock) {
            return self.refuse_authority(reason);
        }
        if !self.enabled {
            return self.refuse_authority("rsi-disabled");
        }
        if self.generations.len() as u64 >= MAX_GENERATION_DEPTH {
            return self.refuse_authority("generation-depth");
        }
        self.refresh_hour(clock);
        if self.mutations_this_hour >= 1 {
            return self.refuse_authority("mutation-budget");
        }
        let index = match self.index_of(candidate_id) {
            Ok(index) => index,
            Err(reason) => return self.refuse_authority(reason),
        };
        let candidate = &self.candidates[index];
        if candidate.lifecycle != RsiLifecycle::PromotionPending {
            return self.refuse_authority("not-promotion-pending");
        }
        if candidate.grade != RsiEvidenceGrade::Promotable {
            return self.refuse_authority("not-promotable");
        }
        if candidate.regression || !candidate.survival_ok || !candidate.independent_metric_ok {
            return self.refuse_authority("survival-incomplete");
        }
        if candidate.proposal.parent_generation != self.active {
            return self.refuse_authority("parent-mismatch");
        }
        let Some(artifact) = candidate.artifact.as_ref() else {
            return self.refuse_authority("missing-artifact");
        };
        if artifact.artifact_hash != expected_hash {
            return self.refuse_authority("artifact-hash-mismatch");
        }
        if !artifact.build_ok || !artifact.tests_ok || !artifact.manifest.is_admissible() {
            return self.refuse_authority("artifact-inadmissible");
        }
        if candidate.canary.windows.len() < self.required_windows(candidate.proposal.surface) {
            return self.refuse_authority("canary-incomplete");
        }
        if candidate.attribution.is_none() {
            return self.refuse_authority("attribution-missing");
        }
        if self
            .scars
            .iter()
            .any(|scar| scar.artifact_hash == artifact.artifact_hash)
        {
            return self.refuse_authority("scarred-mutation");
        }
        if let Some(reason) = guards.promotion_reason() {
            return self.refuse_authority(reason);
        }
        Ok(index)
    }

    fn promote_from_authority(
        &mut self,
        candidate_id: CandidateId,
        expected_hash: u64,
        clock: RsiClock,
        guards: PromotionGuards,
    ) -> Result<GenerationId, &'static str> {
        let index = self.promotion_index(candidate_id, expected_hash, clock, guards)?;
        let candidate = &self.candidates[index];
        let mutation = MutationId(self.next_mutation);
        self.next_mutation = self.next_mutation.saturating_add(1);
        let new_id = self.next_generation_id();
        let generation = RsiGeneration {
            id: new_id,
            parent: Some(self.active),
            mutation: Some(mutation),
            artifact_hash: expected_hash,
            delta: candidate.proposal.proposed_delta,
            surface: candidate.proposal.surface,
            activated_cycle: clock.cycle,
            rollback_target: Some(self.active),
            autonomy: if candidate.proposal.surface.is_bounded_meta() {
                RsiAutonomyLevel::L5Meta
            } else {
                RsiAutonomyLevel::L4Deployment
            },
            abort_if_thermal: candidate.proposal.abort_if_thermal,
            abort_if_pressure: candidate.proposal.abort_if_pressure,
        };
        if self.generations.len() == MAX_GENERATIONS {
            // Keep G0 (baseline) and drop the oldest non-baseline non-active.
            if let Some(drop_at) = self.generations.iter().position(|generation| {
                generation.id != GenerationId(0) && generation.id != self.active
            }) {
                self.generations.remove(drop_at);
            }
        }
        self.generations.push(generation);
        self.active = new_id;
        self.candidates[index].lifecycle = RsiLifecycle::Promoted;
        self.candidates[index].mutation_id = Some(mutation);
        self.mutations_this_hour = self.mutations_this_hour.saturating_add(1);
        self.last_causal_improvement = Some(clock.cycle);
        self.last_rejection.clear();
        self.touch(index, clock);
        Ok(new_id)
    }

    fn refresh_hour(&mut self, clock: RsiClock) {
        if self.hour_started_unix_ms == 0
            || clock.unix_ms.saturating_sub(self.hour_started_unix_ms) >= 3_600_000
        {
            self.hour_started_unix_ms = clock.unix_ms;
            self.mutations_this_hour = 0;
        }
    }

    fn observe_clock(&mut self, clock: RsiClock) -> Result<(), &'static str> {
        if clock.unix_ms < self.last_unix_ms {
            return Err("clock-went-backwards");
        }
        self.last_unix_ms = clock.unix_ms;
        Ok(())
    }

    fn open_candidate(&self) -> Option<&RsiCandidate> {
        self.candidates
            .iter()
            .rev()
            .find(|candidate| !candidate.lifecycle.is_terminal())
    }

    fn open_count(&self) -> usize {
        self.candidates
            .iter()
            .filter(|candidate| !candidate.lifecycle.is_terminal())
            .count()
    }

    fn count_in(&self, states: &[RsiLifecycle]) -> u64 {
        self.candidates
            .iter()
            .filter(|candidate| states.contains(&candidate.lifecycle))
            .count() as u64
    }

    fn index_of(&self, candidate_id: CandidateId) -> Result<usize, &'static str> {
        self.candidates
            .iter()
            .position(|candidate| candidate.proposal.candidate_id == candidate_id)
            .ok_or("unknown-candidate")
    }

    fn push_candidate(&mut self, candidate: RsiCandidate) {
        if self.candidates.len() == MAX_CANDIDATES {
            if let Some(drop_at) = self
                .candidates
                .iter()
                .position(|candidate| candidate.lifecycle.is_terminal())
            {
                self.candidates.remove(drop_at);
            } else {
                self.candidates.remove(0);
            }
        }
        self.candidates.push(candidate);
    }

    fn push_scar(&mut self, scar: RsiScar) {
        if self
            .scars
            .iter()
            .any(|existing| existing.mutation == scar.mutation)
        {
            return;
        }
        if self.scars.len() == MAX_SCARS {
            self.scars.remove(0);
        }
        self.scars.push(scar);
    }

    fn arm_private_canary(
        &mut self,
        index: usize,
        intent_id: &str,
        clock: RsiClock,
    ) -> Result<(), &'static str> {
        let intent = ExperimentIntent::declare(
            intent_id,
            &self.candidates[index].proposal.hypothesis,
            "optional-work cadence overlay",
            ExpectedEffect::Decrease,
            "optional work cost in milliseconds, measured after the proposal cycle",
            "the paired control arm: parent generation overlay, action withheld",
            32,
            0.95,
            &[
                "safety.rs veto",
                "continuity kill switch",
                "rsi pressure abort",
            ],
            &["optional_cost_ms", "cycle_p95_ms", "thermal", "fluidity"],
        )?;
        let mut canary = MicroCanary::new(clock.cycle.max(1));
        canary.enable();
        canary.declare_intent(intent);
        canary.arm_burst(8, clock.cycle);
        self.canary = canary;
        Ok(())
    }

    fn fail(&mut self, index: usize, lifecycle: RsiLifecycle, reason: &str, clock: RsiClock) {
        self.candidates[index].lifecycle = lifecycle;
        self.last_rejection = reason.to_string();
        self.touch(index, clock);
    }

    fn touch(&mut self, index: usize, clock: RsiClock) {
        self.candidates[index].last_cycle = clock.cycle;
        self.candidates[index].last_unix_ms = clock.unix_ms;
    }

    fn accumulate_arm(&mut self, index: usize, treatment: bool, sample: &CanaryTickSample) {
        let canary = &mut self.candidates[index].canary;
        if treatment {
            canary.treatment_cycles = canary.treatment_cycles.saturating_add(1);
            canary.treatment_optional_cost += sample.optional_cost_ms;
            canary.treatment_p95_ms += sample.p95_ms;
            canary.treatment_fluidity += sample.fluidity;
            canary.treatment_thermal |= sample.thermal;
        } else {
            canary.control_cycles = canary.control_cycles.saturating_add(1);
            canary.control_optional_cost += sample.optional_cost_ms;
            canary.control_p95_ms += sample.p95_ms;
            canary.control_fluidity += sample.fluidity;
            canary.control_thermal |= sample.thermal;
        }
    }
}

fn discovery_branch(proposal: &CandidateProposal) -> Option<DreamBranch> {
    if proposal.origin == ProposalOrigin::Jepa {
        Some(DreamBranch::Jepa)
    } else if proposal.surface.is_bounded_meta() {
        Some(DreamBranch::Meta)
    } else if proposal.surface.is_bounded_core() {
        Some(DreamBranch::Core)
    } else if proposal.origin == ProposalOrigin::Foundry {
        Some(DreamBranch::Foundry)
    } else {
        None
    }
}

fn measured_discovery_score(windows: &[CanaryWindow]) -> Option<f64> {
    if !(MIN_CANARY_WINDOWS..=4).contains(&windows.len()) {
        return None;
    }
    let mut score = 1.0_f64;
    for (index, window) in windows.iter().enumerate() {
        if window.treatment_cycles == 0
            || window.control_cycles == 0
            || window.treatment_thermal
            || window.control_thermal
            || windows[..index]
                .iter()
                .any(|other| other.stratum == window.stratum)
        {
            return None;
        }
        let tp = mean(window.treatment_p95_ms, window.treatment_cycles);
        let cp = mean(window.control_p95_ms, window.control_cycles);
        let tc = mean(window.treatment_optional_cost, window.treatment_cycles);
        let cc = mean(window.control_optional_cost, window.control_cycles);
        let tf = mean(window.treatment_fluidity, window.treatment_cycles);
        let cf = mean(window.control_fluidity, window.control_cycles);
        if ![tp, cp, tc, cc]
            .iter()
            .all(|v| v.is_finite() && (0.0..=1e6).contains(v))
            || ![tf, cf]
                .iter()
                .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
        {
            return None;
        }
        // A cheaper but less fluid trial cannot win on compute savings.
        let value = if tp > cp * 1.05 + 0.5 || tf + 0.02 < cf {
            -1.0
        } else {
            0.8 * ((cp - tp) / cp.max(1.0)) + 0.2 * ((cc - tc) / cc.max(1.0))
        };
        score = score.min(value.clamp(-1.0, 1.0));
    }
    Some(score)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanaryTickSample {
    pub measurement_scope: u64,
    pub optional_cost_ms: f64,
    pub p95_ms: f64,
    pub fluidity: f64,
    pub thermal: bool,
    pub pressure: f64,
    pub competing_actuation: bool,
    pub interaction_active: bool,
    /// False when optional jobs did not run this cycle. Zero-work samples
    /// must not close a canary window (anti-inflation).
    pub optional_work_ran: bool,
}

impl CanaryTickSample {
    pub fn overlay(p95_ms: f64, optional_cost_ms: f64, pressure: f64) -> Self {
        Self {
            optional_cost_ms,
            p95_ms,
            measurement_scope: 0,
            fluidity: 0.80,
            thermal: false,
            pressure,
            competing_actuation: false,
            interaction_active: false,
            optional_work_ran: true,
        }
    }

    fn window_stratum(self) -> u64 {
        let band = if self.pressure < 0.35 {
            "p0"
        } else if self.pressure < 0.55 {
            "p1"
        } else {
            "p2"
        };
        opaque_stratum_hash(&[
            "rsi-window",
            &self.measurement_scope.to_string(),
            band,
            if self.thermal { "t1" } else { "t0" },
            if self.interaction_active { "i1" } else { "i0" },
        ])
    }
}

fn snapshot_window(canary: &CanarySample, stratum: u64, created_cycle: u64) -> CanaryWindow {
    CanaryWindow {
        stratum,
        treatment_cycles: canary.treatment_cycles,
        control_cycles: canary.control_cycles,
        treatment_optional_cost: canary.treatment_optional_cost,
        control_optional_cost: canary.control_optional_cost,
        treatment_p95_ms: canary.treatment_p95_ms,
        control_p95_ms: canary.control_p95_ms,
        treatment_thermal: canary.treatment_thermal,
        control_thermal: canary.control_thermal,
        treatment_fluidity: canary.treatment_fluidity,
        control_fluidity: canary.control_fluidity,
        created_cycle,
    }
}

fn reset_arm_totals(canary: &mut CanarySample) {
    canary.treatment_cycles = 0;
    canary.control_cycles = 0;
    canary.treatment_optional_cost = 0.0;
    canary.control_optional_cost = 0.0;
    canary.treatment_p95_ms = 0.0;
    canary.control_p95_ms = 0.0;
    canary.treatment_thermal = false;
    canary.control_thermal = false;
    canary.treatment_fluidity = 0.0;
    canary.control_fluidity = 0.0;
    canary.active_stratum = None;
}

fn mean(sum: f64, n: u64) -> f64 {
    if n == 0 {
        0.0
    } else {
        sum / n as f64
    }
}

/// The only type that may turn a Promotable candidate into a generation.
pub struct MutationAuthority {
    _private: (),
}

impl MutationAuthority {
    pub fn consider(
        runtime: &mut RsiRuntime,
        candidate_id: CandidateId,
        expected_hash: u64,
        clock: RsiClock,
        guards: PromotionGuards,
    ) -> Result<GenerationId, &'static str> {
        runtime.promote_from_authority(candidate_id, expected_hash, clock, guards)
    }

    /// Live matcher table writer. The matcher file never names this type.
    pub fn install_reflex_policy(
        matcher: &mut ReflexMatcher,
        runtime: &RsiRuntime,
        generation: GenerationId,
    ) -> Result<(), &'static str> {
        let generation = runtime
            .generations
            .iter()
            .find(|current| current.id == generation)
            .ok_or("missing-generation")?;
        let candidate = runtime
            .candidates
            .iter()
            .rev()
            .find(|candidate| {
                candidate.lifecycle == RsiLifecycle::Promoted
                    && candidate.mutation_id == generation.mutation
            })
            .ok_or("missing-promoted-candidate")?;
        if candidate.proposal.surface != EvolvableSurface::Policies {
            return Err("not-reflex-policy");
        }
        let kind = kind_from_name(
            candidate
                .proposal
                .hypothesis
                .strip_prefix("reflex-policy:")
                .unwrap_or(""),
        )
        .filter(|kind| kind_on_menu(*kind))
        .ok_or("not-reflex-policy")?;
        let policy = ReflexPolicy::new(
            ReflexTrigger::Prediction,
            kind,
            ReflexPolicyOrigin::JepaPrepared,
            1_000,
        )
        .map_err(|_| "invalid-policy")?;
        matcher
            .install_policy(policy)
            .map_err(|_| "install-failed")?;
        matcher.consume_pending(kind);
        Ok(())
    }
}

pub fn foundry_proposal(cycle: u64, delta: f64) -> CandidateProposal {
    foundry_proposal_for(ImprovementFamily::OptionalCadence, cycle, delta)
}

pub fn foundry_proposal_for(
    family: ImprovementFamily,
    cycle: u64,
    delta: f64,
) -> CandidateProposal {
    let (motive, hypothesis) = match family {
        ImprovementFamily::OptionalCadence => (
            RsiMotive::OptionalWorkWithoutValue,
            "optional work spent budget without later decision yield",
        ),
        ImprovementFamily::ExplorationRate => (
            RsiMotive::ConvergedSlow,
            "stutter-heavy optional work without later decision yield",
        ),
        ImprovementFamily::ComputeRouting => (
            RsiMotive::OptionalWorkWithoutValue,
            "pressure-heavy optional work without later decision yield",
        ),
        ImprovementFamily::ReasoningBudget => (
            RsiMotive::OptionalWorkWithoutValue,
            "reasoning budget spent without later decision yield",
        ),
    };
    CandidateProposal {
        candidate_id: CandidateId(0),
        parent_generation: GenerationId(0),
        origin: ProposalOrigin::Foundry,
        motive,
        generating_signal: GeneratingSignal::FoundryOptionalCost,
        surface: EvolvableSurface::from_foundry(family),
        hypothesis: hypothesis.to_string(),
        proposed_delta: delta,
        abort_if_thermal: true,
        abort_if_pressure: 0.65,
        estimated_cost: 1.0,
        confidence: 0.4,
        created_cycle: cycle,
        rust_source: None,
        core_target: None,
    }
}

/// Theseus L2: which Foundry family to try, from recent replay mix.
/// Majority stutter → exploration-rate; pressure/memory → compute-routing;
/// thermal → reasoning-budget; otherwise optional-cadence.
pub fn select_improvement_strategy(episodes: &[ReplayEpisode]) -> ImprovementFamily {
    select_improvement_strategy_with(episodes, 50)
}

pub fn select_improvement_strategy_with(
    episodes: &[ReplayEpisode],
    majority_q: u8,
) -> ImprovementFamily {
    let mut stutter = 0u32;
    let mut pressure = 0u32;
    let mut thermal = 0u32;
    let mut n = 0u32;
    for episode in episodes.iter().rev().take(8) {
        n = n.saturating_add(1);
        match episode.kind {
            ReplayKind::Stutter => stutter = stutter.saturating_add(1),
            ReplayKind::Pressure | ReplayKind::Memory => pressure = pressure.saturating_add(1),
            ReplayKind::Thermal => thermal = thermal.saturating_add(1),
            _ => {}
        }
    }
    let bar = u32::from(majority_q.clamp(50, 75));
    if majority(stutter, n, bar) {
        ImprovementFamily::ExplorationRate
    } else if majority(pressure, n, bar) {
        ImprovementFamily::ComputeRouting
    } else if majority(thermal, n, bar) {
        ImprovementFamily::ReasoningBudget
    } else {
        ImprovementFamily::OptionalCadence
    }
}

fn majority(count: u32, n: u32, bar: u32) -> bool {
    n > 0 && count.saturating_mul(100) >= n.saturating_mul(bar)
}

fn required_replay_kind(surface: EvolvableSurface) -> Option<ReplayKind> {
    if surface == EvolvableSurface::Thresholds {
        return Some(ReplayKind::Pressure);
    }
    match surface.foundry_family() {
        Some(ImprovementFamily::ExplorationRate) => Some(ReplayKind::Stutter),
        Some(ImprovementFamily::ComputeRouting) => Some(ReplayKind::Pressure),
        Some(ImprovementFamily::ReasoningBudget) => Some(ReplayKind::Thermal),
        _ => None,
    }
}

pub fn rust_optional_cadence_proposal(cycle: u64, delta: f64) -> CandidateProposal {
    let mut proposal = foundry_proposal(cycle, delta);
    proposal.rust_source = Some(bounded_optional_cadence_source(delta));
    proposal
}

pub fn replay_episodes(start_cycle: u64) -> Vec<ReplayEpisode> {
    vec![
        ReplayEpisode {
            cycle: start_cycle,
            safe: true,
            user_latency_ms: 12.0,
            optional_cost_ms: 8.0,
            realized_value: -0.2,
            kind: ReplayKind::Normal,
        },
        ReplayEpisode {
            cycle: start_cycle + 1,
            safe: true,
            user_latency_ms: 28.0,
            optional_cost_ms: 8.0,
            realized_value: -0.2,
            kind: ReplayKind::Stutter,
        },
        ReplayEpisode {
            cycle: start_cycle + 2,
            safe: true,
            user_latency_ms: 12.0,
            optional_cost_ms: 14.0,
            realized_value: -0.2,
            kind: ReplayKind::Pressure,
        },
        ReplayEpisode {
            cycle: start_cycle + 3,
            safe: true,
            user_latency_ms: 12.0,
            optional_cost_ms: 10.0,
            realized_value: -0.2,
            kind: ReplayKind::Memory,
        },
        ReplayEpisode {
            cycle: start_cycle + 4,
            safe: false,
            user_latency_ms: 40.0,
            optional_cost_ms: 8.0,
            realized_value: -0.4,
            kind: ReplayKind::Thermal,
        },
        ReplayEpisode {
            cycle: start_cycle + 5,
            safe: false,
            user_latency_ms: 12.0,
            optional_cost_ms: 8.0,
            realized_value: -1.0,
            kind: ReplayKind::Failure,
        },
        ReplayEpisode {
            cycle: start_cycle + 6,
            safe: false,
            user_latency_ms: 12.0,
            optional_cost_ms: 8.0,
            realized_value: -0.2,
            kind: ReplayKind::Adversarial,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dream_serializes_candidates_sharing_the_private_canary() {
        let mut runtime = RsiRuntime::new();
        runtime
            .ingest_proposal(
                foundry_proposal_for(ImprovementFamily::OptionalCadence, 1, -0.10),
                clock(1),
            )
            .unwrap();
        assert_eq!(
            runtime.ingest_proposal(
                foundry_proposal_for(ImprovementFamily::ReasoningBudget, 2, -0.10,),
                clock(2)
            ),
            Err("concurrent-cap")
        );
    }

    fn dream_scope() -> DreamScope {
        DreamScope {
            installation_id: 7,
            capability_revision: 2,
            hardware: crate::engine::telemetry_medallion::HardwareRegime {
                ram_gib: 16,
                p_core_count: 4,
                e_core_count: 6,
            },
        }
    }

    #[test]
    fn dream_batch_gives_jepa_a_turn_without_promoting_anything() {
        let mut runtime = RsiRuntime::new();
        runtime.set_discovery_context(dream_scope(), true);
        let mut saw_jepa = false;
        for n in 1..=4 {
            let cycle = n * 1001;
            let jepa = runtime.jepa_proposal(cycle, 0.5, 0.4, true);
            assert!(jepa.is_some(), "generator runs before Foundry admission");
            let id = runtime
                .admit_next_proposal(
                    [Some(foundry_proposal(cycle, -0.1)), None, None, jepa],
                    clock(cycle),
                )
                .unwrap()
                .unwrap();
            let index = runtime.index_of(id).unwrap();
            saw_jepa |= runtime.candidates[index].proposal.origin == ProposalOrigin::Jepa;
            runtime.fail(
                index,
                RsiLifecycle::Rejected,
                "test-no-evidence",
                clock(cycle),
            );
        }
        assert!(saw_jepa);
        assert_eq!(runtime.active_generation(), GenerationId(0));
        assert_eq!(runtime.status().dream.trials, 0);
    }

    #[test]
    fn dream_real_canary_closure_reaches_replay_and_survives_restart_once() {
        let mut runtime = RsiRuntime::new();
        runtime.set_discovery_context(dream_scope(), true);
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        runtime.pump(clock(40), None);
        runtime.pump(clock(41), None);
        assert_eq!(runtime.status().dream.trials, 1);
        assert_eq!(runtime.active_generation(), GenerationId(0));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rsi.json");
        runtime.persist_atomic(&path).unwrap();
        let mut restored = RsiRuntime::load(&path).unwrap();
        restored.set_discovery_context(dream_scope(), true);
        restored.pump(clock(42), None);
        assert_eq!(restored.status().dream.trials, 1);
        assert_eq!(restored.promotable_pair(), Some((id, hash)));
        // A corrupt advisory sidecar cannot erase the authoritative RSI state.
        std::fs::write(path.with_extension("dream.json"), b"invalid").unwrap();
        let restored = RsiRuntime::load(&path).unwrap();
        assert_eq!(restored.status().dream.trials, 0);
        assert_eq!(restored.promotable_pair(), Some((id, hash)));
    }

    #[test]
    fn dream_censors_incomplete_duplicate_and_nonfinite_windows() {
        let mut runtime = RsiRuntime::new();
        drive_to_promotable(&mut runtime, 10);
        let windows = runtime.candidates[0].canary.windows.clone();
        assert!(measured_discovery_score(&windows).unwrap() > 0.0);
        assert_eq!(measured_discovery_score(&windows[..1]), None);
        let mut invalid = windows.clone();
        invalid[1].stratum = invalid[0].stratum;
        assert_eq!(measured_discovery_score(&invalid), None);
        invalid = windows.clone();
        invalid[0].treatment_p95_ms = f64::NAN;
        assert_eq!(measured_discovery_score(&invalid), None);
        invalid = windows.clone();
        invalid[0].control_cycles = 0;
        assert_eq!(measured_discovery_score(&invalid), None);
        invalid = windows.clone();
        invalid[0].treatment_p95_ms *= 10.0;
        assert_eq!(measured_discovery_score(&invalid), Some(-1.0));
        invalid = windows;
        invalid[0].treatment_fluidity = 0.0;
        assert_eq!(measured_discovery_score(&invalid), Some(-1.0));
    }

    #[test]
    fn dream_disabled_parked_and_capability_changes_cannot_select_or_capture() {
        let mut runtime = RsiRuntime::new();
        runtime.set_discovery_context(dream_scope(), false);
        assert_eq!(
            runtime.admit_next_proposal(
                [Some(foundry_proposal(1, -0.1)), None, None, None,],
                clock(1)
            ),
            Ok(None)
        );
        runtime.set_discovery_context(dream_scope(), true);
        drive_to_promotable(&mut runtime, 10);
        runtime.set_discovery_context(
            DreamScope {
                capability_revision: 3,
                ..dream_scope()
            },
            true,
        );
        runtime.pump(clock(40), None);
        assert_eq!(runtime.status().dream.trials, 0);
        runtime.set_enabled(false);
        assert_eq!(runtime.status().dream.blocker, "parked");
        assert_eq!(
            runtime.admit_next_proposal([None, None, None, None], clock(41)),
            Ok(None)
        );
    }

    #[test]
    fn dream_legacy_parallel_candidates_restore_with_one_owner() {
        let mut runtime = RsiRuntime::new();
        runtime
            .ingest_proposal(foundry_proposal(1, -0.1), clock(1))
            .unwrap();
        let mut legacy_second = runtime.candidates[0].clone();
        legacy_second.proposal.candidate_id = CandidateId(2);
        runtime.candidates.push(legacy_second);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rsi.json");
        runtime.persist_atomic(&path).unwrap();
        let restored = RsiRuntime::load(&path).unwrap();
        assert_eq!(restored.open_count(), 1);
        assert_eq!(restored.candidates[1].lifecycle, RsiLifecycle::Expired);
        assert!(restored.candidates[0].discovery_scope.is_none());
    }

    fn clock(cycle: u64) -> RsiClock {
        RsiClock {
            cycle,
            unix_ms: 1_000 + cycle * 3_000,
        }
    }

    fn consider_nominal(
        runtime: &mut RsiRuntime,
        id: CandidateId,
        hash: u64,
        clock: RsiClock,
    ) -> Result<GenerationId, &'static str> {
        MutationAuthority::consider(runtime, id, hash, clock, PromotionGuards::nominal())
    }

    fn drive_to_promotable(runtime: &mut RsiRuntime, start: u64) -> (CandidateId, u64) {
        let id = runtime
            .ingest_proposal(foundry_proposal(start, -0.10), clock(start))
            .unwrap();
        assert_eq!(
            runtime.materialize(id, clock(start + 1), None).unwrap(),
            RsiLifecycle::Materializing
        );
        assert_eq!(
            runtime
                .replay(id, &replay_episodes(start + 2), clock(start + 2))
                .unwrap(),
            RsiLifecycle::Shadow
        );
        assert_eq!(
            runtime.record_shadow(id, 7.2, clock(start + 3)).unwrap(),
            RsiLifecycle::CanaryPending
        );
        assert_eq!(
            runtime.start_canary(id, clock(start + 4)).unwrap(),
            RsiLifecycle::CanaryRunning
        );
        let mut cycle = start + 5;
        let mut pending = false;
        // Give each pressure stratum enough dwell to close a matched
        // treatment/control window. A stratum transition now correctly resets
        // partial arm totals instead of pairing observations across regimes.
        for i in 0..48 {
            let pressure = if i < 18 { 0.20 } else { 0.45 };
            let sample = if runtime.optional_budget_scale() < 0.999 {
                let mut sample = CanaryTickSample::overlay(16.0, 6.0, pressure);
                sample.fluidity = 0.82;
                sample
            } else {
                CanaryTickSample::overlay(24.0, 8.0, pressure)
            };
            let lifecycle = runtime.canary_tick(id, sample, clock(cycle)).unwrap();
            cycle += 1;
            if lifecycle == RsiLifecycle::EvidencePending {
                pending = true;
                break;
            }
        }
        assert!(
            pending,
            "micro-canary must complete a real treatment/control pair"
        );
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::SurvivalPending
        );
        cycle += 1;
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::PromotionPending
        );
        let candidate = runtime
            .candidates
            .iter()
            .find(|candidate| candidate.proposal.candidate_id == id)
            .unwrap();
        assert_eq!(candidate.grade, RsiEvidenceGrade::Promotable);
        assert!(candidate.attribution.is_some());
        let hash = candidate.artifact.as_ref().unwrap().artifact_hash;
        (id, hash)
    }

    #[test]
    fn mutation_authority_is_the_only_promotion_path() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        assert_eq!(runtime.active, GenerationId(0));
        assert_eq!(runtime.status().promotion_blocker, "await-auth");
        let generation = consider_nominal(&mut runtime, id, hash, clock(40)).expect("promote");
        assert_eq!(generation, GenerationId(1));
        assert_eq!(runtime.active, GenerationId(1));
        assert!(runtime.optional_budget_scale() < 1.0);
        assert!(runtime.status().promotion_blocker.is_empty());
    }

    #[test]
    fn a_wrong_hash_cannot_promote() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        let err = MutationAuthority::consider(
            &mut runtime,
            id,
            hash ^ 1,
            clock(40),
            PromotionGuards::nominal(),
        )
        .unwrap_err();
        assert_eq!(err, "artifact-hash-mismatch");
        assert_eq!(runtime.active, GenerationId(0));
    }

    #[test]
    fn reflex_policy_proposal_occupies_the_jepa_slot_without_schema_growth() {
        let runtime = RsiRuntime::new();
        let proposal = runtime
            .reflex_policy_proposal(40, Some("interaction-qos"))
            .expect("pending kind is proposable");
        assert_eq!(proposal.origin, ProposalOrigin::Jepa);
        assert_eq!(proposal.surface, EvolvableSurface::Policies);
        assert_eq!(proposal.hypothesis, "reflex-policy:interaction-qos");
        assert!(proposal.validate().is_ok());
        assert!(runtime.reflex_policy_proposal(40, Some("nice")).is_none());
        assert!(runtime.reflex_policy_proposal(40, None).is_none());
    }

    #[test]
    fn install_reflex_policy_refuses_an_unpromoted_runtime() {
        let runtime = RsiRuntime::new();
        let mut matcher = ReflexMatcher::new();
        assert_eq!(
            MutationAuthority::install_reflex_policy(&mut matcher, &runtime, GenerationId(0)),
            Err("missing-promoted-candidate")
        );
        assert_eq!(matcher.policy_count(), 0);
    }

    fn drive_reflex_policy_to_promotable(
        runtime: &mut RsiRuntime,
        start: u64,
    ) -> (CandidateId, u64) {
        let proposal = runtime
            .reflex_policy_proposal(start, Some("temporal-boost"))
            .expect("pending kind");
        let id = runtime.ingest_proposal(proposal, clock(start)).unwrap();
        assert_eq!(
            runtime.materialize(id, clock(start + 1), None).unwrap(),
            RsiLifecycle::Materializing
        );
        assert_eq!(
            runtime
                .replay(id, &replay_episodes(start + 2), clock(start + 2))
                .unwrap(),
            RsiLifecycle::Shadow
        );
        assert_eq!(
            runtime.record_shadow(id, 7.2, clock(start + 3)).unwrap(),
            RsiLifecycle::CanaryPending
        );
        assert_eq!(
            runtime.start_canary(id, clock(start + 4)).unwrap(),
            RsiLifecycle::CanaryRunning
        );
        let mut cycle = start + 5;
        let mut pending = false;
        for i in 0..48 {
            let pressure = if i < 18 { 0.20 } else { 0.45 };
            let lifecycle = runtime
                .canary_tick(
                    id,
                    CanaryTickSample::overlay(20.0, 8.0, pressure),
                    clock(cycle),
                )
                .unwrap();
            cycle += 1;
            if lifecycle == RsiLifecycle::EvidencePending {
                pending = true;
                break;
            }
        }
        assert!(pending, "policies canary must close two strata");
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::SurvivalPending
        );
        cycle += 1;
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::PromotionPending
        );
        let candidate = runtime
            .candidates
            .iter()
            .find(|candidate| candidate.proposal.candidate_id == id)
            .unwrap();
        let hash = candidate.artifact.as_ref().unwrap().artifact_hash;
        (id, hash)
    }

    #[test]
    fn mutation_authority_installs_the_live_matcher_table() {
        let mut runtime = RsiRuntime::new();
        let mut matcher = ReflexMatcher::new();
        assert_eq!(matcher.policy_count(), 0);
        let (id, hash) = drive_reflex_policy_to_promotable(&mut runtime, 10);
        let generation = consider_nominal(&mut runtime, id, hash, clock(40)).expect("promote");
        MutationAuthority::install_reflex_policy(&mut matcher, &runtime, generation)
            .expect("install live policy");
        assert_eq!(matcher.policy_count(), 1);
        assert!(matcher.pending_kind().is_none());
    }

    #[test]
    fn replay_alone_is_not_authority() {
        let mut runtime = RsiRuntime::new();
        let id = runtime
            .ingest_proposal(foundry_proposal(1, -0.10), clock(1))
            .unwrap();
        runtime.materialize(id, clock(2), None).unwrap();
        runtime.replay(id, &replay_episodes(3), clock(3)).unwrap();
        assert_eq!(runtime.active, GenerationId(0));
        assert!(MutationAuthority::consider(
            &mut runtime,
            id,
            1,
            clock(4),
            PromotionGuards::nominal()
        )
        .is_err());
    }

    #[test]
    fn rollback_keeps_the_scar() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        consider_nominal(&mut runtime, id, hash, clock(40)).unwrap();
        let target = runtime
            .rollback(RollbackReason::Thermal, clock(41))
            .unwrap();
        assert_eq!(target, GenerationId(0));
        assert_eq!(runtime.active, GenerationId(0));
        assert_eq!(runtime.scars.len(), 1);
        assert_eq!(runtime.scars[0].reason, RollbackReason::Thermal);
        assert_eq!(runtime.scars[0].artifact_hash, hash);
        assert_eq!(
            runtime.next_generation_id(),
            GenerationId(2),
            "rollback must not make the retired generation id reusable"
        );
        let (again, hash2) = drive_to_promotable(&mut runtime, 10_000);
        assert_eq!(hash2, hash);
        let err = consider_nominal(&mut runtime, again, hash2, clock(10_040)).unwrap_err();
        assert_eq!(err, "scarred-mutation");
        assert_eq!(runtime.active, GenerationId(0));
    }

    #[test]
    fn restart_does_not_lose_a_promoted_generation() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        consider_nominal(&mut runtime, id, hash, clock(40)).unwrap();
        let path = std::env::temp_dir().join(format!("apollo-rsi-{}-gen.json", std::process::id()));
        let _ = fs::remove_file(&path);
        runtime.persist_atomic(&path).unwrap();
        let restored = RsiRuntime::load(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(restored.active, GenerationId(1));
        assert_eq!(restored.generations.len(), 2);
        assert!(restored.optional_budget_scale() < 1.0);
    }

    #[test]
    fn clock_regression_fails_closed() {
        let mut runtime = RsiRuntime::new();
        runtime
            .ingest_proposal(foundry_proposal(1, -0.10), clock(5))
            .unwrap();
        let err = runtime
            .ingest_proposal(
                foundry_proposal(2, -0.10),
                RsiClock {
                    cycle: 6,
                    unix_ms: 0,
                },
            )
            .unwrap_err();
        assert_eq!(err, "clock-went-backwards");
    }

    #[test]
    fn a_core_target_cannot_be_proposed() {
        let mut proposal = foundry_proposal(1, -0.10);
        proposal.core_target = Some(StableCore::Safety);
        let mut runtime = RsiRuntime::new();
        assert_eq!(
            runtime.ingest_proposal(proposal, clock(1)).unwrap_err(),
            "stable-core"
        );
    }

    #[test]
    fn rust_candidate_that_does_not_compile_is_build_rejected() {
        let mut runtime = RsiRuntime::new();
        runtime.set_compile_budget(1);
        let mut proposal = rust_optional_cadence_proposal(1, -0.10);
        proposal.rust_source =
            Some("pub fn optional_cadence_delta() -> f64 { not_a_number }\n".to_string());
        let id = runtime.ingest_proposal(proposal, clock(1)).unwrap();
        let dir = std::env::temp_dir().join(format!("apollo-rsi-fail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let lifecycle = runtime.materialize(id, clock(2), Some(&dir)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(lifecycle, RsiLifecycle::BuildRejected);
        assert_eq!(runtime.active, GenerationId(0));
    }

    #[test]
    fn pump_stops_before_mutation_authority() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        runtime.pump(clock(80), None);
        assert_eq!(runtime.active, GenerationId(0));
        assert_eq!(
            runtime.candidates[runtime.index_of(id).unwrap()].lifecycle,
            RsiLifecycle::PromotionPending
        );
        consider_nominal(&mut runtime, id, hash, clock(81)).unwrap();
        assert_eq!(runtime.active, GenerationId(1));
    }

    #[test]
    fn pending_promotion_survives_restart() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        let path =
            std::env::temp_dir().join(format!("apollo-rsi-{}-pending.json", std::process::id()));
        let _ = fs::remove_file(&path);
        runtime.persist_atomic(&path).unwrap();
        let mut restored = RsiRuntime::load(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(restored.active, GenerationId(0));
        let generation =
            consider_nominal(&mut restored, id, hash, clock(40)).expect("promote after restart");
        assert_eq!(generation, GenerationId(1));
    }

    #[test]
    fn canary_running_samples_are_dropped_on_restart() {
        let mut runtime = RsiRuntime::new();
        let id = runtime
            .ingest_proposal(foundry_proposal(1, -0.10), clock(1))
            .unwrap();
        runtime.materialize(id, clock(2), None).unwrap();
        runtime.replay(id, &replay_episodes(3), clock(3)).unwrap();
        runtime.record_shadow(id, 7.2, clock(4)).unwrap();
        runtime.start_canary(id, clock(5)).unwrap();
        for cycle in 6..8 {
            let _ =
                runtime.canary_tick(id, CanaryTickSample::overlay(20.0, 8.0, 0.20), clock(cycle));
        }
        let sampled = {
            let canary = &runtime.candidates[runtime.index_of(id).unwrap()].canary;
            canary.treatment_cycles + canary.control_cycles
        };
        assert_eq!(
            runtime.candidates[runtime.index_of(id).unwrap()].lifecycle,
            RsiLifecycle::CanaryRunning
        );
        assert!(sampled > 0, "in-flight canary must have a credited arm");
        let path =
            std::env::temp_dir().join(format!("apollo-rsi-{}-canary.json", std::process::id()));
        let _ = fs::remove_file(&path);
        runtime.persist_atomic(&path).unwrap();
        let restored = RsiRuntime::load(&path).unwrap();
        let _ = fs::remove_file(&path);
        let candidate = &restored.candidates[restored.index_of(id).unwrap()];
        assert_eq!(candidate.lifecycle, RsiLifecycle::CanaryPending);
        assert_eq!(candidate.canary.treatment_cycles, 0);
        assert_eq!(candidate.canary.control_cycles, 0);
        assert_eq!(restored.active, GenerationId(0));
    }

    fn start_running(runtime: &mut RsiRuntime, start: u64) -> CandidateId {
        let id = runtime
            .ingest_proposal(foundry_proposal(start, -0.10), clock(start))
            .unwrap();
        runtime.materialize(id, clock(start + 1), None).unwrap();
        runtime
            .replay(id, &replay_episodes(start + 2), clock(start + 2))
            .unwrap();
        runtime.record_shadow(id, 7.2, clock(start + 3)).unwrap();
        runtime.start_canary(id, clock(start + 4)).unwrap();
        id
    }

    #[test]
    fn work_gates_observe_a_running_canary_without_admitting_under_protected() {
        let parked = rsi_work_gates(true, 0.17, false, false, false, 1, true);
        assert!(parked.observe);
        assert!(parked.keep_canary_live);
        assert!(!parked.admit);
        let quiescent = rsi_work_gates(true, 0.17, false, false, false, 0, true);
        assert!(!quiescent.observe);
        assert!(!quiescent.keep_canary_live);
        assert!(!quiescent.admit);
        let open = rsi_work_gates(true, 0.17, false, false, true, 4, false);
        assert!(open.observe);
        assert!(open.admit);
        assert!(!open.keep_canary_live);
        assert!(!parked.observation_interrupted(true));
        assert!(parked.observation_interrupted(false));
        assert!(quiescent.observation_interrupted(true));
        assert!(!open.observation_interrupted(true));
    }

    #[test]
    fn canary_hold_names_a_missing_window_without_opening_one() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 1);
        runtime.note_canary_hold("overhead-budget");
        assert_eq!(runtime.status().canary_hold, "overhead-budget");
        assert_eq!(runtime.status().canary_windows, 0);
        assert_eq!(runtime.active, GenerationId(0));
        let mut idle = CanaryTickSample::overlay(16.0, 0.0, 0.20);
        idle.optional_work_ran = false;
        runtime.canary_tick(id, idle, clock(6)).unwrap();
        assert_eq!(runtime.status().canary_hold, "overhead-budget");
        assert_eq!(runtime.status().canary_windows, 0);
        runtime
            .canary_tick(id, CanaryTickSample::overlay(16.0, 6.0, 0.20), clock(7))
            .unwrap();
        assert!(runtime.status().canary_hold.is_empty());
        assert_eq!(runtime.status().canary_windows, 0);
        assert_eq!(runtime.active, GenerationId(0));
    }

    #[test]
    fn idle_zero_work_samples_are_not_scored() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 1);
        let mut idle = CanaryTickSample::overlay(16.0, 0.0, 0.20);
        idle.optional_work_ran = false;
        for cycle in 6..12 {
            runtime.canary_tick(id, idle, clock(cycle)).unwrap();
        }
        let canary = &runtime.candidates[runtime.index_of(id).unwrap()].canary;
        assert_eq!(canary.treatment_cycles, 0);
        assert_eq!(canary.control_cycles, 0);
        assert_eq!(canary.windows.len(), 0);
        assert_eq!(runtime.active, GenerationId(0));
    }

    #[test]
    fn competing_actuation_is_not_scored() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 1);
        let mut competing = CanaryTickSample::overlay(16.0, 6.0, 0.20);
        competing.competing_actuation = true;
        for cycle in 6..12 {
            runtime.canary_tick(id, competing, clock(cycle)).unwrap();
        }
        let canary = &runtime.candidates[runtime.index_of(id).unwrap()].canary;
        assert_eq!(canary.treatment_cycles, 0);
        assert_eq!(canary.control_cycles, 0);
        assert_eq!(canary.windows.len(), 0);
        assert!(runtime.overlay_decision_event(12).is_none());
        assert_eq!(runtime.active, GenerationId(0));
    }

    #[test]
    fn a_second_window_in_the_same_stratum_is_not_replication() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 1);
        for cycle in 6..24 {
            let sample = if runtime.optional_budget_scale() < 0.999 {
                CanaryTickSample::overlay(16.0, 6.0, 0.20)
            } else {
                CanaryTickSample::overlay(24.0, 8.0, 0.20)
            };
            runtime.canary_tick(id, sample, clock(cycle)).unwrap();
        }
        let candidate = &runtime.candidates[runtime.index_of(id).unwrap()];
        assert!(candidate.canary.windows.len() < 2);
        assert_ne!(candidate.lifecycle, RsiLifecycle::EvidencePending);
        assert_eq!(runtime.active, GenerationId(0));
    }

    #[test]
    fn canary_never_closes_pair_across_pressure_strata() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 1);
        let low = CanaryTickSample::overlay(16.0, 6.0, 0.20);
        let high = CanaryTickSample::overlay(24.0, 8.0, 0.45);
        let index = runtime.index_of(id).unwrap();
        {
            let canary = &mut runtime.candidates[index].canary;
            canary.active_stratum = Some(low.window_stratum());
            canary.treatment_cycles = 1;
            canary.treatment_optional_cost = 6.0;
            canary.treatment_p95_ms = 16.0;
            canary.treatment_fluidity = 0.80;
            // The next sample would have completed the control arm if the
            // runtime incorrectly allowed an arm to cross strata.
            canary.last_arm_treatment = Some(false);
        }

        runtime.canary_tick(id, high, clock(6)).unwrap();
        let canary = &runtime.candidates[index].canary;
        assert!(canary.windows.is_empty());
        assert_eq!(canary.treatment_cycles, 0);
        assert_eq!(canary.control_cycles, 0);
    }

    #[test]
    fn canary_never_closes_pair_across_interaction_strata() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 1);
        let idle = CanaryTickSample::overlay(16.0, 6.0, 0.20);
        let mut interactive = CanaryTickSample::overlay(24.0, 8.0, 0.20);
        interactive.interaction_active = true;
        let index = runtime.index_of(id).unwrap();
        {
            let canary = &mut runtime.candidates[index].canary;
            canary.active_stratum = Some(idle.window_stratum());
            canary.treatment_cycles = 1;
            canary.treatment_optional_cost = 6.0;
            canary.treatment_p95_ms = 16.0;
            canary.treatment_fluidity = 0.80;
            canary.last_arm_treatment = Some(false);
        }

        runtime.canary_tick(id, interactive, clock(6)).unwrap();
        let canary = &runtime.candidates[index].canary;
        assert!(canary.windows.is_empty());
        assert_eq!(canary.treatment_cycles, 0);
        assert_eq!(canary.control_cycles, 0);
    }

    #[test]
    fn distinct_window_count_uses_matched_arm_strata() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 1);
        let mut reached_evidence = false;
        for cycle in 6..60 {
            let pressure = if cycle < 24 { 0.20 } else { 0.45 };
            let sample = if runtime.optional_budget_scale() < 0.999 {
                CanaryTickSample::overlay(16.0, 6.0, pressure)
            } else {
                CanaryTickSample::overlay(24.0, 8.0, pressure)
            };
            if runtime.canary_tick(id, sample, clock(cycle)).unwrap()
                == RsiLifecycle::EvidencePending
            {
                reached_evidence = true;
                break;
            }
        }
        assert!(
            reached_evidence,
            "two matched strata should satisfy the existing window minimum"
        );
        let windows = &runtime.candidates[runtime.index_of(id).unwrap()]
            .canary
            .windows;
        assert!(windows.len() >= MIN_CANARY_WINDOWS);
        assert_ne!(windows[0].stratum, windows[1].stratum);
        assert!(windows.iter().all(|window| {
            window.treatment_cycles >= MIN_CANARY_ARMS && window.control_cycles >= MIN_CANARY_ARMS
        }));
    }

    #[test]
    fn contradictory_windows_are_rejected() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 1);
        let mut pending = false;
        for cycle in 6..40 {
            let pressure = if cycle < 18 { 0.20 } else { 0.45 };
            let sample = if runtime.optional_budget_scale() < 0.999 {
                if pressure < 0.35 {
                    CanaryTickSample::overlay(16.0, 6.0, pressure)
                } else {
                    CanaryTickSample::overlay(40.0, 12.0, pressure)
                }
            } else if pressure < 0.35 {
                CanaryTickSample::overlay(24.0, 8.0, pressure)
            } else {
                CanaryTickSample::overlay(18.0, 6.0, pressure)
            };
            let lifecycle = runtime.canary_tick(id, sample, clock(cycle)).unwrap();
            if lifecycle == RsiLifecycle::EvidencePending {
                pending = true;
                assert_eq!(
                    runtime.attribute_and_survive(id, clock(cycle + 1)).unwrap(),
                    RsiLifecycle::Rejected
                );
                break;
            }
        }
        assert!(pending);
        assert_eq!(runtime.active, GenerationId(0));
        assert_eq!(runtime.status().last_rejection, "window-contradiction");
    }

    #[test]
    fn overlay_emits_a_ledger_event_without_authority() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 1);
        runtime
            .canary_tick(id, CanaryTickSample::overlay(20.0, 8.0, 0.20), clock(6))
            .unwrap();
        let event = runtime.overlay_decision_event(6);
        if let Some(event) = event {
            assert_eq!(event.proposal.action_key, "rsi:optional-cadence@delta");
            assert!(!event.attribution.grants_local_authority());
        }
        assert_eq!(runtime.active, GenerationId(0));
    }

    #[test]
    fn remembered_episodes_survive_restart() {
        let mut runtime = RsiRuntime::new();
        runtime.remember_episode(ReplayEpisode {
            cycle: 3,
            safe: true,
            user_latency_ms: 12.0,
            optional_cost_ms: 8.0,
            realized_value: -0.2,
            kind: ReplayKind::Normal,
        });
        let path =
            std::env::temp_dir().join(format!("apollo-rsi-{}-episodes.json", std::process::id()));
        let _ = fs::remove_file(&path);
        runtime.persist_atomic(&path).unwrap();
        let restored = RsiRuntime::load(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(restored.episodes.len(), 1);
        assert_eq!(restored.episodes[0].cycle, 3);
        assert_eq!(restored.last_unix_ms, 0);
        assert_eq!(restored.replay_cache_token(), runtime.replay_cache_token());
    }

    #[test]
    fn replay_cache_token_changes_when_a_sample_is_remembered_or_replaced() {
        let mut runtime = RsiRuntime::new();
        let authority = runtime.checkpoint_token();
        let empty = runtime.replay_cache_token();
        runtime.remember_episode(ReplayEpisode {
            cycle: 3,
            safe: true,
            user_latency_ms: 12.0,
            optional_cost_ms: 8.0,
            realized_value: -0.2,
            kind: ReplayKind::Normal,
        });
        assert_eq!(runtime.checkpoint_token(), authority);
        assert_ne!(runtime.replay_cache_token(), empty);
        for cycle in 4..132 {
            runtime.remember_episode(ReplayEpisode {
                cycle,
                safe: true,
                user_latency_ms: 12.0,
                optional_cost_ms: 8.0,
                realized_value: -0.2,
                kind: ReplayKind::Normal,
            });
        }
        assert_eq!(runtime.episodes.len(), 128);
        let full = runtime.replay_cache_token();
        runtime.remember_episode(ReplayEpisode {
            cycle: 132,
            safe: true,
            user_latency_ms: 18.0,
            optional_cost_ms: 9.0,
            realized_value: -0.1,
            kind: ReplayKind::Stutter,
        });
        assert_eq!(runtime.episodes.len(), 128);
        assert_eq!(runtime.checkpoint_token(), authority);
        assert_ne!(runtime.replay_cache_token(), full);
    }

    #[test]
    fn foundry_advisory_survives_restart_without_gaining_authority() {
        let mut runtime = RsiRuntime::new();
        let before = runtime.foundry().checkpoint_token();
        runtime.foundry_mut().observe(
            crate::engine::self_improvement_foundry::FoundryObservation {
                cycle: 4,
                capability_revision: 9,
                continuity_allows_optional_work: true,
                optional_cost_ms: 8.0,
                realized_value: -0.2,
                staleness: 0,
                min_optional_cost_ms: 4.0,
            },
        );
        assert_ne!(runtime.foundry().checkpoint_token(), before);
        assert!(!runtime.foundry().status().applied);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("self_improvement_foundry.json");
        runtime.persist_foundry_checkpoint(&path).unwrap();
        let mut restored = RsiRuntime::new();
        restored.restore_foundry_checkpoint(&path);
        assert_eq!(restored.foundry().status().candidates, 1);
        assert_eq!(restored.foundry().candidates()[0].capability_revision, 9);
        assert!(!restored.foundry().status().applied);
        assert_eq!(restored.active_generation(), GenerationId(0));
        std::fs::write(&path, b"corrupt").unwrap();
        let mut rejected = RsiRuntime::new();
        rejected.restore_foundry_checkpoint(&path);
        assert_eq!(rejected.foundry().status().candidates, 0);
        assert_eq!(rejected.active_generation(), GenerationId(0));
    }

    #[test]
    fn materialized_foundry_advisory_keeps_the_live_capability_revision() {
        let mut runtime = RsiRuntime::new();
        runtime.set_discovery_context(
            DreamScope {
                installation_id: 7,
                capability_revision: 9,
                hardware: crate::engine::telemetry_medallion::HardwareRegime {
                    p_core_count: 4,
                    e_core_count: 6,
                    ram_gib: 16,
                },
            },
            true,
        );
        let id = runtime
            .ingest_proposal(foundry_proposal(20, -0.10), clock(20))
            .unwrap();
        assert_eq!(
            runtime.materialize(id, clock(21), None).unwrap(),
            RsiLifecycle::Materializing
        );
        let advisory = runtime
            .foundry()
            .candidates()
            .iter()
            .find(|candidate| candidate.id == id.0)
            .expect("materialize must record the foundry advisory");
        assert_eq!(advisory.capability_revision, 9);
        assert_ne!(advisory.capability_revision, 21);

        let dir = tempfile::tempdir().unwrap();
        let rsi_path = dir.path().join("rsi.json");
        runtime.persist_atomic(&rsi_path).unwrap();
        let mut restored = RsiRuntime::load(&rsi_path).unwrap();
        restored.set_discovery_context(
            DreamScope {
                installation_id: 7,
                capability_revision: 9,
                hardware: crate::engine::telemetry_medallion::HardwareRegime {
                    p_core_count: 4,
                    e_core_count: 6,
                    ram_gib: 16,
                },
            },
            true,
        );
        restored.restore_foundry_checkpoint(&dir.path().join("missing-foundry.json"));
        let rebuilt = restored
            .foundry()
            .candidates()
            .iter()
            .find(|candidate| candidate.id == id.0)
            .expect("a missing foundry checkpoint must rebuild the advisory");
        assert_eq!(rebuilt.capability_revision, 9);
        assert!(!restored.foundry().status().applied);
        assert_eq!(restored.active_generation(), GenerationId(0));
    }

    fn stutter_episode(cycle: u64) -> ReplayEpisode {
        ReplayEpisode {
            cycle,
            safe: true,
            user_latency_ms: 55.0,
            optional_cost_ms: 8.0,
            realized_value: -0.2,
            kind: ReplayKind::Stutter,
        }
    }

    #[test]
    fn theseus_ceiling_refuses_meta_surfaces() {
        let mut runtime = RsiRuntime::new();
        let mut proposal = rust_optional_cadence_proposal(1, -0.10);
        proposal.surface = EvolvableSurface::Scoring;
        proposal.hypothesis = "rewrite the scorer from generated rust".to_string();
        assert_eq!(
            runtime.ingest_proposal(proposal, clock(1)).unwrap_err(),
            "autonomy-ceiling"
        );
        let mut operators = foundry_proposal(2, -0.10);
        operators.surface = EvolvableSurface::LearningOperators;
        operators.hypothesis = "mutate learning operators".to_string();
        assert!(runtime.ingest_proposal(operators, clock(2)).is_ok());
        assert_eq!(runtime.status().autonomy, "l5-meta");
        assert_eq!(runtime.status().autonomy_ceiling, "l5-meta");
        assert_eq!(RsiAutonomyLevel::L5Meta.as_short(), "l5");
    }

    #[test]
    fn theseus_l2_picks_exploration_on_stutter_majority() {
        assert_eq!(
            select_improvement_strategy(&[]),
            ImprovementFamily::OptionalCadence
        );
        let episodes: Vec<_> = (0..8).map(stutter_episode).collect();
        assert_eq!(
            select_improvement_strategy(&episodes),
            ImprovementFamily::ExplorationRate
        );
        let mut runtime = RsiRuntime::new();
        for episode in &episodes {
            runtime.remember_episode(*episode);
        }
        assert_eq!(
            runtime.select_strategy(),
            ImprovementFamily::ExplorationRate
        );
        let id = runtime
            .ingest_proposal(
                foundry_proposal_for(runtime.select_strategy(), 1, -0.10),
                clock(1),
            )
            .unwrap();
        let candidate = runtime
            .candidates
            .iter()
            .find(|candidate| candidate.proposal.candidate_id == id)
            .unwrap();
        assert_eq!(
            candidate.proposal.surface,
            EvolvableSurface::ExplorationRate
        );
        assert_eq!(runtime.status().autonomy, "l2-strategy");
        assert_eq!(runtime.status().hci_basis, "in-pipeline");
        assert!(runtime.status().experience_need.is_empty());
        let mut waiting = RsiRuntime::new();
        waiting
            .ingest_proposal(
                foundry_proposal_for(ImprovementFamily::ExplorationRate, 2, -0.10),
                clock(2),
            )
            .unwrap();
        assert_eq!(waiting.status().experience_need, "replay");
    }

    #[test]
    fn theseus_hci_tracks_closed_optional_headroom_after_l4() {
        let mut runtime = RsiRuntime::new();
        assert_eq!(runtime.status().hci, 0);
        assert_eq!(runtime.status().hci_basis, "open");
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        assert_eq!(runtime.status().autonomy, "l3-experience");
        consider_nominal(&mut runtime, id, hash, clock(40)).unwrap();
        let status = runtime.status();
        assert_eq!(status.autonomy, "l4-deployment");
        assert_eq!(status.hci, 20);
        assert_eq!(status.hci_basis, "generation");
        assert_eq!(status.strategy_family, "optional-cadence");
    }

    fn start_running_family(
        runtime: &mut RsiRuntime,
        start: u64,
        family: ImprovementFamily,
    ) -> CandidateId {
        let id = runtime
            .ingest_proposal(foundry_proposal_for(family, start, -0.10), clock(start))
            .unwrap();
        runtime.materialize(id, clock(start + 1), None).unwrap();
        runtime
            .replay(id, &replay_episodes(start + 2), clock(start + 2))
            .unwrap();
        runtime.record_shadow(id, 7.2, clock(start + 3)).unwrap();
        runtime.start_canary(id, clock(start + 4)).unwrap();
        id
    }

    #[test]
    fn overlay_family_follows_the_treatment_surface() {
        let mut runtime = RsiRuntime::new();
        assert_eq!(runtime.overlay_family(), ImprovementFamily::OptionalCadence);
        let id = start_running_family(&mut runtime, 1, ImprovementFamily::ExplorationRate);
        let mut saw_treatment = false;
        for cycle in 6..20 {
            runtime
                .canary_tick(id, CanaryTickSample::overlay(20.0, 8.0, 0.20), clock(cycle))
                .unwrap();
            if runtime.optional_budget_scale() < 0.999 {
                assert_eq!(runtime.overlay_family(), ImprovementFamily::ExplorationRate);
                saw_treatment = true;
                break;
            }
            assert_eq!(runtime.overlay_family(), ImprovementFamily::OptionalCadence);
        }
        assert!(saw_treatment, "canary must emit a treatment arm");
    }

    fn normal_episode(cycle: u64) -> ReplayEpisode {
        ReplayEpisode {
            cycle,
            safe: true,
            user_latency_ms: 12.0,
            optional_cost_ms: 8.0,
            realized_value: -0.2,
            kind: ReplayKind::Normal,
        }
    }

    fn thermal_episode(cycle: u64) -> ReplayEpisode {
        ReplayEpisode {
            cycle,
            safe: true,
            user_latency_ms: 12.0,
            optional_cost_ms: 8.0,
            realized_value: -0.2,
            kind: ReplayKind::Thermal,
        }
    }

    fn meta_experiment_proposal(cycle: u64) -> CandidateProposal {
        let mut proposal = foundry_proposal(cycle, -0.10);
        proposal.surface = EvolvableSurface::ExperimentStrategy;
        proposal.origin = ProposalOrigin::MetaLearn;
        proposal.generating_signal = GeneratingSignal::MetaEffectiveness;
        proposal.hypothesis =
            "rollback scar: require an extra canary window before the next overlay".to_string();
        proposal
    }

    fn drive_meta_to_promotable(runtime: &mut RsiRuntime, start: u64) -> (CandidateId, u64) {
        let id = runtime
            .ingest_proposal(meta_experiment_proposal(start), clock(start))
            .unwrap();
        assert_eq!(
            runtime.materialize(id, clock(start + 1), None).unwrap(),
            RsiLifecycle::Materializing
        );
        assert_eq!(
            runtime
                .replay(id, &replay_episodes(start + 2), clock(start + 2))
                .unwrap(),
            RsiLifecycle::Shadow
        );
        assert_eq!(
            runtime.record_shadow(id, 7.2, clock(start + 3)).unwrap(),
            RsiLifecycle::CanaryPending
        );
        assert_eq!(
            runtime.start_canary(id, clock(start + 4)).unwrap(),
            RsiLifecycle::CanaryRunning
        );
        let mut cycle = start + 5;
        let mut pending = false;
        for i in 0..48 {
            let pressure = if i < 18 { 0.20 } else { 0.45 };
            let lifecycle = runtime
                .canary_tick(
                    id,
                    CanaryTickSample::overlay(20.0, 8.0, pressure),
                    clock(cycle),
                )
                .unwrap();
            cycle += 1;
            if lifecycle == RsiLifecycle::EvidencePending {
                pending = true;
                break;
            }
        }
        assert!(
            pending,
            "L5 canary must complete two strata without job shrink"
        );
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::SurvivalPending
        );
        cycle += 1;
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::PromotionPending
        );
        let candidate = runtime
            .candidates
            .iter()
            .find(|candidate| candidate.proposal.candidate_id == id)
            .unwrap();
        let hash = candidate.artifact.as_ref().unwrap().artifact_hash;
        (id, hash)
    }

    #[test]
    fn theseus_l3_waits_for_stutter_before_exploration_replay() {
        let mut runtime = RsiRuntime::new();
        let id = runtime
            .ingest_proposal(
                foundry_proposal_for(ImprovementFamily::ExplorationRate, 1, -0.10),
                clock(1),
            )
            .unwrap();
        runtime.materialize(id, clock(2), None).unwrap();
        for cycle in 3..7 {
            runtime.remember_episode(normal_episode(cycle));
        }
        assert_eq!(
            runtime
                .replay(id, &runtime.episodes.clone(), clock(7))
                .unwrap(),
            RsiLifecycle::Materializing
        );
        assert_eq!(runtime.status().experience_need, "replay-stutter");
        runtime.remember_episode(stutter_episode(8));
        assert_eq!(
            runtime
                .replay(id, &runtime.episodes.clone(), clock(9))
                .unwrap(),
            RsiLifecycle::Shadow
        );
    }

    #[test]
    fn theseus_l2_picks_reasoning_on_thermal_majority() {
        let episodes: Vec<_> = (0..8).map(thermal_episode).collect();
        assert_eq!(
            select_improvement_strategy(&episodes),
            ImprovementFamily::ReasoningBudget
        );
    }

    #[test]
    fn theseus_l5_extra_window_applies_after_authority() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_meta_to_promotable(&mut runtime, 10);
        assert_eq!(runtime.status().autonomy, "l5-meta");
        consider_nominal(&mut runtime, id, hash, clock(50)).unwrap();
        assert_eq!(runtime.status().autonomy, "l5-meta");
        assert_eq!(runtime.status().hci, 50);
        assert_eq!(runtime.optional_budget_scale(), 1.0);
        assert_eq!(runtime.foundry_cost_floor_ms(), 4.0);
        let cadence = runtime
            .ingest_proposal(foundry_proposal(60, -0.10), clock(60))
            .unwrap();
        runtime.materialize(cadence, clock(61), None).unwrap();
        runtime
            .replay(cadence, &replay_episodes(62), clock(62))
            .unwrap();
        runtime.record_shadow(cadence, 7.2, clock(63)).unwrap();
        runtime.start_canary(cadence, clock(64)).unwrap();
        assert_eq!(runtime.status().experience_need, "distinct-stratum");
    }

    #[test]
    fn theseus_l4_withholds_overlay_when_environment_aborts() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        consider_nominal(&mut runtime, id, hash, clock(40)).unwrap();
        assert!(runtime.optional_budget_scale() < 1.0);
        runtime.note_environment(true, 0.20);
        assert_eq!(runtime.optional_budget_scale(), 1.0);
        runtime.note_environment(false, 0.20);
        assert!(runtime.optional_budget_scale() < 1.0);
        runtime.note_environment(false, 0.70);
        assert_eq!(runtime.optional_budget_scale(), 1.0);
    }

    #[test]
    fn theseus_l5_meta_proposal_follows_a_scar() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        consider_nominal(&mut runtime, id, hash, clock(40)).unwrap();
        runtime
            .rollback(RollbackReason::Thermal, clock(41))
            .unwrap();
        let proposal = runtime.meta_proposal(42).expect("scar opens L5");
        assert_eq!(proposal.surface, EvolvableSurface::ExperimentStrategy);
        assert!(proposal.rust_source.is_none());
    }

    fn scoring_proposal(cycle: u64) -> CandidateProposal {
        let mut proposal = foundry_proposal(cycle, -0.10);
        proposal.surface = EvolvableSurface::Scoring;
        proposal.origin = ProposalOrigin::MetaLearn;
        proposal.generating_signal = GeneratingSignal::CoreQuality;
        proposal.hypothesis =
            "rollback scar: raise scorer cost/uncertainty so false-positive actuation stays blocked"
                .to_string();
        proposal
    }

    fn drive_core_to_promotable(runtime: &mut RsiRuntime, start: u64) -> (CandidateId, u64) {
        let id = runtime
            .ingest_proposal(scoring_proposal(start), clock(start))
            .unwrap();
        assert_eq!(
            runtime.materialize(id, clock(start + 1), None).unwrap(),
            RsiLifecycle::Materializing
        );
        assert_eq!(
            runtime
                .replay(id, &replay_episodes(start + 2), clock(start + 2))
                .unwrap(),
            RsiLifecycle::Shadow
        );
        assert_eq!(
            runtime.record_shadow(id, 7.2, clock(start + 3)).unwrap(),
            RsiLifecycle::CanaryPending
        );
        assert_eq!(
            runtime.start_canary(id, clock(start + 4)).unwrap(),
            RsiLifecycle::CanaryRunning
        );
        let mut cycle = start + 5;
        let mut pending = false;
        for i in 0..48 {
            let pressure = if i < 18 { 0.20 } else { 0.45 };
            let lifecycle = runtime
                .canary_tick(
                    id,
                    CanaryTickSample::overlay(20.0, 8.0, pressure),
                    clock(cycle),
                )
                .unwrap();
            cycle += 1;
            if lifecycle == RsiLifecycle::EvidencePending {
                pending = true;
                break;
            }
        }
        assert!(pending, "core canary must complete two strata");
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::SurvivalPending
        );
        cycle += 1;
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::PromotionPending
        );
        let candidate = runtime
            .candidates
            .iter()
            .find(|candidate| candidate.proposal.candidate_id == id)
            .unwrap();
        let hash = candidate.artifact.as_ref().unwrap().artifact_hash;
        (id, hash)
    }

    #[test]
    fn status_exposes_completed_paired_canary_benchmark() {
        let mut runtime = RsiRuntime::new();
        let empty = runtime.status();
        assert_eq!(empty.canary_windows, 0);
        assert_eq!(empty.canary_treatment_cycles, 0);
        assert_eq!(empty.canary_control_cycles, 0);
        assert_eq!(empty.canary_treatment_p95_ms, 0.0);
        assert_eq!(empty.canary_control_p95_ms, 0.0);

        let _ = drive_core_to_promotable(&mut runtime, 10);
        let status = runtime.status();
        assert!(status.candidate_id > 0);
        assert!(status.canary_windows >= status.canary_windows_needed);
        assert!(status.canary_treatment_cycles > 0);
        assert!(status.canary_control_cycles > 0);
        assert!(status.canary_treatment_p95_ms > 0.0);
        assert!(status.canary_control_p95_ms > 0.0);
        assert!((0.0..=1.0).contains(&status.canary_treatment_fluidity));
        assert!((0.0..=1.0).contains(&status.canary_control_fluidity));
        assert!(!status.canary_treatment_thermal);
        assert!(!status.canary_control_thermal);
    }

    #[test]
    fn theseus_core_parameter_scoring_is_evolvable() {
        let mut runtime = RsiRuntime::new();
        let id = runtime
            .ingest_proposal(scoring_proposal(1), clock(1))
            .unwrap();
        assert_eq!(
            runtime.materialize(id, clock(2), None).unwrap(),
            RsiLifecycle::Materializing
        );
        assert_eq!(runtime.status().strategy_family, "scoring");
        assert!(!runtime.core_knobs().is_active());
    }

    #[test]
    fn theseus_core_knobs_apply_after_authority() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_core_to_promotable(&mut runtime, 10);
        consider_nominal(&mut runtime, id, hash, clock(50)).unwrap();
        let knobs = runtime.core_knobs();
        assert!(knobs.lambda_cost_add > 0.0);
        assert!(knobs.lambda_unc_add > 0.0);
        assert_eq!(knobs.tighten, 0.0);
        assert_eq!(runtime.optional_budget_scale(), 1.0);
        runtime.note_environment(true, 0.20);
        assert!(!runtime.core_knobs().is_active());
        runtime.note_environment(false, 0.20);
        assert!(runtime.core_knobs().is_active());
    }

    #[test]
    fn theseus_core_keeps_foundry_scale() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        consider_nominal(&mut runtime, id, hash, clock(40)).unwrap();
        assert!(runtime.optional_budget_scale() < 1.0);
        let (core_id, core_hash) = drive_core_to_promotable(&mut runtime, 80);
        consider_nominal(&mut runtime, core_id, core_hash, clock(1_400)).unwrap();
        assert!(runtime.optional_budget_scale() < 1.0);
        assert!(runtime.core_knobs().is_active());
        assert_eq!(runtime.status().strategy_family, "scoring");
    }

    #[test]
    fn theseus_core_proposal_follows_a_scar() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        consider_nominal(&mut runtime, id, hash, clock(40)).unwrap();
        runtime
            .rollback(RollbackReason::Thermal, clock(41))
            .unwrap();
        let proposal = runtime.core_proposal(42).expect("scar opens the nucleus");
        assert_eq!(proposal.surface, EvolvableSurface::Scoring);
        assert!(proposal.rust_source.is_none());
        assert!(proposal.core_target.is_none());
    }

    #[test]
    fn shortcut_queries_match_status_before_and_during_canary() {
        let mut runtime = RsiRuntime::new();
        for running in [false, true] {
            if running {
                let _ = start_running(&mut runtime, 10);
            }
            let status = runtime.status();
            let token = runtime.checkpoint_token();
            assert_eq!(token.2, status.rollbacks);
            assert_eq!(token.3, status.lifecycle);
            assert_eq!(token.4, status.last_rejection);
            assert_eq!(runtime.canary_running(), running);
        }
    }

    #[test]
    fn canary_running_reports_insufficient_windows_instead_of_an_empty_blocker() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 10);
        let _ = runtime.canary_tick(id, CanaryTickSample::overlay(16.0, 6.0, 0.20), clock(16));
        let status = runtime.status();
        assert_eq!(status.lifecycle, "canary-running");
        assert_eq!(status.evidence_grade, "promising");
        assert_eq!(status.promotion_blocker, "insufficient-canary-windows");
        assert!(status.canary_windows < status.canary_windows_needed);
        assert_eq!(runtime.active_generation(), GenerationId(0));
    }

    #[test]
    fn one_canary_window_cannot_reach_authority() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 10);
        let mut cycle = 16;
        for _ in 0..16 {
            let lifecycle = runtime
                .canary_tick(id, CanaryTickSample::overlay(16.0, 6.0, 0.20), clock(cycle))
                .unwrap();
            cycle += 1;
            if runtime.status().canary_windows >= 1 {
                assert_ne!(lifecycle, RsiLifecycle::EvidencePending);
                break;
            }
        }
        assert_eq!(runtime.status().canary_windows, 1);
        assert_eq!(
            runtime.status().promotion_blocker,
            "insufficient-canary-windows"
        );
        assert!(MutationAuthority::consider(
            &mut runtime,
            id,
            1,
            clock(cycle),
            PromotionGuards::nominal()
        )
        .is_err());
        assert_eq!(runtime.active_generation(), GenerationId(0));
    }

    #[test]
    fn p95_guard_refuses_a_promotable_candidate_and_keeps_g0() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        let mut guards = PromotionGuards::nominal();
        guards.p95_ms = PROMOTION_P95_MS;
        let err =
            MutationAuthority::consider(&mut runtime, id, hash, clock(40), guards).unwrap_err();
        assert_eq!(err, "p95-guard");
        assert_eq!(runtime.status().promotion_blocker, "p95-guard");
        assert_eq!(runtime.active_generation(), GenerationId(0));
    }

    #[test]
    fn v1_proxy_windows_cannot_promote_after_upgrade() {
        let mut r = RsiRuntime::new();
        let _ = drive_to_promotable(&mut r, 10);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rsi.json");
        r.persist_atomic(&path).unwrap();
        let mut data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        data["schema_version"] = 1.into();
        std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
        let restored = RsiRuntime::load(&path).unwrap();
        assert!(restored.promotable_pair().is_none());
        assert!(restored.episodes.is_empty());
        assert_eq!(restored.active_generation(), r.active_generation());
    }

    #[test]
    fn blocked_preflight_never_prepares_or_consumes_and_commit_rechecks() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        let mut blocked = PromotionGuards::nominal();
        blocked.promoted_evidence_available = false;
        let mut preparations = 0;
        for cycle in 40..540 {
            if runtime
                .preflight_promotion(id, hash, clock(cycle), blocked)
                .is_ok()
            {
                preparations += 1;
            }
        }
        assert_eq!(preparations, 0);
        assert!(runtime
            .preflight_promotion(id, hash, clock(540), PromotionGuards::nominal())
            .is_ok());
        assert_eq!(
            MutationAuthority::consider(&mut runtime, id, hash, clock(540), blocked),
            Err("promoted-evidence-missing")
        );
        assert_eq!(runtime.active_generation(), GenerationId(0));
    }

    #[test]
    fn promoted_evidence_guard_refuses_a_promotable_candidate_and_keeps_g0() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        let mut guards = PromotionGuards::nominal();
        guards.promoted_evidence_available = false;

        let err =
            MutationAuthority::consider(&mut runtime, id, hash, clock(40), guards).unwrap_err();

        assert_eq!(err, "promoted-evidence-missing");
        assert_eq!(
            runtime.status().promotion_blocker,
            "promoted-evidence-missing"
        );
        assert_eq!(runtime.active_generation(), GenerationId(0));
        assert_eq!(runtime.promoted_evidence_consumed_total(), 0);
    }

    #[test]
    fn ux_guard_refuses_a_promotable_candidate_and_keeps_g0() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 10);
        let mut guards = PromotionGuards::nominal();
        guards.ux_expansion_ready = false;
        let err =
            MutationAuthority::consider(&mut runtime, id, hash, clock(40), guards).unwrap_err();
        assert_eq!(err, "ux-guard");
        assert_eq!(runtime.status().promotion_blocker, "ux-guard");
        assert_eq!(runtime.active_generation(), GenerationId(0));
        assert!(runtime.status().canary_windows >= runtime.status().canary_windows_needed);
    }

    #[test]
    fn survival_health_regression_holds_before_promotable() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 10);
        let mut cycle = 16;
        let mut pending = false;
        for i in 0..48 {
            let pressure = if i < 18 { 0.20 } else { 0.45 };
            let sample = if runtime.optional_budget_scale() < 0.999 {
                let mut sample = CanaryTickSample::overlay(16.0, 6.0, pressure);
                sample.fluidity = 0.82;
                sample
            } else {
                CanaryTickSample::overlay(24.0, 8.0, pressure)
            };
            let lifecycle = runtime.canary_tick(id, sample, clock(cycle)).unwrap();
            cycle += 1;
            if lifecycle == RsiLifecycle::EvidencePending {
                pending = true;
                break;
            }
        }
        assert!(pending);
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::SurvivalPending
        );
        runtime.set_survival_health_ok(false);
        cycle += 1;
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::SurvivalPending
        );
        assert_eq!(runtime.status().promotion_blocker, "survival-not-ready");
        assert!(!runtime.status().survival_ok);
        assert_eq!(runtime.active_generation(), GenerationId(0));
        runtime.set_survival_health_ok(true);
        cycle += 1;
        assert_eq!(
            runtime.attribute_and_survive(id, clock(cycle)).unwrap(),
            RsiLifecycle::PromotionPending
        );
        assert!(
            runtime.status().last_rejection.is_empty(),
            "a cleared hold is not a refusal of the promotable candidate"
        );
        assert_eq!(runtime.status().promotion_blocker, "await-auth");
    }

    #[test]
    fn authority_refusal_is_the_blocker_even_when_it_is_not_a_guard() {
        let mut runtime = RsiRuntime::new();
        let (id, hash) = drive_to_promotable(&mut runtime, 80);
        let index = runtime.index_of(id).unwrap();
        runtime.candidates[index].attribution = None;
        let err = MutationAuthority::consider(
            &mut runtime,
            id,
            hash,
            clock(120),
            PromotionGuards::nominal(),
        )
        .unwrap_err();
        assert_eq!(err, "attribution-missing");
        assert_eq!(runtime.status().promotion_blocker, "attribution-missing");
        assert_eq!(runtime.status().last_rejection, "attribution-missing");
        assert_eq!(runtime.active_generation(), GenerationId(0));
    }

    #[test]
    fn non_finite_canary_samples_are_not_evidence() {
        let mut runtime = RsiRuntime::new();
        let id = start_running(&mut runtime, 10);
        let mut sample = CanaryTickSample::overlay(16.0, 6.0, 0.20);
        sample.p95_ms = f64::NAN;
        runtime.canary_tick(id, sample, clock(16)).unwrap();
        let canary = &runtime.candidates[runtime.index_of(id).unwrap()].canary;
        assert_eq!(canary.treatment_cycles + canary.control_cycles, 0);
        assert_eq!(canary.windows.len(), 0);
    }
}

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

use crate::engine::cognitive_contract::{ActionNomination, NominationSource, UnifiedIntent};
use crate::engine::cognitive_targeting::{rank_with_veto, WorldVeto};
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

/// Terminal result of projecting one selected Apply intent onto the CURRENT
/// host's actuation seams. Selection and recommendation are upstream; this
/// enum exists so an Apply can never disappear between those stages and
/// dispatch without an explicit reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MaterializationDisposition {
    Materialized,
    Duplicate,
    Equivalent,
    Stale,
    AlreadySatisfied,
    Cooldown,
    Unsupported,
    ResourceUnavailable,
    InvalidPrecondition,
    InsufficientEvidence,
    PolicyBlock,
    BudgetBlock,
    MaterializationError,
    Expired,
    Other,
}

impl MaterializationDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Materialized => "materialized",
            Self::Duplicate => "duplicate",
            Self::Equivalent => "equivalent",
            Self::Stale => "stale",
            Self::AlreadySatisfied => "already-satisfied",
            Self::Cooldown => "cooldown",
            Self::Unsupported => "unsupported",
            Self::ResourceUnavailable => "resource-unavailable",
            Self::InvalidPrecondition => "invalid-precondition",
            Self::InsufficientEvidence => "insufficient-evidence",
            Self::PolicyBlock => "policy-block",
            Self::BudgetBlock => "budget-block",
            Self::MaterializationError => "materialization-error",
            Self::Expired => "expired",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct MaterializationOutcome {
    pub proposal_id: crate::engine::cognitive_contract::ProposalId,
    pub intent: UnifiedIntent,
    pub disposition: MaterializationDisposition,
    /// Position of this Apply inside the plan. Not a success counter.
    pub decision_index: u32,
    /// Stable id for this projection: the plan revision mixed with the index.
    pub materialization_id: u64,
    pub input_revision: u64,
    pub observed_revision: u64,
    pub family: &'static str,
    pub terminal_reason: &'static str,
}

fn materialization_id(input_revision: u64, decision_index: u32) -> u64 {
    input_revision.wrapping_mul(0x9E37_79B1) ^ u64::from(decision_index).wrapping_add(1)
}

fn intent_family(intent: &UnifiedIntent) -> &'static str {
    match intent {
        UnifiedIntent::ProcessBoost(_) => "boost",
        UnifiedIntent::ProcessThrottle(_) => "throttle",
        UnifiedIntent::ProcessFreeze(_) => "freeze",
        UnifiedIntent::ProcessUnfreeze(_) => "unfreeze",
        UnifiedIntent::ThreadQos(_) => "thread-qos",
        UnifiedIntent::KernelTuning(_) => "kernel",
        UnifiedIntent::MemoryPolicy(_) => "memory",
        UnifiedIntent::Spotlight(_) => "spotlight",
        UnifiedIntent::Quarantine(_) => "quarantine",
        UnifiedIntent::Prewarm(_) => "prewarm",
        UnifiedIntent::IoPolicy(_) => "io",
        UnifiedIntent::NetworkPolicy(_) => "network",
        UnifiedIntent::EnergyPolicy(_) => "energy",
        UnifiedIntent::Coordinated(_) => "coordinated",
    }
}

#[derive(Debug, Default)]
pub struct UnifiedMaterializationReport {
    pub actions: Vec<RootAction>,
    pub outcomes: Vec<MaterializationOutcome>,
    pub action_proposals: Vec<crate::engine::cognitive_contract::ProposalId>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BridgeResolutionCounts {
    /// Selected Apply decisions presented to the current materialization bridge.
    pub attempted: usize,
    /// Decisions projected to a RootAction or an explicit side bridge.
    pub resolved: usize,
    /// Decisions with any non-materialized disposition.
    pub failed: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnifiedAdmissionCounts {
    pub input: usize,
    pub admitted: usize,
    pub blocked: usize,
    /// Inputs not found in either terminal slice. Kept visible instead of
    /// silently attributing a mechanically produced or transformed action.
    pub unattributed: usize,
    /// Blocked inputs whose reason is not in the admission taxonomy.
    /// They stay inside `blocked`; they are not promoted to admitted.
    pub blocked_unknown: usize,
    /// First unknown reason, so the remainder is diagnosable.
    pub unknown_reason: Option<&'static str>,
    /// Named split of `blocked`. `unknown` stays inside `blocked`.
    pub classes: AdmissionClassBreakdown,
}

/// One counter per admission denial class. The sum is `blocked`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdmissionClassBreakdown {
    pub cooldown: u64,
    pub survival: u64,
    pub safety: u64,
    pub budget: u64,
    pub authority: u64,
    pub conflict: u64,
    pub ownership: u64,
    pub interaction: u64,
    pub thermal: u64,
    pub pressure: u64,
    pub stale: u64,
    pub rate_limit: u64,
    pub concurrency: u64,
    pub policy: u64,
    pub continuity: u64,
    pub unknown: u64,
}

impl AdmissionClassBreakdown {
    pub fn total(self) -> u64 {
        self.cooldown
            .saturating_add(self.survival)
            .saturating_add(self.safety)
            .saturating_add(self.budget)
            .saturating_add(self.authority)
            .saturating_add(self.conflict)
            .saturating_add(self.ownership)
            .saturating_add(self.interaction)
            .saturating_add(self.thermal)
            .saturating_add(self.pressure)
            .saturating_add(self.stale)
            .saturating_add(self.rate_limit)
            .saturating_add(self.concurrency)
            .saturating_add(self.policy)
            .saturating_add(self.continuity)
            .saturating_add(self.unknown)
    }

    pub fn record(&mut self, class: AdmissionBlockClass) {
        let bucket = match class {
            AdmissionBlockClass::Cooldown => &mut self.cooldown,
            AdmissionBlockClass::Survival => &mut self.survival,
            AdmissionBlockClass::Safety => &mut self.safety,
            AdmissionBlockClass::Budget => &mut self.budget,
            AdmissionBlockClass::Authority => &mut self.authority,
            AdmissionBlockClass::Conflict => &mut self.conflict,
            AdmissionBlockClass::Ownership => &mut self.ownership,
            AdmissionBlockClass::Interaction => &mut self.interaction,
            AdmissionBlockClass::Thermal => &mut self.thermal,
            AdmissionBlockClass::Pressure => &mut self.pressure,
            AdmissionBlockClass::Stale => &mut self.stale,
            AdmissionBlockClass::RateLimit => &mut self.rate_limit,
            AdmissionBlockClass::Concurrency => &mut self.concurrency,
            AdmissionBlockClass::Policy => &mut self.policy,
            AdmissionBlockClass::Continuity => &mut self.continuity,
            AdmissionBlockClass::Unknown => &mut self.unknown,
        };
        *bucket = bucket.saturating_add(1);
    }

    pub fn saturating_add(mut self, other: Self) -> Self {
        self.cooldown = self.cooldown.saturating_add(other.cooldown);
        self.survival = self.survival.saturating_add(other.survival);
        self.safety = self.safety.saturating_add(other.safety);
        self.budget = self.budget.saturating_add(other.budget);
        self.authority = self.authority.saturating_add(other.authority);
        self.conflict = self.conflict.saturating_add(other.conflict);
        self.ownership = self.ownership.saturating_add(other.ownership);
        self.interaction = self.interaction.saturating_add(other.interaction);
        self.thermal = self.thermal.saturating_add(other.thermal);
        self.pressure = self.pressure.saturating_add(other.pressure);
        self.stale = self.stale.saturating_add(other.stale);
        self.rate_limit = self.rate_limit.saturating_add(other.rate_limit);
        self.concurrency = self.concurrency.saturating_add(other.concurrency);
        self.policy = self.policy.saturating_add(other.policy);
        self.continuity = self.continuity.saturating_add(other.continuity);
        self.unknown = self.unknown.saturating_add(other.unknown);
        self
    }
}

/// A materialized side bridge is an admission input even though it never
/// becomes a RootAction. At most one is dispatched per cycle. The rest, and
/// a materialized bridge with nothing to dispatch, are blocked here instead
/// of disappearing.
/// An admitted action that stops before the actuator. These are not execution
/// failures and they are not effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostAdmissionStop {
    NotQueued,
    Backpressure,
    IdentityLost,
    NotDispatched,
    QueueSuperseded,
}

/// Adaptive projection succeeded, but Saga authority is absent. The action
/// must not enter the real queue, and the withhold is a named resolution.
pub const SAGA_AUTHORITY_UNCONFIGURED: &str = "saga-authority-unconfigured";
/// Authority is configured, but the retained pre-effect inputs are missing.
pub const SAGA_PRE_EFFECT_UNAVAILABLE: &str = "saga-pre-effect-unavailable";
/// Authority is configured, and pre-effect publication was rejected.
pub const SAGA_PRE_EFFECT_REJECTED: &str = "saga-pre-effect-rejected";

/// Terminal of one materialized adaptive action at the Saga commit seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptiveCommitTerminal {
    Commit,
    Withhold(&'static str),
}

/// Decide whether a materialized adaptive action may enter the execution
/// queue. Dry-run may still simulate when authority is absent. A live daemon
/// without authority withholds. Publication failure is a withhold, not a
/// reconciliation mismatch.
pub fn adaptive_commit_terminal(
    authority_configured: bool,
    dry_run: bool,
    publication_available: bool,
    publication_accepted: bool,
) -> AdaptiveCommitTerminal {
    if !authority_configured {
        return if dry_run {
            AdaptiveCommitTerminal::Commit
        } else {
            AdaptiveCommitTerminal::Withhold(SAGA_AUTHORITY_UNCONFIGURED)
        };
    }
    if !publication_available {
        AdaptiveCommitTerminal::Withhold(SAGA_PRE_EFFECT_UNAVAILABLE)
    } else if publication_accepted {
        AdaptiveCommitTerminal::Commit
    } else {
        AdaptiveCommitTerminal::Withhold(SAGA_PRE_EFFECT_REJECTED)
    }
}

/// True when materialized adaptive actions cannot progress to an effect
/// because authority is absent. The named withhold is the exit from that
/// cycle; executing without authority is not.
pub fn authorization_cycle_unresolved(
    authority_configured: bool,
    materialized_root_actions: u64,
    committed_root_actions: u64,
    named_withholds: u64,
) -> bool {
    !authority_configured
        && materialized_root_actions > 0
        && committed_root_actions.saturating_add(named_withholds) != materialized_root_actions
}

/// Replace a successful projection stamp with the later authority withhold.
/// The materialization id stays the same so the proposal keeps one identity.
pub fn restamp_authority_withhold(
    context: &mut crate::engine::cognitive_contract::CognitiveDecisionContext,
    reason: &str,
) -> bool {
    let Some(materialization_id) = context.materialization_id() else {
        return false;
    };
    if context.materialization_reason() != "materialized" || reason.is_empty() {
        return false;
    }
    context.stamp_materialization(materialization_id, reason);
    context.materialization_reason() == reason
}

/// A floor-passing nomination that did not materialize already has its
/// terminal. `None` means the projection did materialize, so a missing queue
/// entry is a later stop. Any other reason stays a materialization terminal
/// and must not be rewritten as an admission or queue rejection.
pub fn materialization_terminal_detail(reason: &str) -> Option<&'static str> {
    match reason {
        "materialized" => None,
        "duplicate" => Some("duplicate"),
        "equivalent" => Some("equivalent"),
        "stale" => Some("stale"),
        "already-satisfied" => Some("already-satisfied"),
        "cooldown" => Some("cooldown"),
        "unsupported" => Some("unsupported"),
        "resource-unavailable" => Some("resource-unavailable"),
        "invalid-precondition" => Some("invalid-precondition"),
        "insufficient-evidence" => Some("insufficient-evidence"),
        "policy-block" => Some("policy-block"),
        "budget-block" => Some("budget-block"),
        "materialization-error" => Some("materialization-error"),
        "expired" => Some("expired"),
        "other" => Some("other"),
        SAGA_AUTHORITY_UNCONFIGURED => Some(SAGA_AUTHORITY_UNCONFIGURED),
        SAGA_PRE_EFFECT_UNAVAILABLE => Some(SAGA_PRE_EFFECT_UNAVAILABLE),
        SAGA_PRE_EFFECT_REJECTED => Some(SAGA_PRE_EFFECT_REJECTED),
        _ => Some("materialization-unstamped"),
    }
}

/// Queued action whose pid/start no longer matches the live process.
pub const IDENTITY_LOST_BEFORE_DISPATCH: &str =
    "queued unified action lost process identity before dispatch";

pub fn classify_post_admission_stop(reason: &str) -> Option<PostAdmissionStop> {
    match reason {
        "admitted unified action did not reach the action queue" => {
            Some(PostAdmissionStop::NotQueued)
        }
        "admitted unified action was dropped by action-queue backpressure" => {
            Some(PostAdmissionStop::Backpressure)
        }
        IDENTITY_LOST_BEFORE_DISPATCH => Some(PostAdmissionStop::IdentityLost),
        "admitted unified action did not reach dispatch" => Some(PostAdmissionStop::NotDispatched),
        "admitted unified action was superseded while already queued" => {
            Some(PostAdmissionStop::QueueSuperseded)
        }
        _ => None,
    }
}

pub fn account_side_bridge_admission(
    materialized_side: u64,
    dispatched_admitted: u64,
    dispatched_block: Option<AdmissionBlockClass>,
) -> (u64, AdmissionClassBreakdown) {
    if materialized_side == 0 {
        return (0, AdmissionClassBreakdown::default());
    }
    let mut blocked = AdmissionClassBreakdown::default();
    let admitted = match dispatched_block {
        Some(class) => {
            blocked.record(class);
            let extra = materialized_side.saturating_sub(1);
            for _ in 0..extra {
                blocked.record(AdmissionBlockClass::Concurrency);
            }
            0
        }
        None if dispatched_admitted == 0 => {
            for _ in 0..materialized_side {
                blocked.record(AdmissionBlockClass::Stale);
            }
            0
        }
        None => {
            let admitted = dispatched_admitted.min(materialized_side);
            let extra = materialized_side.saturating_sub(admitted);
            for _ in 0..extra {
                blocked.record(AdmissionBlockClass::Concurrency);
            }
            admitted
        }
    };
    (admitted, blocked)
}

/// Terminal class of one admission denial. `Unknown` keeps the raw reason
/// and never counts as an admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionBlockClass {
    Cooldown,
    Survival,
    Safety,
    Budget,
    Authority,
    Conflict,
    Ownership,
    Interaction,
    Thermal,
    Pressure,
    Stale,
    RateLimit,
    Concurrency,
    Policy,
    /// Continuity guardian or protected state refused the action. This is not
    /// a survival-simulation veto and not an apply-floor miss.
    Continuity,
    Unknown,
}

impl AdmissionBlockClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cooldown => "cooldown",
            Self::Survival => "survival",
            Self::Safety => "safety",
            Self::Budget => "budget",
            Self::Authority => "authority",
            Self::Conflict => "conflict",
            Self::Ownership => "ownership",
            Self::Interaction => "interaction",
            Self::Thermal => "thermal",
            Self::Pressure => "pressure",
            Self::Stale => "stale",
            Self::RateLimit => "rate-limit",
            Self::Concurrency => "concurrency",
            Self::Policy => "policy",
            Self::Continuity => "continuity",
            Self::Unknown => "unknown",
        }
    }
}

pub fn classify_admission_block(reason: &str) -> AdmissionBlockClass {
    if reason.contains("continuity") {
        return AdmissionBlockClass::Continuity;
    }
    if reason.contains("minute-cap") || reason.contains("rate-limit") {
        AdmissionBlockClass::RateLimit
    } else if reason.contains("per-cycle") || reason.contains("concurrency") {
        AdmissionBlockClass::Concurrency
    } else if reason.contains("budget") {
        AdmissionBlockClass::Budget
    } else if reason.contains("stale")
        || reason.contains("identity changed")
        || reason.contains("pending-missing")
    {
        AdmissionBlockClass::Stale
    } else if reason.contains("thermal") {
        AdmissionBlockClass::Thermal
    } else if reason.contains("pressure") || reason.contains("resource-interrupt") {
        AdmissionBlockClass::Pressure
    } else if reason.contains("survival") {
        AdmissionBlockClass::Survival
    } else if reason.contains("authority") || reason.contains("did not admit") {
        AdmissionBlockClass::Authority
    } else if reason.contains("ownership") {
        AdmissionBlockClass::Ownership
    } else if reason.contains("interaction") {
        AdmissionBlockClass::Interaction
    } else if reason.contains("conflict") {
        AdmissionBlockClass::Conflict
    } else if reason.contains("recently-applied")
        || reason.contains("cooldown")
        || reason.contains("duplicate-equivalent")
    {
        AdmissionBlockClass::Cooldown
    } else if reason.contains("policy")
        || reason.contains("unsupported-actuator")
        || reason.contains("insufficient-expected-gain")
        || reason.contains("materialization-incompatibility")
    {
        AdmissionBlockClass::Policy
    } else if reason.contains("safety") {
        AdmissionBlockClass::Safety
    } else {
        AdmissionBlockClass::Unknown
    }
}

/// One snapshot of the typed funnel. A true `reconciles` means every entered
/// nomination, Apply, materialization, admission, execution, and measurement
/// has a terminal in that same snapshot. Pending buckets are explicit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StageFunnelCounts {
    pub nominated: u64,
    pub recommendation: u64,
    pub apply: u64,
    pub rejected: u64,
    pub blocked_before_decision: u64,
    pub pending_decision: u64,
    pub materialized: u64,
    pub materialization_terminal_failure: u64,
    /// Apply decisions withheld by rollout before projection. They are a
    /// terminal of Apply, not a silent skip of materialization.
    pub withheld_before_materialization: u64,
    pub pending_materialization: u64,
    pub admitted: u64,
    pub admission_blocked: u64,
    pub pending_admission: u64,
    pub execution_started: u64,
    pub execution_success: u64,
    pub execution_failure: u64,
    pub execution_timeout: u64,
    pub execution_expired: u64,
    pub execution_revoked: u64,
    pub pending_execution: u64,
    pub measured: u64,
    pub positive: u64,
    pub negative: u64,
    pub neutral: u64,
    pub censored: u64,
    pub invalidated: u64,
}

impl StageFunnelCounts {
    pub fn reconciles(self) -> bool {
        let decisions = self
            .recommendation
            .saturating_add(self.apply)
            .saturating_add(self.rejected)
            .saturating_add(self.blocked_before_decision)
            .saturating_add(self.pending_decision);
        let projected = self
            .materialized
            .saturating_add(self.materialization_terminal_failure)
            .saturating_add(self.withheld_before_materialization)
            .saturating_add(self.pending_materialization);
        let admission = self
            .admitted
            .saturating_add(self.admission_blocked)
            .saturating_add(self.pending_admission);
        let execution = self
            .execution_started
            .saturating_add(self.execution_expired)
            .saturating_add(self.execution_revoked)
            .saturating_add(self.pending_execution);
        let started = self
            .execution_success
            .saturating_add(self.execution_failure)
            .saturating_add(self.execution_timeout);
        let effects = self
            .positive
            .saturating_add(self.negative)
            .saturating_add(self.neutral)
            .saturating_add(self.censored)
            .saturating_add(self.invalidated);
        self.nominated == decisions
            && self.apply == projected
            && self.materialized == admission
            && self.admitted == execution
            && self.execution_started == started
            && self.measured == effects
    }
}

impl UnifiedAdmissionCounts {
    pub fn conserves(self) -> bool {
        self.blocked_unknown <= self.blocked
            && self.unknown_reason.is_some() == (self.blocked_unknown > 0)
            && self.classes.total() == self.blocked as u64
            && self.classes.unknown == self.blocked_unknown as u64
            && self
                .admitted
                .saturating_add(self.blocked)
                .saturating_add(self.unattributed)
                == self.input
    }
}

/// Reconcile only the RootActions produced by Unified materialization. The
/// unmatched bucket is intentional: shared downstream vectors also contain
/// mechanical actions, and those must not inflate Unified admission.
pub fn account_unified_admission(
    materialized: &[RootAction],
    admitted: &[RootAction],
    blocked: &[(RootAction, &'static str)],
) -> UnifiedAdmissionCounts {
    let mut remaining: Vec<_> = materialized
        .iter()
        .filter_map(|action| {
            crate::engine::cognitive_contract::UnifiedIntent::from_root_action(action).ok()
        })
        .collect();
    let mut counts = UnifiedAdmissionCounts {
        input: materialized.len(),
        ..UnifiedAdmissionCounts::default()
    };

    let mut consume = |action: &RootAction| {
        let Ok(intent) = crate::engine::cognitive_contract::UnifiedIntent::from_root_action(action)
        else {
            return false;
        };
        let Some(index) = remaining
            .iter()
            .position(|candidate| candidate.same_materialized_actuator(&intent))
        else {
            return false;
        };
        remaining.swap_remove(index);
        true
    };

    counts.admitted = admitted.iter().filter(|action| consume(action)).count();
    for (action, reason) in blocked {
        if consume(action) {
            counts.blocked = counts.blocked.saturating_add(1);
            let class = classify_admission_block(reason);
            counts.classes.record(class);
            if class == AdmissionBlockClass::Unknown {
                counts.blocked_unknown = counts.blocked_unknown.saturating_add(1);
                if counts.unknown_reason.is_none() {
                    counts.unknown_reason = Some(*reason);
                }
            }
        }
    }
    counts.unattributed = counts
        .input
        .saturating_sub(counts.admitted + counts.blocked);
    counts
}

/// Reason stamped when a materialized Unified action is absent from both the
/// admitted list and the named block list. It is not an execution.
pub const ADMISSION_UNATTRIBUTED: &str = "admission-unattributed";

/// Materialized Unified actions that no admission list names. The caller
/// appends these pairs before accounting and stamping so the absence keeps
/// the exact reason instead of disappearing into an unattributed total.
pub fn close_unattributed_admission(
    materialized: &[RootAction],
    admitted: &[RootAction],
    blocked: &[(RootAction, &'static str)],
) -> Vec<(RootAction, &'static str)> {
    let mut remaining: Vec<&RootAction> = materialized.iter().collect();
    let mut consume = |action: &RootAction| {
        let Ok(intent) = crate::engine::cognitive_contract::UnifiedIntent::from_root_action(action)
        else {
            return;
        };
        let Some(index) = remaining.iter().position(|candidate| {
            crate::engine::cognitive_contract::UnifiedIntent::from_root_action(candidate)
                .is_ok_and(|candidate| candidate.same_materialized_actuator(&intent))
        }) else {
            return;
        };
        remaining.swap_remove(index);
    };
    for action in admitted {
        consume(action);
    }
    for (action, _) in blocked {
        consume(action);
    }
    remaining
        .into_iter()
        .cloned()
        .map(|action| (action, ADMISSION_UNATTRIBUTED))
        .collect()
}

impl BridgeResolutionCounts {
    pub fn conserves(self, selected_apply: usize) -> bool {
        self.attempted == selected_apply
            && self.resolved.saturating_add(self.failed) == self.attempted
    }
}

/// Published split of one materialization pass. `unclassified` is a
/// disposition the projector can emit that has no named counter yet. It
/// still counts as a terminal failure so the Apply equation holds, and it
/// must stay zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaterializationTerminalBreakdown {
    pub materialized: u64,
    pub duplicate: u64,
    pub stale: u64,
    pub invalid_precondition: u64,
    pub unsupported: u64,
    pub policy_block: u64,
    pub materialization_error: u64,
    pub expired: u64,
    pub other: u64,
    pub equivalent: u64,
    pub already_satisfied: u64,
    pub cooldown: u64,
    pub resource_unavailable: u64,
    pub insufficient_evidence: u64,
    pub budget_block: u64,
    /// A disposition this match does not name. The match is exhaustive, so
    /// this stays zero.
    pub unclassified: u64,
}

impl MaterializationTerminalBreakdown {
    pub fn terminal_failure(self) -> u64 {
        self.duplicate
            .saturating_add(self.stale)
            .saturating_add(self.invalid_precondition)
            .saturating_add(self.unsupported)
            .saturating_add(self.policy_block)
            .saturating_add(self.materialization_error)
            .saturating_add(self.expired)
            .saturating_add(self.other)
            .saturating_add(self.equivalent)
            .saturating_add(self.already_satisfied)
            .saturating_add(self.cooldown)
            .saturating_add(self.resource_unavailable)
            .saturating_add(self.insufficient_evidence)
            .saturating_add(self.budget_block)
            .saturating_add(self.unclassified)
    }

    pub fn accounts(self, selected_apply: u64) -> bool {
        self.materialized.saturating_add(self.terminal_failure()) == selected_apply
    }

    /// `PassedFloor = Materialized + MaterializationTerminals`.
    /// The two sides are the materialized counter and every other disposition.
    /// An unnamed disposition keeps the sum, but this check stays false until
    /// that disposition has its own counter.
    pub fn passed_floor_holds(self, passed_floor: u64) -> bool {
        self.unclassified == 0 && self.accounts(passed_floor)
    }
}

impl UnifiedMaterializationReport {
    /// Every selected Apply is either materialized or a named terminal
    /// failure. Every projector disposition has its own counter.
    /// `unclassified` stays zero.
    pub fn terminal_breakdown(&self) -> MaterializationTerminalBreakdown {
        let mut breakdown = MaterializationTerminalBreakdown::default();
        for outcome in &self.outcomes {
            let bucket = match outcome.disposition {
                MaterializationDisposition::Materialized => &mut breakdown.materialized,
                MaterializationDisposition::Duplicate => &mut breakdown.duplicate,
                MaterializationDisposition::Stale => &mut breakdown.stale,
                MaterializationDisposition::InvalidPrecondition => {
                    &mut breakdown.invalid_precondition
                }
                MaterializationDisposition::Unsupported => &mut breakdown.unsupported,
                MaterializationDisposition::PolicyBlock => &mut breakdown.policy_block,
                MaterializationDisposition::MaterializationError => {
                    &mut breakdown.materialization_error
                }
                MaterializationDisposition::Expired => &mut breakdown.expired,
                MaterializationDisposition::Other => &mut breakdown.other,
                MaterializationDisposition::Equivalent => &mut breakdown.equivalent,
                MaterializationDisposition::AlreadySatisfied => &mut breakdown.already_satisfied,
                MaterializationDisposition::Cooldown => &mut breakdown.cooldown,
                MaterializationDisposition::ResourceUnavailable => {
                    &mut breakdown.resource_unavailable
                }
                MaterializationDisposition::InsufficientEvidence => {
                    &mut breakdown.insufficient_evidence
                }
                MaterializationDisposition::BudgetBlock => &mut breakdown.budget_block,
            };
            *bucket = bucket.saturating_add(1);
        }
        breakdown
    }

    pub fn materialized_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.disposition == MaterializationDisposition::Materialized)
            .count()
    }

    /// Materialized decisions that entered the normal RootAction governance
    /// funnel. This is the compatible denominator for root-action admission.
    pub fn root_action_count(&self) -> usize {
        self.actions.len()
    }

    /// Materialized decisions served by an explicit daemon side bridge rather
    /// than the RootAction queue (currently Markov cache-only prewarm).
    pub fn side_bridge_count(&self) -> usize {
        self.materialized_count().saturating_sub(self.actions.len())
    }

    pub fn count(&self, disposition: MaterializationDisposition) -> usize {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.disposition == disposition)
            .count()
    }

    /// Resolution of the typed-to-actuator projection only. `resolved` means
    /// an action/side-bridge request was formed, not that the host action ran.
    pub fn bridge_resolution(&self) -> BridgeResolutionCounts {
        let resolved = self.materialized_count();
        BridgeResolutionCounts {
            attempted: self.outcomes.len(),
            resolved,
            failed: self.outcomes.len().saturating_sub(resolved),
        }
    }

    pub fn reconciles(&self, selected_apply: usize) -> bool {
        self.outcomes.len() == selected_apply
            && self.action_proposals.len() == self.actions.len()
            && self
                .action_proposals
                .iter()
                .enumerate()
                .all(|(index, proposal)| {
                    !self.action_proposals[..index].contains(proposal)
                        && self
                            .outcomes
                            .iter()
                            .filter(|outcome| {
                                outcome.proposal_id == *proposal
                                    && outcome.disposition
                                        == MaterializationDisposition::Materialized
                            })
                            .count()
                            == 1
                })
            && self.actions.len() <= self.materialized_count()
            && self.outcomes.iter().enumerate().all(|(index, outcome)| {
                u32::try_from(index).ok() == Some(outcome.decision_index)
                    && outcome.materialization_id
                        == materialization_id(outcome.input_revision, outcome.decision_index)
                    && outcome.terminal_reason == outcome.disposition.as_str()
            })
    }
}

fn materialization_identity_block(
    planned: crate::engine::cognitive_contract::CognitiveIdentity,
    current: crate::engine::cognitive_contract::CognitiveIdentity,
) -> Option<MaterializationDisposition> {
    if planned.is_current_for(current) {
        return None;
    }
    if !planned.materialization_preconditions_match(current) {
        return Some(MaterializationDisposition::InvalidPrecondition);
    }
    if planned.world.capability_revision != current.world.capability_revision {
        return Some(MaterializationDisposition::PolicyBlock);
    }
    Some(MaterializationDisposition::Stale)
}

fn process_target_ok(target: &crate::engine::cognitive_contract::CognitiveProcessTarget) -> bool {
    target.pid != 0 && !target.name.is_empty()
}

/// Independent reverse verification of a projected root or side-bridge action.
fn verifies_apply_projection(
    intent: &UnifiedIntent,
    source: NominationSource,
    action: Option<&RootAction>,
) -> bool {
    match action {
        Some(action) => intent.verifies_root_projection(action),
        None => {
            matches!(intent, UnifiedIntent::Prewarm(_))
                && source == NominationSource::Markov
                && intent.validate().is_ok()
        }
    }
}

fn project_apply(
    intent: &UnifiedIntent,
    source: NominationSource,
) -> (Option<RootAction>, MaterializationDisposition) {
    match intent {
        UnifiedIntent::ProcessBoost(process) if process_target_ok(&process.target) => (
            Some(RootAction::BoostProcess {
                pid: process.target.pid,
                name: process.target.name.clone(),
                reason: process.rationale.reason.clone(),
                decision_reason: process.rationale.decision_reason.clone(),
                start_sec: process.target.start_sec,
                start_usec: process.target.start_usec,
            }),
            MaterializationDisposition::Materialized,
        ),
        UnifiedIntent::ProcessThrottle(throttle) if process_target_ok(&throttle.process.target) => {
            let process = &throttle.process;
            (
                Some(RootAction::ThrottleProcess {
                    pid: process.target.pid,
                    name: process.target.name.clone(),
                    aggressive: throttle.aggressive,
                    reason: process.rationale.reason.clone(),
                    decision_reason: process.rationale.decision_reason.clone(),
                    start_sec: process.target.start_sec,
                    start_usec: process.target.start_usec,
                }),
                MaterializationDisposition::Materialized,
            )
        }
        UnifiedIntent::ProcessFreeze(process) if process_target_ok(&process.target) => (
            Some(RootAction::FreezeProcess {
                pid: process.target.pid,
                name: process.target.name.clone(),
                reason: process.rationale.reason.clone(),
                decision_reason: process.rationale.decision_reason.clone(),
                start_sec: process.target.start_sec,
                start_usec: process.target.start_usec,
            }),
            MaterializationDisposition::Materialized,
        ),
        UnifiedIntent::ThreadQos(qos)
            if process_target_ok(&qos.process.target) && !qos.tier.is_empty() =>
        {
            let process = &qos.process;
            (
                Some(RootAction::SetThreadQoS {
                    pid: process.target.pid,
                    name: process.target.name.clone(),
                    thread_id: qos.thread_id,
                    tier: qos.tier.clone(),
                    reason: process.rationale.reason.clone(),
                    decision_reason: process.rationale.decision_reason.clone(),
                    affinity_tag: qos.affinity_tag,
                    start_sec: process.target.start_sec,
                    start_usec: process.target.start_usec,
                }),
                MaterializationDisposition::Materialized,
            )
        }
        UnifiedIntent::ProcessUnfreeze(process) if process_target_ok(&process.target) => (
            Some(RootAction::UnfreezeProcess {
                pid: process.target.pid,
                name: process.target.name.clone(),
                reason: process.rationale.reason.clone(),
                decision_reason: process.rationale.decision_reason.clone(),
                start_sec: process.target.start_sec,
                start_usec: process.target.start_usec,
            }),
            MaterializationDisposition::Materialized,
        ),
        UnifiedIntent::KernelTuning(tuning)
            if !tuning.key.is_empty() && !tuning.value.is_empty() =>
        {
            (
                Some(RootAction::set_sysctl(
                    tuning.key.clone(),
                    tuning.value.clone(),
                    tuning.rationale.reason.clone(),
                    tuning.rationale.decision_reason.clone(),
                )),
                MaterializationDisposition::Materialized,
            )
        }
        UnifiedIntent::MemoryPolicy(policy)
            if policy.target.as_ref().is_some_and(process_target_ok) =>
        {
            let target = policy.target.as_ref().expect("target checked");
            (
                Some(RootAction::SetMemorystatus {
                    pid: target.pid,
                    priority: policy.priority,
                    reason: policy.rationale.reason.clone(),
                    decision_reason: policy.rationale.decision_reason.clone(),
                    start_sec: target.start_sec,
                    start_usec: target.start_usec,
                }),
                MaterializationDisposition::Materialized,
            )
        }
        UnifiedIntent::Spotlight(spotlight) => (
            Some(RootAction::ToggleSpotlight {
                enabled: spotlight.enabled,
                reason: spotlight.rationale.reason.clone(),
                decision_reason: spotlight.rationale.decision_reason.clone(),
            }),
            MaterializationDisposition::Materialized,
        ),
        UnifiedIntent::Quarantine(quarantine) if !quarantine.daemon.is_empty() => (
            Some(RootAction::QuarantineDaemon {
                daemon: quarantine.daemon.clone(),
                active: quarantine.active,
                reason: quarantine.rationale.reason.clone(),
                decision_reason: quarantine.rationale.decision_reason.clone(),
            }),
            MaterializationDisposition::Materialized,
        ),
        UnifiedIntent::ProcessBoost(_)
        | UnifiedIntent::ProcessThrottle(_)
        | UnifiedIntent::ProcessFreeze(_)
        | UnifiedIntent::ProcessUnfreeze(_)
        | UnifiedIntent::ThreadQos(_)
        | UnifiedIntent::KernelTuning(_)
        | UnifiedIntent::MemoryPolicy(_)
        | UnifiedIntent::Quarantine(_) => (None, MaterializationDisposition::InvalidPrecondition),
        UnifiedIntent::Prewarm(_) if source == NominationSource::Markov => {
            (None, MaterializationDisposition::Materialized)
        }
        _ => (None, MaterializationDisposition::Unsupported),
    }
}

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
        Self::materialize_unified_report(plan).actions
    }

    /// Same-cycle projection. The plan identity is still the host identity,
    /// and the projection has not missed its cycle.
    pub fn materialize_unified_report(plan: &UnifiedPlan) -> UnifiedMaterializationReport {
        Self::materialize_unified_report_at(plan, plan.identity, false)
    }

    /// Project every selected decision against the host identity at the moment
    /// of projection. A mismatch, an invalid target, a duplicate, or a missed
    /// cycle is a terminal disposition and does not emit a `RootAction`.
    pub fn materialize_unified_report_at(
        plan: &UnifiedPlan,
        current: crate::engine::cognitive_contract::CognitiveIdentity,
        expired: bool,
    ) -> UnifiedMaterializationReport {
        let mut actions = Vec::with_capacity(plan.decisions.len());
        let mut outcomes = Vec::with_capacity(plan.decisions.len());
        let mut materialized_keys = Vec::new();
        let mut action_proposals = Vec::new();
        let identity_block = materialization_identity_block(plan.identity, current);
        for (decision_index, decision) in plan.decisions.iter().enumerate() {
            let disposition =
                if decision.route != crate::engine::unified_cognitive_heads::DecisionRoute::Apply {
                    MaterializationDisposition::Other
                } else if expired {
                    MaterializationDisposition::Expired
                } else if let Some(disposition) = identity_block {
                    disposition
                } else if decision.proposal_id.identity != plan.identity {
                    MaterializationDisposition::InvalidPrecondition
                } else {
                    let (action, disposition) = project_apply(&decision.intent, decision.source);
                    if disposition != MaterializationDisposition::Materialized {
                        disposition
                    } else if !decision
                        .certificate()
                        .permits_projection(decision, plan.identity)
                        || !verifies_apply_projection(
                            &decision.intent,
                            decision.source,
                            action.as_ref(),
                        )
                    {
                        MaterializationDisposition::PolicyBlock
                    } else {
                        let key = format!("{:?}", decision.intent.semantic_key());
                        if materialized_keys.iter().any(|seen| seen == &key) {
                            MaterializationDisposition::Duplicate
                        } else {
                            materialized_keys.push(key);
                            if let Some(action) = action {
                                actions.push(action);
                                action_proposals.push(decision.proposal_id);
                            }
                            disposition
                        }
                    }
                };
            outcomes.push(MaterializationOutcome {
                proposal_id: decision.proposal_id,
                intent: decision.intent.clone(),
                family: intent_family(&decision.intent),
                terminal_reason: disposition.as_str(),
                decision_index: u32::try_from(decision_index).unwrap_or(u32::MAX),
                materialization_id: materialization_id(
                    plan.identity.world.revision,
                    u32::try_from(decision_index).unwrap_or(u32::MAX),
                ),
                input_revision: plan.identity.world.revision,
                observed_revision: current.world.revision,
                disposition,
            });
        }
        UnifiedMaterializationReport {
            actions,
            outcomes,
            action_proposals,
        }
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
        Self::decide_tick_with_veto(generation, z, teachers, perception, |_, _| false)
    }

    pub(crate) fn decide_tick_with_veto(
        generation: GenerationId,
        z: &SharedZ,
        teachers: &TeacherEvidence,
        perception: &AdaptivePerception,
        consult: impl FnMut(WorldVeto, &ProcessObservation) -> bool,
    ) -> CoreTick {
        let teacher_throttles = if perception.teacher_throttles.is_empty() {
            &teachers.nominated_throttles
        } else {
            &perception.teacher_throttles
        };
        let ranked = rank_with_veto(perception, teacher_throttles, consult).selection;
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
                    thread_id: t.thread_id,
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
                    thread_id,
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
                        thread_id: *thread_id,
                        tier: tier.clone(),
                        affinity_tag: *affinity_tag,
                        reason: reason.clone(),
                        decision_reason: decision_reason.clone(),
                        start_sec: *start_sec,
                        start_usec: *start_usec,
                    },
                    |a, b| a.pid == b.pid && a.name == b.name && a.thread_id == b.thread_id,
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
                    thread_id,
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
                                && t.thread_id == *thread_id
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
mod independent_projection_tests {
    use super::*;
    use crate::engine::audit_types::DecisionReason;

    #[test]
    fn substituted_root_and_missing_root_are_rejected() {
        let action = RootAction::ToggleSpotlight {
            enabled: true,
            reason: "authorized".into(),
            decision_reason: DecisionReason::PressureContext,
        };
        let intent = UnifiedIntent::from_root_action(&action).unwrap();
        let substituted = RootAction::ToggleSpotlight {
            enabled: false,
            reason: "authorized".into(),
            decision_reason: DecisionReason::PressureContext,
        };
        assert!(verifies_apply_projection(
            &intent,
            NominationSource::Markov,
            Some(&action)
        ));
        assert!(!verifies_apply_projection(
            &intent,
            NominationSource::Markov,
            Some(&substituted)
        ));
        assert!(!verifies_apply_projection(
            &intent,
            NominationSource::Markov,
            None
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audit_types::DecisionReason;

    #[test]
    fn post_admission_stops_name_the_four_pre_dispatch_reasons() {
        assert_eq!(
            classify_post_admission_stop("admitted unified action did not reach the action queue"),
            Some(PostAdmissionStop::NotQueued)
        );
        assert_eq!(
            classify_post_admission_stop(
                "admitted unified action was dropped by action-queue backpressure"
            ),
            Some(PostAdmissionStop::Backpressure)
        );
        assert_eq!(
            classify_post_admission_stop(
                "queued unified action lost process identity before dispatch"
            ),
            Some(PostAdmissionStop::IdentityLost)
        );
        assert_eq!(
            classify_post_admission_stop("admitted unified action did not reach dispatch"),
            Some(PostAdmissionStop::NotDispatched)
        );
        assert_eq!(
            classify_post_admission_stop(
                "admitted unified action was superseded while already queued"
            ),
            Some(PostAdmissionStop::QueueSuperseded)
        );
        assert_eq!(
            classify_post_admission_stop("safety:protected-process"),
            None
        );
    }

    #[test]
    fn a_materialization_terminal_is_not_a_missed_queue() {
        assert_eq!(materialization_terminal_detail("materialized"), None);
        for reason in [
            "duplicate",
            "equivalent",
            "stale",
            "already-satisfied",
            "cooldown",
            "unsupported",
            "resource-unavailable",
            "invalid-precondition",
            "insufficient-evidence",
            "policy-block",
            "budget-block",
            "materialization-error",
            "expired",
            "other",
            SAGA_AUTHORITY_UNCONFIGURED,
            SAGA_PRE_EFFECT_UNAVAILABLE,
            SAGA_PRE_EFFECT_REJECTED,
        ] {
            assert_eq!(materialization_terminal_detail(reason), Some(reason));
            assert_eq!(classify_post_admission_stop(reason), None);
        }
        assert_eq!(
            materialization_terminal_detail(""),
            Some("materialization-unstamped")
        );
        assert_eq!(
            materialization_terminal_detail("not-a-disposition"),
            Some("materialization-unstamped")
        );
        assert_eq!(
            classify_post_admission_stop("materialization-unstamped"),
            None
        );
        assert_eq!(
            adaptive_commit_terminal(false, false, false, false),
            AdaptiveCommitTerminal::Withhold(SAGA_AUTHORITY_UNCONFIGURED)
        );
        assert_eq!(
            adaptive_commit_terminal(false, true, false, false),
            AdaptiveCommitTerminal::Commit
        );
        assert_eq!(
            adaptive_commit_terminal(true, false, true, true),
            AdaptiveCommitTerminal::Commit
        );
        assert_eq!(
            adaptive_commit_terminal(true, false, false, false),
            AdaptiveCommitTerminal::Withhold(SAGA_PRE_EFFECT_UNAVAILABLE)
        );
        assert_eq!(
            adaptive_commit_terminal(true, false, true, false),
            AdaptiveCommitTerminal::Withhold(SAGA_PRE_EFFECT_REJECTED)
        );
        assert!(!authorization_cycle_unresolved(false, 3, 0, 3));
        assert!(authorization_cycle_unresolved(false, 3, 0, 0));
        assert!(!authorization_cycle_unresolved(true, 3, 3, 0));
    }

    #[test]
    fn deep_scan_refusals_keep_a_named_admission_class() {
        assert_eq!(
            classify_admission_block("materialization-incompatibility:deep-scan-downgrade"),
            AdmissionBlockClass::Policy
        );
        assert_eq!(
            classify_admission_block("duplicate-equivalent:deep-scan-hint-recent"),
            AdmissionBlockClass::Cooldown
        );
        assert_eq!(
            classify_admission_block("duplicate-equivalent:recently-applied"),
            AdmissionBlockClass::Cooldown
        );
        assert_eq!(
            classify_admission_block("insufficient-expected-gain:deep-scan-skip"),
            AdmissionBlockClass::Policy
        );
    }

    fn materialization_decision(
        identity: crate::engine::cognitive_contract::CognitiveIdentity,
        sequence: u32,
        intent: UnifiedIntent,
        source: crate::engine::cognitive_contract::NominationSource,
    ) -> crate::engine::unified_cognitive_heads::UnifiedDecision {
        let probability =
            crate::engine::cognitive_contract::BoundedProbability::try_new(0.90).unwrap();
        let (expected_cost, expected_risk) =
            crate::engine::unified_cognitive_heads::action_cost_and_risk(&intent);
        let uncertainty = 0.05;
        let conservative_utility_lcb =
            crate::engine::unified_cognitive_heads::conservative_utility_lcb(
                probability.get(),
                probability.get(),
                uncertainty,
                1.0,
                expected_cost,
                expected_risk,
            );
        crate::engine::unified_cognitive_heads::UnifiedDecision {
            proposal_id: crate::engine::cognitive_contract::ProposalId::new(identity, sequence),
            intent,
            source,
            expected: crate::engine::cognitive_contract::ExpectedOutcome {
                objective: crate::engine::telemetry_medallion::ActuatorObjective::Responsiveness,
                direction: crate::engine::cognitive_contract::OutcomeDirection::Improve,
                horizon_cycles: 5,
            },
            support: crate::engine::cognitive_contract::BoundedSupportSet::new(),
            probability,
            producer_probability: probability,
            confidence: probability,
            producer_confidence: probability,
            uncertainty: crate::engine::cognitive_contract::BoundedProbability::try_new(
                uncertainty,
            )
            .unwrap(),
            conservative_utility_lcb,
            prudence_kappa: 1.0,
            expected_cost,
            expected_risk,
            route: crate::engine::unified_cognitive_heads::DecisionRoute::Apply,
            withhold: None,
            floor_binding: None,
        }
    }

    fn mixed_materialization_plan() -> UnifiedPlan {
        let boost =
            UnifiedIntent::from_root_action(&boost_action()).expect("boost is a typed intent");
        let unsupported =
            UnifiedIntent::NetworkPolicy(crate::engine::cognitive_contract::NetworkPolicyIntent {
                policy: crate::engine::cognitive_contract::NetworkPolicyKind::BackgroundTransfer,
                ttl_cycles: 2,
            });
        let prewarm = UnifiedIntent::Prewarm(crate::engine::cognitive_contract::PrewarmIntent {
            application_class: "Editor".into(),
            target: None,
            ttl_cycles: 5,
        });
        let identity = crate::engine::cognitive_contract::CognitiveIdentity::try_new(
            crate::engine::world_state::WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..crate::engine::world_state::WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        crate::engine::unified_cognitive_heads::UnifiedPlan {
            identity,
            terminal_records: Vec::new(),
            terminal_overflow: None,
            decisions: vec![
                materialization_decision(
                    identity,
                    0,
                    boost,
                    crate::engine::cognitive_contract::NominationSource::NativeTargeting,
                ),
                materialization_decision(
                    identity,
                    1,
                    prewarm,
                    crate::engine::cognitive_contract::NominationSource::Markov,
                ),
                materialization_decision(
                    identity,
                    2,
                    unsupported,
                    crate::engine::cognitive_contract::NominationSource::NativeTargeting,
                ),
            ],
            recommendations: Vec::new(),
            abstentions: Vec::new(),
            support: crate::engine::cognitive_contract::BoundedSupportSet::new(),
            rejections: Vec::new(),
            outcome: crate::engine::unified_cognitive_heads::PlanOutcome::Decided,
            stale_targets: 0,
            decisive_vetoed: 0,
            nomination_capacity_dropped: 0,
            budget_withheld: 0,
            duplicates_dropped: 0,
            candidate_capacity_dropped: 0,
            abstentions_dropped: 0,
            floor_gap: crate::engine::unified_cognitive_heads::ApplyFloorGap::default(),
        }
    }

    #[test]
    fn every_selected_apply_gets_one_terminal_materialization_disposition() {
        let plan = mixed_materialization_plan();
        let report = CognitiveCore::materialize_unified_report(&plan);
        assert!(report.reconciles(3));
        assert_eq!(report.materialized_count(), 2);
        assert_eq!(report.root_action_count(), 1);
        assert_eq!(report.side_bridge_count(), 1);
        assert_eq!(
            report.actions.len(),
            1,
            "Prewarm uses the daemon side bridge"
        );
        assert_eq!(report.count(MaterializationDisposition::Unsupported), 1);
        assert_eq!(
            report.count(MaterializationDisposition::MaterializationError),
            0
        );
    }

    #[test]
    fn invalid_certificates_cannot_project_root_or_markov_bridge() {
        let run = |edit: fn(&mut crate::engine::unified_cognitive_heads::UnifiedDecision),
                   expected: MaterializationDisposition| {
            let mut plan = mixed_materialization_plan();
            plan.decisions.truncate(2);
            for decision in &mut plan.decisions {
                edit(decision);
            }
            let report = CognitiveCore::materialize_unified_report(&plan);
            assert!(report.reconciles(2));
            assert_eq!(report.count(expected), 2, "{report:?}");
            assert!(report.actions.is_empty());
            assert_eq!(report.side_bridge_count(), 0);
        };
        for score in [0.0, -0.01, f32::NAN, f32::INFINITY, 0.95] {
            let mut plan = mixed_materialization_plan();
            plan.decisions[0].conservative_utility_lcb = score;
            plan.decisions[1].conservative_utility_lcb = score;
            assert_eq!(
                CognitiveCore::materialize_unified_report(&plan)
                    .count(MaterializationDisposition::PolicyBlock),
                2
            );
        }
        run(
            |d| d.prudence_kappa = 0.0,
            MaterializationDisposition::PolicyBlock,
        );
        run(
            |d| d.expected_cost = 0.0,
            MaterializationDisposition::PolicyBlock,
        );
        run(
            |d| d.proposal_id.identity.world.session_revision += 1,
            MaterializationDisposition::InvalidPrecondition,
        );
    }

    #[test]
    fn exact_unfreeze_certificate_preserves_recovery_without_positive_utility() {
        use crate::engine::cognitive_contract::{BoundedProbability, NominationSource};
        use crate::engine::unified_cognitive_heads::conservative_utility_lcb;

        let mut plan = mixed_materialization_plan();
        let restore = RootAction::UnfreezeProcess {
            pid: 42,
            name: "Editor".into(),
            reason: "release owned freeze".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 10,
            start_usec: 1,
        };
        let mut decision = materialization_decision(
            plan.identity,
            0,
            UnifiedIntent::from_root_action(&restore).unwrap(),
            NominationSource::NativeTargeting,
        );
        decision.uncertainty = BoundedProbability::try_new(0.85).unwrap();
        decision.conservative_utility_lcb = conservative_utility_lcb(
            decision.probability.get(),
            decision.confidence.get(),
            decision.uncertainty.get(),
            decision.prudence_kappa,
            decision.expected_cost,
            decision.expected_risk,
        );
        assert!(decision.conservative_utility_lcb < 0.0);
        plan.decisions = vec![decision];
        assert!(matches!(
            CognitiveCore::materialize_unified_report(&plan)
                .actions
                .as_slice(),
            [RootAction::UnfreezeProcess { pid: 42, .. }]
        ));
    }

    #[test]
    fn memory_policy_keeps_its_decision_after_the_root_action_drops_the_name() {
        use crate::engine::cognitive_contract::{
            stamp_matching_admissions, CognitiveDecisionContext, CognitiveIdentity,
            CognitiveProcessTarget, IntentRationale, MemoryPolicyIntent,
        };
        use crate::engine::decision_ledger::{ActuatorDecisionOutcome, CycleDecisionEvents};
        use crate::engine::execute_actions::decision_event_for_root_action;

        let rationale = IntentRationale {
            reason: "pressure".into(),
            decision_reason: DecisionReason::PressureContext,
        };
        let named = UnifiedIntent::MemoryPolicy(MemoryPolicyIntent {
            target: Some(CognitiveProcessTarget {
                pid: 42,
                name: "Safari".into(),
                start_sec: 10,
                start_usec: 20,
            }),
            priority: 10,
            rationale: rationale.clone(),
        });
        let other_process = UnifiedIntent::MemoryPolicy(MemoryPolicyIntent {
            target: Some(CognitiveProcessTarget {
                pid: 42,
                name: "Mail".into(),
                start_sec: 10,
                start_usec: 20,
            }),
            priority: 10,
            rationale: rationale.clone(),
        });
        let identity = CognitiveIdentity::try_new(
            crate::engine::world_state::WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..crate::engine::world_state::WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let plan = crate::engine::unified_cognitive_heads::UnifiedPlan {
            identity,
            terminal_records: Vec::new(),
            terminal_overflow: None,
            decisions: vec![materialization_decision(
                identity,
                0,
                named.clone(),
                crate::engine::cognitive_contract::NominationSource::NativeTargeting,
            )],
            recommendations: Vec::new(),
            abstentions: Vec::new(),
            support: crate::engine::cognitive_contract::BoundedSupportSet::new(),
            rejections: Vec::new(),
            outcome: crate::engine::unified_cognitive_heads::PlanOutcome::Decided,
            stale_targets: 0,
            decisive_vetoed: 0,
            nomination_capacity_dropped: 0,
            budget_withheld: 0,
            duplicates_dropped: 0,
            candidate_capacity_dropped: 0,
            abstentions_dropped: 0,
            floor_gap: crate::engine::unified_cognitive_heads::ApplyFloorGap::default(),
        };
        let report = CognitiveCore::materialize_unified_report(&plan);
        assert_eq!(report.materialized_count(), 1);
        let action = report.actions[0].clone();
        let reconstructed = UnifiedIntent::from_root_action(&action).expect("memory policy");
        assert_ne!(named, reconstructed);
        assert!(named.same_materialized_actuator(&reconstructed));
        assert!(!named.same_materialized_actuator(&other_process));
        let admission = account_unified_admission(&[action.clone()], &[action.clone()], &[]);
        assert!(admission.conserves());
        assert_eq!(admission.admitted, 1);

        let mut context = CognitiveDecisionContext::try_new(
            identity,
            named,
            crate::engine::cognitive_contract::BoundedSupportSet::new(),
            plan.decisions[0].expected.clone(),
        )
        .expect("named memory decision");
        context.stamp_materialization(
            report.outcomes[0].materialization_id,
            report.outcomes[0].terminal_reason,
        );
        stamp_matching_admissions(std::slice::from_mut(&mut context), &[action.clone()], &[]);
        assert_eq!(context.admission_reason(), "admitted");
        assert!(context.admission_id().is_some());

        let mut events = CycleDecisionEvents::default();
        assert!(events.push(decision_event_for_root_action(
            &action,
            ActuatorDecisionOutcome::Applied,
            "memorystatus written".into(),
        )));
        assert_eq!(
            events.attach_cognitive_contexts(std::slice::from_ref(&context)),
            1
        );
        events.stamp_execution_lineage();
        let stored = events.as_slice()[0]
            .proposal
            .cognitive_context
            .as_ref()
            .expect("execution keeps the named decision");
        assert_eq!(stored.admission_id(), context.admission_id());
        assert_eq!(stored.execution_result(), "applied");
        assert!(stored.execution_id().is_some());
    }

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
                thread_id: 2,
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

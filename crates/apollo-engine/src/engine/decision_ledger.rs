use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde::de::{Error as DeError, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::engine::causal_saga_attribution::{self, RetainedAttributionCohort};
use crate::engine::cognitive_contract::{CognitiveDecisionContext, UnifiedIntent};
use crate::engine::credit_assignment::{attribute, AttributedOutcome};
use crate::engine::evidence::EvidenceId;
use crate::engine::exploration_scheduler::ExplorationMetadata;
use crate::engine::janelia_evaluation::JaneliaShadowEvaluation;
use crate::engine::janelia_proposal::JaneliaShadowProposal;
use crate::engine::survival_evolution::SafeActionClass;
use crate::engine::telemetry_medallion::{
    quarantine_experimental_tier, EvidenceProvenance, EvidenceTier, TelemetryContextSummary,
    WorldStateDelta,
};
use crate::engine::world_state::WorldIdentity;

pub const MAX_PENDING_DECISIONS: usize = 192;
const MAX_PENDING_EXECUTION: usize = 128;
pub const MAX_RECENT_DECISIONS: usize = 64;
pub const MAX_EPISODIC_DECISIONS: usize = 128;
pub const MAX_CANDIDATE_ALTERNATIVES: usize = 8;
pub const MAX_ADVISER_CONTRIBUTIONS: usize = 8;
/// One daemon cycle can contain the broker's bounded 512-action batch plus
/// bounded side-channel and coordination receipts.
pub const MAX_CYCLE_DECISION_EVENTS: usize = 640;
const MAX_RETAINED_DECISION_IDS: usize =
    MAX_PENDING_DECISIONS + MAX_RECENT_DECISIONS + MAX_EPISODIC_DECISIONS;
const MAX_LEARNING_PENDING: usize = MAX_RETAINED_DECISION_IDS;
const MAX_RESERVED_DECISION_IDS: usize =
    MAX_RETAINED_DECISION_IDS + MAX_LEARNING_PENDING + MAX_LEARNING_PENDING;

const MAX_PREDICTIONS: usize = 8;
const MAX_ACTION_KEY_CHARS: usize = 320;
const MAX_TARGET_CHARS: usize = 256;
const MAX_SOURCE_CHARS: usize = 48;
const MAX_REASON_CHARS: usize = 160;

fn bronze_evidence_tier() -> EvidenceTier {
    EvidenceTier::Bronze
}

/// Stable, local identity for one proposed Apollo decision.
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
#[serde(transparent)]
pub struct DecisionId(pub u64);

/// Numeric provenance attached to an otherwise-authorized decision. It lets
/// Survival Evolution later join an existing action to the incident and
/// strategy that supported it, without granting the action any new authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SurvivalSupportTag {
    pub installation_id: u64,
    pub daemon_epoch: u64,
    pub capability_revision: u64,
    pub session_revision: u64,
    pub generation: u64,
    pub strategy_id: u64,
    pub source_episode_id: u64,
    pub recurrence_episode_id: u64,
    #[serde(default = "default_survival_action_class")]
    pub action_class: SafeActionClass,
    pub advised_cycle: u64,
    pub valid_through_cycle: u64,
    pub context_match_q: u16,
    pub strategy_uncertainty_q: u16,
}

impl Default for SurvivalSupportTag {
    fn default() -> Self {
        Self {
            installation_id: 0,
            daemon_epoch: 0,
            capability_revision: 0,
            session_revision: 0,
            generation: 0,
            strategy_id: 0,
            source_episode_id: 0,
            recurrence_episode_id: 0,
            action_class: default_survival_action_class(),
            advised_cycle: 0,
            valid_through_cycle: 0,
            context_match_q: 0,
            strategy_uncertainty_q: 0,
        }
    }
}

impl SurvivalSupportTag {
    fn valid(&self) -> bool {
        self.installation_id > 0
            && self.daemon_epoch > 0
            && self.capability_revision > 0
            && self.session_revision > 0
            && self.generation > 0
            && self.strategy_id > 0
            && self.source_episode_id > 0
            && self.recurrence_episode_id > 0
            && self.advised_cycle > 0
            && self.valid_through_cycle >= self.advised_cycle
            && self.context_match_q <= 10_000
            && self.strategy_uncertainty_q <= 10_000
    }

    fn sanitized(self) -> Option<Self> {
        self.valid().then_some(self)
    }
}

fn default_survival_action_class() -> SafeActionClass {
    SafeActionClass::CancelOptionalCompute
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DecisionLifecycle {
    #[default]
    Proposed,
    Rejected,
    Vetoed,
    Blocked,
    Executing,
    Applied,
    Failed,
    NoOp,
    Reverted,
    Expired,
    Settled,
}

/// Empirical closure is deliberately separate from execution lifecycle.
/// `Applied` only says the actuator crossed the syscall boundary; this says
/// whether the post-action observation was actually closed or explicitly
/// censored. A horizon timeout alone never manufactures a no-effect sample.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EmpiricalClosure {
    #[default]
    Pending,
    Measured,
    Censored,
}

impl DecisionLifecycle {
    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Rejected
                | Self::Vetoed
                | Self::Blocked
                | Self::Applied
                | Self::Failed
                | Self::NoOp
                | Self::Reverted
                | Self::Expired
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct CandidateAlternative {
    #[serde(
        default,
        deserialize_with = "deserialize_action_key",
        serialize_with = "serialize_action_key"
    )]
    pub action_key: String,
    #[serde(
        default,
        deserialize_with = "deserialize_target",
        serialize_with = "serialize_target"
    )]
    pub target: String,
    pub expected_utility: f64,
    pub uncertainty: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct HierarchyCoordinates {
    pub level: u8,
    pub parent: Option<DecisionId>,
    pub cohort: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct PredictionRecord {
    #[serde(default, deserialize_with = "deserialize_source")]
    pub source: String,
    pub expected_utility: f64,
    pub uncertainty: f64,
    pub horizon_cycles: u64,
    /// Optional probability for a declared binary target. Missing or invalid
    /// probabilities never synthesize a Brier sample.
    pub positive_probability: Option<f64>,
    pub binary_target: Option<BinaryPredictionTarget>,
}

/// Pre-actuation host telemetry captured from the already sampled Mach CPU
/// feed. It is a *host* observation, never a measurement of the target app or
/// evidence that a subsequent syscall improved user-visible performance.
/// The paired-forecast candidate is recorded only when prospectively selected.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct NativeHostPrediction {
    pub daemon_epoch: u64,
    pub source_cycle: u64,
    pub capability_revision: u64,
    /// World workload revision/horizon identity, not a text app category.
    pub workload_id: u64,
    pub cpu_sample_age_ms: u64,
    pub observed_cpu_fraction: f64,
    pub max_core_cpu_fraction: Option<f64>,
    pub pegged_core_fraction: Option<f64>,
    pub selected_cpu_forecast_5s: Option<f64>,
    /// Kalman memory estimate is descriptive; it is not paired-gate-qualified.
    pub descriptive_pressure_5s: Option<f64>,
}

impl NativeHostPrediction {
    pub fn bounded(self) -> Option<Self> {
        if self.daemon_epoch == 0
            || self.source_cycle == 0
            || self.capability_revision == 0
            || self.cpu_sample_age_ms > 3_000
            || !(0.0..=1.0).contains(&self.observed_cpu_fraction)
            || ![
                self.max_core_cpu_fraction,
                self.pegged_core_fraction,
                self.selected_cpu_forecast_5s,
                self.descriptive_pressure_5s,
            ]
            .into_iter()
            .flatten()
            .all(|value| (0.0..=1.0).contains(&value))
        {
            return None;
        }
        Some(self)
    }
}

/// Native technical response of one exact process incarnation, sampled across
/// a future elapsed window. CPU is accumulated process time; RSS is resident
/// bytes. Neither measures user-visible latency nor proves a causal benefit.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NativeProcessResponse {
    pub daemon_epoch: u64,
    pub capability_revision: u64,
    pub workload_id: u64,
    pub source_cycle: u64,
    pub observed_cycle: u64,
    pub pid: u32,
    pub start_sec: u64,
    pub start_usec: u64,
    pub elapsed_ms: u32,
    pub cpu_time_delta_ns: u64,
    pub rss_before_bytes: u64,
    pub rss_after_bytes: u64,
}

impl NativeProcessResponse {
    pub fn bounded(self) -> Option<Self> {
        let max_cpu_ns = u64::from(self.elapsed_ms)
            .checked_mul(1_000_000)?
            .checked_mul(128)?;
        (self.daemon_epoch != 0
            && self.capability_revision != 0
            && self.workload_id != 0
            && self.source_cycle != 0
            && self.observed_cycle > self.source_cycle
            && self.pid != 0
            && self.start_sec != 0
            && (5_000..=10_000).contains(&self.elapsed_ms)
            && self.cpu_time_delta_ns <= max_cpu_ns
            && self.rss_before_bytes <= (1_u64 << 53)
            && self.rss_after_bytes <= (1_u64 << 53))
            .then_some(self)
    }

    fn matches_applied(&self, envelope: &DecisionEnvelope) -> bool {
        !envelope.empirical_conflict
            && self.source_cycle == envelope.proposed_cycle
            && envelope.lifecycle == DecisionLifecycle::Applied
            && envelope.action_key.starts_with("boost:")
            && envelope
                .target
                .rsplit_once(":pid:")
                .is_some_and(|(_, pid)| pid.parse::<u32>().ok() == Some(self.pid))
            && envelope.native_host_prediction.is_some_and(|host| {
                host.daemon_epoch == self.daemon_epoch
                    && host.capability_revision == self.capability_revision
                    && host.workload_id == self.workload_id
                    && host.source_cycle == self.source_cycle
            })
            && matches!(
                envelope.unified_intent.as_ref(),
                Some(crate::engine::cognitive_contract::UnifiedIntent::ProcessBoost(intent))
                    if intent.target.pid == self.pid
                        && intent.target.start_sec == self.start_sec
                        && intent.target.start_usec == self.start_usec
                        && intent.rationale.decision_reason
                            == crate::engine::audit_types::DecisionReason::CausalInference
            )
            && envelope.receipt.as_ref().is_some_and(|receipt| {
                receipt.disposition == ExecutionDisposition::Applied
                    && matches!(
                        receipt.attribution.as_ref(),
                        Some(ReceiptAttribution::Local { source }) if source == "actuation-broker"
                    )
            })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BinaryPredictionTarget {
    Effective,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct AdviserContribution {
    #[serde(default, deserialize_with = "deserialize_source")]
    pub adviser: String,
    pub support: f64,
    pub uncertainty: f64,
}

/// Lineage captured at ranking time when a promoted causal edge contributes to
/// a decision. This metadata cannot authorize execution; it only lets the
/// ledger prove which C7 evidence influenced a later C8 decision.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CausalDecisionInfluence {
    pub evidence_id: EvidenceId,
    pub model_revision: u64,
}

impl Default for CausalDecisionInfluence {
    fn default() -> Self {
        Self {
            evidence_id: EvidenceId(0),
            model_revision: 0,
        }
    }
}

impl CausalDecisionInfluence {
    pub fn valid(self) -> bool {
        self.evidence_id.0 != 0 && self.model_revision > 0
    }
}

/// Explicit provenance for an execution receipt. Imported or omitted
/// provenance is descriptive only and cannot create local learning authority.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReceiptAttribution {
    Local {
        source: String,
    },
    #[default]
    Imported,
}

impl ReceiptAttribution {
    pub fn local(source: impl Into<String>) -> Self {
        Self::Local {
            source: bounded_text(&source.into(), MAX_SOURCE_CHARS),
        }
    }

    pub fn grants_local_authority(&self) -> bool {
        matches!(self, Self::Local { source } if !source.is_empty())
    }

    fn bounded(self) -> Self {
        match self {
            Self::Local { source } => Self::local(source),
            Self::Imported => Self::Imported,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionDisposition {
    #[default]
    Applied,
    Blocked,
    Failed,
    NoOp,
    Reverted,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct ExecutionReceipt {
    pub receipt_id: u64,
    pub disposition: ExecutionDisposition,
    pub observed_cycle: u64,
    pub attribution: Option<ReceiptAttribution>,
    pub detail: String,
    pub reversion_reason: ReversionReason,
}

/// Provenance of an undo, not a judgment that the original effect was harmful.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReversionReason {
    TtlExpired,
    JustificationExpired,
    #[default]
    #[serde(other)]
    Unknown,
}

/// The span an outcome was measured over, in the cycles the producer opened
/// its window in. `closed_cycle` is when telemetry came back, not when the
/// syscall returned — those are different events and a receipt only knows the
/// second one.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct MeasurementWindow {
    pub opened_cycle: u64,
    pub closed_cycle: u64,
    /// The horizon the producer declared when it opened the window. Kept
    /// beside the closing cycle rather than inferred from it: a window that
    /// closed late is still a window with the horizon it was opened for.
    pub horizon_cycles: u64,
}

impl MeasurementWindow {
    /// A window has to have elapsed. One instant is what an execution path can
    /// offer, and it is not a window.
    fn elapsed(self) -> bool {
        self.closed_cycle > self.opened_cycle && self.horizon_cycles > 0
    }
}

/// What the machine did over the window, in the medallion's own units.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct ObservedMetrics {
    pub state_delta: WorldStateDelta,
    /// Raw utility change across the window. Deliberately not
    /// counterfactual-adjusted: subtracting a modelled baseline here would mix
    /// a measurement with a belief, and attribution is where the belief goes.
    pub utility_delta: f64,
    /// The weaker of the two contexts' admission quality. A measurement taken
    /// through poor telemetry is still a measurement; how much to trust it is
    /// a separate number rather than a reason to discard it.
    pub quality: f64,
}

/// What else moved inside the window, as telemetry saw it.
///
/// Not a verdict. Nothing here decides whether the action caused the effect;
/// it is the evidence a later attribution step needs in order to decide that,
/// recorded at the time it was still observable.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct ExternalContext {
    /// The machine was doing something else by the time the window closed, so
    /// the two ends are not comparable in the way a paired arm would be.
    pub workload_changed: bool,
    pub thermal_shift: f64,
    pub operation_failures_delta: u64,
}

impl ExternalContext {
    /// The only derivation of this type, so `measured` and `validate` cannot
    /// drift into disagreeing about what a restored record should have said.
    pub fn between(
        pre_state: &TelemetryContextSummary,
        post_state: &TelemetryContextSummary,
    ) -> Self {
        Self {
            workload_changed: pre_state.workload != post_state.workload,
            thermal_shift: post_state.thermal_score - pre_state.thermal_score,
            operation_failures_delta: post_state
                .operation_failures_total
                .saturating_sub(pre_state.operation_failures_total),
        }
    }

    pub(crate) fn roundtrip_equivalent(self, other: Self) -> bool {
        self.workload_changed == other.workload_changed
            && self.operation_failures_delta == other.operation_failures_delta
            && self.thermal_shift.is_finite()
            && other.thermal_shift.is_finite()
            && (self.thermal_shift - other.thermal_shift).abs()
                <= f64::EPSILON
                    * 16.0
                    * self
                        .thermal_shift
                        .abs()
                        .max(other.thermal_shift.abs())
                        .max(1.0)
    }
}

/// Both ends of one closed telemetry window: the only thing an
/// `ObservedOutcome` can be built from.
///
/// It borrows two admitted context summaries, which is exactly what an
/// execution path does not hold. `execute_actions` knows that a syscall
/// returned; it cannot produce a pair of measured machine states spanning a
/// horizon, so it cannot reach `ObservedOutcome::measured` however successful
/// its `Result` was.
///
/// Re-exported rather than defined here: the fields are sealed inside
/// `telemetry_medallion`, the only module that holds a pair of admitted
/// contexts. Defining it beside its consumer is what let the fields be public,
/// and public fields made the rule decorative.
pub use crate::engine::telemetry_medallion::TelemetryOutcomeSample;

/// What the machine did after an action, as opposed to what the action
/// reported doing.
///
/// `ExecutionReceipt` beside it on the envelope says the syscall returned.
/// That is a claim about Apollo, not about the machine: the disposition is
/// `Applied` whether the freeze relieved pressure, did nothing, or made things
/// worse. This is the other half — two admitted telemetry contexts and the
/// difference between them.
///
/// The fields are private and `measured` is the only constructor, because the
/// whole point is that an execution result may not populate them. There is
/// deliberately no `from_receipt` and no `from_result`: an `Ok` is not an
/// observation. `validate` runs again after deserialisation, because a file on
/// disk did not come through `measured`.
///
/// Nothing is sanitized into range on the way in. A non-finite delta becomes
/// no outcome rather than an outcome of zero — a measurement that was not
/// taken is not a measurement of nothing. For the same reason there is no
/// `Default`: a zeroed outcome is an effect claim nobody measured, and
/// `attach_observed_outcome` independently validates even deserialized or
/// external records, not just values produced by `measured`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct ObservedOutcome {
    /// The actuation this followed, in the medallion's action identity. Zero is
    /// not a valid one, so a measurement can always be traced to the action it
    /// came after.
    action_id: u64,
    decision_id: DecisionId,
    /// When the measurement closed, read off the closing context rather than a
    /// clock: the outcome is timestamped by the telemetry that produced it.
    timestamp_unix: i64,
    pre_state: TelemetryContextSummary,
    post_state: TelemetryContextSummary,
    observed_metrics: ObservedMetrics,
    external_context: ExternalContext,
    measurement_window: MeasurementWindow,
    /// Physical overlap known at the producer before rival outcomes close.
    #[serde(default)]
    intervention_overlap: bool,
    /// Copied from the pending window. C3–C7 decide whether this is an
    /// intervention they may believe; C2 only records how the window was
    /// sourced. A missing field deserialises as `LegacyUnknown`, never as
    /// `ObservedLocal` — that default would reintroduce the bypass this
    /// field exists to close.
    #[serde(default)]
    provenance: EvidenceProvenance,
    /// After `quarantine_experimental_tier`. Non-local provenance cannot sit
    /// above Bronze; `validate` refuses a restored record that claims otherwise.
    #[serde(default = "bronze_evidence_tier")]
    tier: EvidenceTier,
}

impl ObservedOutcome {
    pub(crate) fn with_intervention_overlap(mut self, overlap: bool) -> Self {
        self.intervention_overlap |= overlap;
        self
    }

    pub(crate) fn intervention_overlap(&self) -> bool {
        self.intervention_overlap
    }

    pub(crate) fn without_causal_authority(mut self) -> Self {
        if self.tier == EvidenceTier::Gold {
            self.tier = EvidenceTier::Silver;
        }
        self
    }

    /// Record what telemetry measured across one closed window.
    ///
    /// Takes a telemetry sample and returns `None` when that sample is not a
    /// measurement — no elapsed window, no later closing context, or a number
    /// that is not a number. It deliberately takes no `Result` and no receipt:
    /// the effect fields are derived here, from the two contexts, so a
    /// successful syscall cannot reach them.
    ///
    /// Taking no `Result` was not enough on its own. While the sample's fields
    /// were public, anything holding `Ok(())` could pair two
    /// `TelemetryContextSummary::default()` values with `utility_delta: 0.97`
    /// and `proposed_tier: Gold` and get a believed Gold outcome back — the
    /// effect was whatever the caller declared. The sample is sealed inside
    /// `telemetry_medallion` now, so that literal compiles nowhere else, in
    /// this crate or outside it:
    ///
    /// ```compile_fail,E0451
    /// use apollo_engine::engine::decision_ledger::{
    ///     DecisionId, MeasurementWindow, ObservedOutcome, TelemetryOutcomeSample,
    /// };
    /// use apollo_engine::engine::telemetry_medallion::{
    ///     EvidenceProvenance, EvidenceTier, TelemetryContextSummary,
    /// };
    ///
    /// let applied: Result<(), ()> = Ok(());
    /// assert!(applied.is_ok());
    /// let pre = TelemetryContextSummary { cycle: 10, timestamp_unix: 10, ..Default::default() };
    /// let post = TelemetryContextSummary { cycle: 13, timestamp_unix: 13, ..Default::default() };
    /// let _ = ObservedOutcome::measured(
    ///     7,
    ///     DecisionId(7),
    ///     TelemetryOutcomeSample {
    ///         pre_state: &pre,
    ///         post_state: &post,
    ///         window: MeasurementWindow { opened_cycle: 10, closed_cycle: 13, horizon_cycles: 3 },
    ///         utility_delta: 0.97,
    ///         quality: 1.0,
    ///         provenance: EvidenceProvenance::ObservedLocal,
    ///         proposed_tier: EvidenceTier::Gold,
    ///     },
    /// );
    /// ```
    pub fn measured(
        action_id: u64,
        decision_id: DecisionId,
        sample: TelemetryOutcomeSample<'_>,
    ) -> Option<Self> {
        let pre_state = sample.pre_state();
        let post_state = sample.post_state();
        let window = sample.window();
        let utility_delta = sample.utility_delta();
        let quality = sample.quality();
        let provenance = sample.provenance();
        let proposed_tier = sample.proposed_tier();
        let outcome = Self {
            action_id,
            decision_id,
            timestamp_unix: post_state.timestamp_unix,
            pre_state: pre_state.clone(),
            post_state: post_state.clone(),
            observed_metrics: ObservedMetrics {
                state_delta: WorldStateDelta::between(pre_state, post_state),
                utility_delta,
                quality,
            },
            external_context: ExternalContext::between(pre_state, post_state),
            measurement_window: window,
            intervention_overlap: false,
            provenance,
            tier: quarantine_experimental_tier(provenance, proposed_tier),
        };
        outcome.validate().ok().map(|()| outcome)
    }

    /// The same rule applied to an outcome that arrived from disk.
    ///
    /// ponytail: the error is a `&'static str` naming what was missing, as
    /// `ExperimentIntent::validate` does. Upgrade it when a caller needs to
    /// branch on which check failed; today they only refuse the outcome.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.action_id == 0 {
            return Err("an outcome belongs to an actuation with an identity");
        }
        if self.decision_id.0 == 0 {
            return Err("an outcome belongs to a decision with an identity");
        }
        if !self.measurement_window.elapsed() {
            return Err("an outcome needs a window that elapsed, not one instant");
        }
        if self.post_state.cycle <= self.pre_state.cycle {
            return Err("the closing context must be later than the opening one");
        }
        // The window is the one part of the sample the producer hands over
        // whole instead of deriving, so it is the one part that can describe a
        // span nobody measured. Cycles 500..900 over contexts at 10..13 is a
        // measurement of a different pair of instants.
        if self.measurement_window.opened_cycle != self.pre_state.cycle
            || self.measurement_window.closed_cycle != self.post_state.cycle
        {
            return Err("the measurement window must name the contexts it measured");
        }
        if self.timestamp_unix <= 0 {
            return Err("the closing context must carry the time it was admitted");
        }
        if self.timestamp_unix != self.post_state.timestamp_unix {
            return Err("the outcome timestamp must come from the closing context");
        }
        if !self.observed_metrics.state_delta.is_finite()
            || !self.observed_metrics.utility_delta.is_finite()
            || !(-1.0..=1.0).contains(&self.observed_metrics.utility_delta)
        {
            return Err("a measurement that is not a number is not a measurement");
        }
        if !(0.0..=1.0).contains(&self.observed_metrics.quality) {
            return Err("measurement quality must sit in [0, 1]");
        }
        if !self.external_context.thermal_shift.is_finite() {
            return Err("a context that is not a number explains nothing");
        }
        // The remaining three fields are computed by `measured` from the two
        // contexts and by nothing else. Deserialisation skips that arithmetic,
        // which is the one way a file on disk can carry a zeroed effect or an
        // erased confounder beside the telemetry that contradicts it. Recompute
        // rather than trust: the inputs are stored right here.
        if !self
            .observed_metrics
            .state_delta
            .roundtrip_equivalent(WorldStateDelta::between(&self.pre_state, &self.post_state))
        {
            return Err("a measured effect must be derived from the contexts it names");
        }
        if !self
            .external_context
            .roundtrip_equivalent(ExternalContext::between(&self.pre_state, &self.post_state))
        {
            return Err("external context must be derived from the contexts it names");
        }
        if self.provenance != EvidenceProvenance::ObservedLocal && self.tier != EvidenceTier::Bronze
        {
            return Err("non-local provenance cannot carry a tier above bronze");
        }
        Ok(())
    }

    pub fn action_id(&self) -> u64 {
        self.action_id
    }

    pub fn decision_id(&self) -> DecisionId {
        self.decision_id
    }

    pub fn timestamp_unix(&self) -> i64 {
        self.timestamp_unix
    }

    pub fn pre_state(&self) -> &TelemetryContextSummary {
        &self.pre_state
    }

    pub fn post_state(&self) -> &TelemetryContextSummary {
        &self.post_state
    }

    pub fn observed_metrics(&self) -> ObservedMetrics {
        self.observed_metrics
    }

    pub fn external_context(&self) -> ExternalContext {
        self.external_context
    }

    pub fn measurement_window(&self) -> MeasurementWindow {
        self.measurement_window
    }

    pub fn provenance(&self) -> EvidenceProvenance {
        self.provenance
    }

    pub fn tier(&self) -> EvidenceTier {
        self.tier
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct DecisionProposal {
    pub action_key: String,
    pub target: String,
    pub proposed_cycle: u64,
    pub expires_cycle: u64,
    pub alternatives: Vec<CandidateAlternative>,
    pub hierarchy: HierarchyCoordinates,
    pub predictions: Vec<PredictionRecord>,
    /// Descriptive pre-actuation host source; never creates execution authority.
    #[serde(default)]
    pub native_host_prediction: Option<NativeHostPrediction>,
    pub adviser_contributions: Vec<AdviserContribution>,
    #[serde(default)]
    pub causal_influence: Option<CausalDecisionInfluence>,
    pub exploration: Option<ExplorationMetadata>,
    /// Advisory provenance only. The ledger does not consult this metadata
    /// when determining lifecycle, actuator eligibility, or learning authority.
    #[serde(default)]
    pub survival_support: Option<SurvivalSupportTag>,
    /// Typed intent from the Unified Core. Old producers omit this and remain
    /// descriptive-only for unified action learning.
    #[serde(default)]
    pub unified_intent: Option<UnifiedIntent>,
    /// Exact proposal-time identity/support for Unified Core learning. This is
    /// separate from `unified_intent`: legacy/mechanical producers may expose a
    /// typed descriptive intent without receiving cognitive learning authority.
    #[serde(default)]
    pub cognitive_context: Option<CognitiveDecisionContext>,
    /// Typed per-arm issuer witness from the pre-execution MicroCanary
    /// assignment. Advisory to the Ledger; never grants action authority.
    #[serde(default)]
    pub canary_issuer: Option<crate::engine::pair_receipt_journal::CanaryArmIssue>,
    /// Exact Lab-issued pair arm identity, advisory only. Absent on all legacy
    /// and ordinary action/time-matched receipts.
    #[serde(default)]
    pub lab_issuer: Option<crate::engine::lab_pair_proof::LabArmIssue>,
    /// Confirmed ONLY by the local owner after an intentional holdout. A
    /// safety veto, protected action or Shadow observation is never control.
    #[serde(default)]
    pub lab_holdout_honoured: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct DecisionEnvelope {
    pub id: DecisionId,
    pub action_key: String,
    pub target: String,
    pub proposed_cycle: u64,
    pub expires_cycle: u64,
    pub alternatives: Vec<CandidateAlternative>,
    pub hierarchy: HierarchyCoordinates,
    pub predictions: Vec<PredictionRecord>,
    #[serde(default)]
    pub native_host_prediction: Option<NativeHostPrediction>,
    /// Per-app native CPU/RSS follow-through. Descriptive and optional.
    #[serde(default)]
    pub native_process_response: Option<NativeProcessResponse>,
    pub adviser_contributions: Vec<AdviserContribution>,
    #[serde(default)]
    pub causal_influence: Option<CausalDecisionInfluence>,
    pub exploration: Option<ExplorationMetadata>,
    #[serde(default)]
    pub survival_support: Option<SurvivalSupportTag>,
    #[serde(default)]
    pub unified_intent: Option<UnifiedIntent>,
    #[serde(default)]
    pub cognitive_context: Option<CognitiveDecisionContext>,
    #[serde(default)]
    pub canary_issuer: Option<crate::engine::pair_receipt_journal::CanaryArmIssue>,
    #[serde(default)]
    pub lab_issuer: Option<crate::engine::lab_pair_proof::LabArmIssue>,
    #[serde(default)]
    pub lab_holdout_honoured: bool,
    pub lifecycle: DecisionLifecycle,
    pub terminal_reason: String,
    /// Provenance for terminal outcomes that do not carry an execution
    /// receipt, including rejection, veto, and expiry.
    pub terminal_attribution: Option<ReceiptAttribution>,
    pub receipt: Option<ExecutionReceipt>,
    /// What the machine did after the receipt above said the syscall returned.
    /// Attached later than the receipt and by a different party: the window it
    /// covers closes cycles after the decision settled, and only telemetry can
    /// close it.
    #[serde(default)]
    pub observed_outcome: Option<ObservedOutcome>,
    /// Whether the measurement above can be believed as caused by this action.
    /// Frozen with its original cohort so restart cannot make attribution more
    /// confident just because a bounded rival has aged out. Restore retains it
    /// only when it still validates against `observed_outcome`.
    #[serde(default)]
    pub attributed_outcome: Option<AttributedOutcome>,
    #[serde(default)]
    pub empirical_closure: EmpiricalClosure,
    /// Durable fail-closed finality for inconsistent restored views of this
    /// DecisionId. Unlike an ordinary missing/expired observation, a
    /// contradictory owner can never be repaired by a later unsolicited
    /// measurement after restart.
    #[serde(default)]
    pub empirical_conflict: bool,
    /// Namespaced probe correlation from the originating event, when one was
    /// supplied. Survives settle so a later utility sample keyed by
    /// `ProbeCorrelation::ledger_correlation_id` can still find this envelope.
    #[serde(default)]
    pub ledger_correlation: Option<u64>,
    /// A typed asynchronous command is not an ordinary same-cycle correlated
    /// receipt. After expiry/restart, a late completion MUST NOT become a
    /// newly proposed Applied action merely because its lookup disappeared.
    #[serde(default)]
    pub asynchronous_launch: bool,
    /// Original Pending launch attribution, recorded before an asynchronous
    /// terminal event. Old checkpoints omitted it and cannot independently
    /// authenticate a later local completion.
    #[serde(default)]
    pub pending_attribution: Option<ReceiptAttribution>,
    /// What the Janelia shadow specialist predicted about this decision, when
    /// the decision was in its scope. Advisory only, and structurally so: the
    /// record carries [`JaneliaAuthority::Shadow`], the one authority level
    /// that exists. The ledger never consults it for lifecycle, actuator
    /// eligibility or learning authority — it is stored so J4 can later ask
    /// whether the prediction was right.
    #[serde(default)]
    pub janelia_shadow_proposal: Option<JaneliaShadowProposal>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct ResolvedDecisionEpisode {
    pub id: DecisionId,
    pub lifecycle: DecisionLifecycle,
    pub settled_cycle: u64,
    pub authority_eligible: bool,
    pub envelope: DecisionEnvelope,
}

impl ResolvedDecisionEpisode {
    /// A settled record is not execution evidence unless its immutable
    /// terminal lifecycle, envelope identity and original receipt agree.
    /// Importantly, Reverted is its own terminal, never an Applied receipt
    /// that an older checkpoint or competing consumer may reinterpret.
    /// This is a consistency check, NOT permission to actuate or causal proof.
    pub fn coherent_terminal_receipt(&self) -> bool {
        self.id.0 != 0
            && self.id == self.envelope.id
            && self.lifecycle == DecisionLifecycle::Settled
            && !self.envelope.empirical_conflict
            && self.envelope.receipt.as_ref().is_some_and(|receipt| {
                receipt.receipt_id > 0
                    && receipt.observed_cycle >= self.envelope.proposed_cycle
                    && receipt.observed_cycle <= self.settled_cycle
                    && matches!(
                        (self.envelope.lifecycle, receipt.disposition),
                        (DecisionLifecycle::Applied, ExecutionDisposition::Applied)
                            | (DecisionLifecycle::Reverted, ExecutionDisposition::Reverted)
                            | (DecisionLifecycle::Blocked, ExecutionDisposition::Blocked)
                            | (DecisionLifecycle::Failed, ExecutionDisposition::Failed)
                            | (DecisionLifecycle::NoOp, ExecutionDisposition::NoOp)
                    )
            })
    }

    /// True when this settled episode represents a real local intervention
    /// whose measured window may teach bounded state/performance learners.
    ///
    /// This is intentionally broader than `authority_eligible`: a local
    /// rollback/recovery is empirical intervention evidence, but it is not an
    /// Applied success and must never inherit Applied action authority.
    pub fn empirical_intervention_eligible(&self) -> bool {
        self.coherent_terminal_receipt() && confirmed_local_empirical_action(&self.envelope)
    }

    /// Canonical handoff from external empirical truth to the Unified model.
    /// The Ledger owns this join so teachers cannot reinterpret receipt and
    /// measurement state independently.
    pub fn to_unified_learning_episode(
        &self,
    ) -> Result<crate::engine::unified_cognitive_learning::LearningEpisode, &'static str> {
        let context = self
            .envelope
            .cognitive_context
            .clone()
            .ok_or("missing-cognitive-context")?;
        crate::engine::unified_cognitive_learning::LearningEpisode::from_resolved(
            context.identity,
            context.intent,
            context.support,
            self,
        )
    }
}

/// Terminal result emitted by an existing actuator owner. The event is a
/// transport record only; it grants no actuation authority.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ActuatorDecisionOutcome {
    #[default]
    Applied,
    Pending,
    Blocked,
    Failed,
    NoOp,
    Reverted,
    Rejected,
    Vetoed,
    Expired,
}

/// Cycle-local proposal and exact terminal outcome produced at an existing
/// actuator boundary. `DecisionLedger` assigns the stable `DecisionId` while
/// ingesting the single bounded batch owned by the daemon loop.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct ActuatorDecisionEvent {
    pub proposal: DecisionProposal,
    /// Bounded asynchronous command identity. A pending launch and its later
    /// completion carry the same correlation so the ledger reuses one
    /// `DecisionId` across control-loop cycles.
    pub correlation_id: Option<u64>,
    /// Witness supplied by the real asynchronous command owner on BOTH launch
    /// and completion. Never inferred from an arbitrary correlation number.
    #[serde(default)]
    pub asynchronous_command: bool,
    /// Cycle in which the terminal result became observable. This differs
    /// from `proposal.proposed_cycle` for asynchronous completions.
    pub observed_cycle: u64,
    pub outcome: ActuatorDecisionOutcome,
    pub attribution: ReceiptAttribution,
    pub detail: String,
    pub reversion_reason: ReversionReason,
}

impl ActuatorDecisionEvent {
    pub fn local(
        action_key: impl Into<String>,
        target: impl Into<String>,
        cycle: u64,
        outcome: ActuatorDecisionOutcome,
        source: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            proposal: DecisionProposal {
                action_key: bounded_text(&action_key.into(), MAX_ACTION_KEY_CHARS),
                target: bounded_text(&target.into(), MAX_TARGET_CHARS),
                proposed_cycle: cycle,
                ..DecisionProposal::default()
            },
            correlation_id: None,
            asynchronous_command: false,
            observed_cycle: cycle,
            outcome,
            attribution: ReceiptAttribution::local(source),
            detail: bounded_text(&detail.into(), MAX_REASON_CHARS),
            reversion_reason: ReversionReason::Unknown,
        }
    }

    pub fn imported(
        action_key: impl Into<String>,
        target: impl Into<String>,
        cycle: u64,
        outcome: ActuatorDecisionOutcome,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            proposal: DecisionProposal {
                action_key: bounded_text(&action_key.into(), MAX_ACTION_KEY_CHARS),
                target: bounded_text(&target.into(), MAX_TARGET_CHARS),
                proposed_cycle: cycle,
                ..DecisionProposal::default()
            },
            correlation_id: None,
            asynchronous_command: false,
            observed_cycle: cycle,
            outcome,
            attribution: ReceiptAttribution::Imported,
            detail: bounded_text(&detail.into(), MAX_REASON_CHARS),
            reversion_reason: ReversionReason::Unknown,
        }
    }

    pub fn with_expiry(mut self, expires_cycle: u64) -> Self {
        self.proposal.expires_cycle = expires_cycle;
        self
    }

    pub fn with_hierarchy(mut self, hierarchy: HierarchyCoordinates) -> Self {
        self.proposal.hierarchy = hierarchy;
        self
    }

    pub fn with_correlation(mut self, correlation_id: u64) -> Self {
        self.correlation_id = (correlation_id > 0).then_some(correlation_id);
        self
    }

    pub fn with_async_command(mut self) -> Self {
        self.asynchronous_command = true;
        self
    }

    pub fn with_prediction(mut self, prediction: PredictionRecord) -> Self {
        if self.proposal.predictions.len() < MAX_PREDICTIONS {
            self.proposal.predictions.push(prediction.bounded());
        }
        self
    }

    pub fn with_native_host_prediction(mut self, evidence: NativeHostPrediction) -> Self {
        self.proposal.native_host_prediction = evidence.bounded();
        self
    }

    pub fn with_exploration(mut self, metadata: ExplorationMetadata) -> Self {
        if metadata.valid() {
            self.correlation_id = Some(metadata.correlation.ledger_correlation_id());
            self.proposal.exploration = Some(metadata);
        }
        self
    }

    /// Carries a pre-issued arm identity alongside an existing real receipt.
    /// The independent issuer snapshot must still match it before evidence
    /// can be credited; injecting this field grants neither action nor Gold.
    pub fn with_canary_issuer(
        mut self,
        issued: Option<crate::engine::pair_receipt_journal::CanaryArmIssue>,
    ) -> Self {
        if let Some(issued) = issued.filter(|issued| issued.structurally_valid()) {
            if self.correlation_id == Some(issued.correlation.ledger_correlation_id())
                && self.proposal.proposed_cycle == issued.issued_cycle
            {
                self.proposal.canary_issuer = Some(issued);
            }
        }
        self
    }

    /// A subsequent QoS rollback is a distinct Ledger decision, not a second
    /// Applied arm and never a RootAction broker ACK. Only the original local
    /// owner can attach the exact preissued witness AND the Ledger-generated
    /// Applied parent ID; a same-PID/correlation or timestamp alone cannot.
    /// This metadata does not grant causal credit: Journal and MicroCanary
    /// independently check the parent and effect-level rollback receipt.
    pub fn with_canary_restoration(
        mut self,
        issue: Option<crate::engine::pair_receipt_journal::CanaryArmIssue>,
        parent: Option<DecisionId>,
    ) -> Self {
        if let (Some(issue), Some(parent)) = (issue, parent) {
            if issue.structurally_valid()
                && issue.treatment
                && issue.family
                    == crate::engine::telemetry_medallion::ActuatorFamily::InteractionQos
                && parent.0 != 0
                && self.correlation_id == Some(issue.correlation.ledger_correlation_id())
                && self.proposal.action_key == issue.action_key
                && self.proposal.proposed_cycle > issue.issued_cycle
                && self.proposal.proposed_cycle <= issue.expires_cycle
                && self.proposal.hierarchy.parent.is_none()
                && matches!(
                    self.outcome,
                    ActuatorDecisionOutcome::Reverted
                        | ActuatorDecisionOutcome::Failed
                        | ActuatorDecisionOutcome::NoOp
                )
                && matches!(&self.attribution,
                    ReceiptAttribution::Local { source } if source == "acceleration-lease")
                && self.detail.starts_with("micro-canary treatment: rollback ")
            {
                self.proposal.hierarchy.parent = Some(parent);
                self.proposal.canary_issuer = Some(issue);
            }
        }
        self
    }

    /// A later QoS rollback is a child of the original Lab Applied decision.
    /// The witness and parent id do not grant causal credit by themselves.
    pub fn with_lab_restoration(
        mut self,
        issue: Option<crate::engine::lab_pair_proof::LabArmIssue>,
        parent: Option<DecisionId>,
    ) -> Self {
        if let (Some(issue), Some(parent)) = (issue, parent) {
            if issue.valid()
                && issue.arm == crate::engine::microexperiment_lab::ArmKind::Treatment
                && issue.family
                    == crate::engine::telemetry_medallion::ActuatorFamily::InteractionQos
                && parent.0 != 0
                && self.correlation_id == Some(issue.correlation.ledger_correlation_id())
                && self.proposal.action_key == issue.action_key
                && self.proposal.proposed_cycle > issue.issued_cycle
                && self.proposal.proposed_cycle <= issue.expires_cycle
                && self.proposal.proposed_cycle
                    < issue.issued_cycle.saturating_add(issue.horizon_cycles)
                && self.proposal.hierarchy.parent.is_none()
                && matches!(
                    self.outcome,
                    ActuatorDecisionOutcome::Reverted
                        | ActuatorDecisionOutcome::Failed
                        | ActuatorDecisionOutcome::NoOp
                )
                && matches!(&self.attribution,
                    ReceiptAttribution::Local { source } if source == "acceleration-lease")
                && self.detail.starts_with("lab treatment: rollback ")
            {
                self.proposal.hierarchy.parent = Some(parent);
                self.proposal.lab_issuer = Some(issue);
            }
        }
        self
    }

    /// A future Lab actuator owner may attach this ONLY to the exact locally
    /// executed/withheld directive. Merely possessing the witness does not
    /// authorize any mutation or lift the daemon's Lab Gold safety gate.
    pub fn with_lab_issuer(
        mut self,
        issued: Option<crate::engine::lab_pair_proof::LabArmIssue>,
        holdout_honoured: bool,
    ) -> Self {
        if let Some(issued) = issued.filter(|issue| issue.valid()) {
            let correct_outcome = match issued.arm {
                crate::engine::microexperiment_lab::ArmKind::Control => {
                    holdout_honoured && self.outcome == ActuatorDecisionOutcome::Blocked
                }
                crate::engine::microexperiment_lab::ArmKind::Treatment => {
                    !holdout_honoured && self.outcome == ActuatorDecisionOutcome::Applied
                }
            };
            if correct_outcome
                && self.attribution.grants_local_authority()
                && self.correlation_id == Some(issued.correlation.ledger_correlation_id())
                && self.proposal.proposed_cycle == issued.issued_cycle
                && self.proposal.action_key == issued.action_key
            {
                self.proposal.lab_holdout_honoured = holdout_honoured;
                self.proposal.lab_issuer = Some(issued);
            }
        }
        self
    }

    /// Attach bounded advisory provenance to an action that this event already
    /// represents. Invalid tags are omitted at ledger admission.
    pub fn with_survival_support(mut self, support: SurvivalSupportTag) -> Self {
        self.proposal.survival_support = Some(support);
        self
    }

    pub fn with_unified_intent(mut self, intent: UnifiedIntent) -> Self {
        self.proposal.unified_intent = Some(intent);
        self
    }

    pub fn with_cognitive_context(mut self, context: CognitiveDecisionContext) -> Self {
        self.proposal.unified_intent = Some(context.intent.clone());
        self.proposal.cognitive_context = Some(context);
        self
    }

    pub fn with_causal_influence(mut self, evidence_id: EvidenceId, model_revision: u64) -> Self {
        let influence = CausalDecisionInfluence {
            evidence_id,
            model_revision,
        };
        if influence.valid() {
            self.proposal.causal_influence = Some(influence);
        }
        self
    }

    pub fn set_cycle(&mut self, cycle: u64) {
        self.proposal.proposed_cycle = cycle;
        self.observed_cycle = cycle;
    }
}

/// Bounded, cycle-local handoff from actuator owners to the daemon's single
/// ledger ingestion point. It contains no lock and performs no I/O.
#[derive(Debug, Clone)]
pub struct CycleDecisionEvents {
    events: Vec<ActuatorDecisionEvent>,
    dropped_total: u64,
}

impl Default for CycleDecisionEvents {
    fn default() -> Self {
        Self {
            events: Vec::with_capacity(32),
            dropped_total: 0,
        }
    }
}

/// A selected Apply that the rollout will not project.
///
/// The key prefix keeps it out of the broker's applied/failed counters. The
/// cognitive context keeps a proposal identity. There is no materialization
/// id, so this is not an execution and not an effect.
pub fn rollout_withheld_event(
    cycle: u64,
    sequence: u32,
    context: CognitiveDecisionContext,
) -> ActuatorDecisionEvent {
    ActuatorDecisionEvent::local(
        "decision_events:rollout-withheld",
        format!("proposal:{sequence}"),
        cycle,
        ActuatorDecisionOutcome::Blocked,
        "cognitive-rollout",
        "rollout-withheld",
    )
    .with_cognitive_context(context)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowWithholdAccounting {
    pub recorded: u64,
    pub unreceipted: u64,
}

/// One withheld receipt per Apply that still has a context and fits in the
/// cycle buffer. A missing context or a refused push is unreceipted: it must
/// not be reported as a withheld decision the ledger can join.
pub fn record_shadow_withholds(
    events: &mut CycleDecisionEvents,
    cycle: u64,
    decisions: impl IntoIterator<Item = Option<(u32, CognitiveDecisionContext)>>,
) -> ShadowWithholdAccounting {
    let mut recorded = 0_u64;
    let mut unreceipted = 0_u64;
    for decision in decisions {
        let Some((sequence, context)) = decision else {
            unreceipted = unreceipted.saturating_add(1);
            continue;
        };
        if events.push(rollout_withheld_event(cycle, sequence, context)) {
            recorded = recorded.saturating_add(1);
        } else {
            unreceipted = unreceipted.saturating_add(1);
        }
    }
    ShadowWithholdAccounting {
        recorded,
        unreceipted,
    }
}

// Execution stamps can change after queue admission. They do not create a
// different decision; a different world, target, or proposal does.
fn same_cognitive_decision(
    left: &CognitiveDecisionContext,
    right: &CognitiveDecisionContext,
) -> bool {
    if left.identity != right.identity || left.intent != right.intent {
        return false;
    }
    match (left.proposal_id(), right.proposal_id()) {
        (Some(left), Some(right)) => left == right,
        (None, None) => match (left.admission_id(), right.admission_id()) {
            (Some(left), Some(right)) => left == right,
            _ => left == right,
        },
        _ => false,
    }
}

impl CycleDecisionEvents {
    pub fn contains_cognitive_context(&self, context: &CognitiveDecisionContext) -> bool {
        self.events.iter().any(|event| {
            event
                .proposal
                .cognitive_context
                .as_ref()
                .is_some_and(|existing| same_cognitive_decision(existing, context))
        })
    }

    pub fn push(&mut self, event: ActuatorDecisionEvent) -> bool {
        if self.events.len() >= MAX_CYCLE_DECISION_EVENTS {
            self.dropped_total = self.dropped_total.saturating_add(1);
            return false;
        }
        self.events.push(event);
        true
    }

    pub fn extend(&mut self, events: impl IntoIterator<Item = ActuatorDecisionEvent>) {
        for event in events {
            self.push(event);
        }
    }

    pub fn extend_at_cycle(&mut self, events: &[ActuatorDecisionEvent], cycle: u64) {
        for event in events {
            let mut event = event.clone();
            event.set_cycle(cycle);
            self.push(event);
        }
    }

    /// Copy a producer's retained events while preserving its honest nested
    /// drop count. The outer buffer may add further drops of its own.
    pub fn events_mut(&mut self) -> &mut [ActuatorDecisionEvent] {
        &mut self.events
    }

    /// Stamp an execution id on contexts that already passed admission.
    /// Applied, failed, no-op, and reverted are actuator results. A block,
    /// veto, rejection, or expiry stays an admission terminal. The result is
    /// not an observed effect.
    pub fn stamp_execution_lineage(&mut self) {
        for event in &mut self.events {
            let result = match event.outcome {
                ActuatorDecisionOutcome::Applied => "applied",
                ActuatorDecisionOutcome::Failed => "failed",
                ActuatorDecisionOutcome::NoOp => "no-op",
                ActuatorDecisionOutcome::Reverted => "reverted",
                ActuatorDecisionOutcome::Pending
                | ActuatorDecisionOutcome::Blocked
                | ActuatorDecisionOutcome::Rejected
                | ActuatorDecisionOutcome::Vetoed
                | ActuatorDecisionOutcome::Expired => continue,
            };
            let Some(context) = event.proposal.cognitive_context.as_mut() else {
                continue;
            };
            let Some(admission_id) = context.admission_id() else {
                continue;
            };
            context.stamp_execution(
                crate::engine::cognitive_contract::execution_id_for(admission_id, result),
                result,
            );
        }
    }

    pub fn extend_buffer(&mut self, source: &CycleDecisionEvents) {
        self.dropped_total = self.dropped_total.saturating_add(source.dropped_total);
        self.extend(source.events.iter().cloned());
    }

    pub fn extend_buffer_at_cycle(&mut self, source: &CycleDecisionEvents, cycle: u64) {
        self.dropped_total = self.dropped_total.saturating_add(source.dropped_total);
        self.extend_at_cycle(source.as_slice(), cycle);
    }

    /// Attach C8 lineage to every event for the ranked action before ledger
    /// ingestion. This intentionally includes later Blocked/Vetoed outcomes so
    /// the ledger can prove that safety remained authoritative.
    pub fn attach_causal_influence(
        &mut self,
        action_key: &str,
        evidence_id: EvidenceId,
        model_revision: u64,
    ) -> usize {
        let influence = CausalDecisionInfluence {
            evidence_id,
            model_revision,
        };
        if !influence.valid() {
            return 0;
        }
        let mut attached = 0;
        for event in &mut self.events {
            if event.proposal.action_key == action_key {
                event.proposal.causal_influence = Some(influence);
                attached += 1;
            }
        }
        attached
    }

    /// Ensure overflow itself receives a DecisionId. When the buffer is full,
    /// one retained event is summarized as an additional drop so the summary
    /// always fits without allocating beyond the fixed cycle capacity.
    pub fn seal_overflow_summary(&mut self, cycle: u64) -> bool {
        if self.dropped_total == 0 {
            return false;
        }
        if self.events.len() >= MAX_CYCLE_DECISION_EVENTS {
            self.events.pop();
            self.dropped_total = self.dropped_total.saturating_add(1);
        }
        self.events.push(ActuatorDecisionEvent::local(
            "decision_events:overflow",
            "cycle-buffer",
            cycle,
            ActuatorDecisionOutcome::Failed,
            "decision-event-buffer",
            format!("dropped={}", self.dropped_total),
        ));
        true
    }

    pub fn as_slice(&self) -> &[ActuatorDecisionEvent] {
        &self.events
    }

    /// Mutate retained events in insertion order without changing the
    /// cycle's capacity or drop accounting.
    pub fn for_each_event_mut(&mut self, mut visit: impl FnMut(&mut ActuatorDecisionEvent)) {
        for event in &mut self.events {
            visit(event);
        }
    }

    /// Attach forecasts captured before execution to matching terminal
    /// receipts. Existing specialist forecasts win and every event remains
    /// bounded to the ledger's fixed prediction capacity.
    pub fn attach_predictions(
        &mut self,
        forecasts: &BTreeMap<String, Vec<PredictionRecord>>,
    ) -> usize {
        let mut attached = 0;
        for event in &mut self.events {
            if !event.proposal.predictions.is_empty() {
                continue;
            }
            let Some(predictions) = forecasts.get(&event.proposal.action_key) else {
                continue;
            };
            event.proposal.predictions.extend(
                predictions
                    .iter()
                    .take(MAX_PREDICTIONS)
                    .cloned()
                    .map(PredictionRecord::bounded),
            );
            attached += usize::from(!event.proposal.predictions.is_empty());
        }
        attached
    }

    /// Attach a single current host source to existing process-action events,
    /// regardless of whether the broker later applied or blocked the action.
    /// It is never entered into action-utility predictions or causal credit.
    pub fn attach_native_host_prediction(&mut self, host: NativeHostPrediction) -> usize {
        let Some(host) = host.bounded() else {
            return 0;
        };
        let mut attached = 0;
        for event in &mut self.events {
            if event.proposal.action_key.starts_with("boost:")
                || event.proposal.action_key.starts_with("thread_qos:")
            {
                event.proposal.native_host_prediction = Some(host);
                attached += 1;
            }
        }
        attached
    }

    /// Attach each admitted Unified decision context to at most one concrete
    /// terminal event. Matching uses the already-typed intent carried by the
    /// actuator event; strings never recreate cognitive identity.
    pub fn attach_cognitive_contexts(&mut self, contexts: &[CognitiveDecisionContext]) -> usize {
        let mut used: Vec<bool> = contexts
            .iter()
            .map(|context| self.contains_cognitive_context(context))
            .collect();
        let mut attached = 0;
        for event in &mut self.events {
            if event.proposal.cognitive_context.is_some() {
                continue;
            }
            let Some(intent) = event.proposal.unified_intent.as_ref() else {
                continue;
            };
            let Some((_, context)) = contexts.iter().enumerate().find(|(index, context)| {
                !used[*index] && context.intent.same_materialized_actuator(intent)
            }) else {
                continue;
            };
            event.proposal.cognitive_context = Some(context.clone());
            // Duplicate inputs must not grant the same proposal a second
            // receipt. Distinct proposals for the same actuator remain free.
            for (index, candidate) in contexts.iter().enumerate() {
                used[index] |= same_cognitive_decision(candidate, context);
            }
            attached += 1;
        }
        attached
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn dropped_total(&self) -> u64 {
        self.dropped_total
    }

    /// Carry bounded producer/channel loss into the loop-owned overflow
    /// accounting without manufacturing synthetic per-effect receipts.
    pub fn record_dropped(&mut self, count: u64) {
        self.dropped_total = self.dropped_total.saturating_add(count);
    }

    fn drain(&mut self) -> impl Iterator<Item = ActuatorDecisionEvent> + '_ {
        self.events.drain(..)
    }
}

/// Build one cohort-level receipt when multiple *locally* applied actuator
/// families settled inside the same bounded cycle batch. Imported RSI canary
/// overlays, async completions and child undo never constitute a second
/// native treatment or supply a same-cycle preaction baseline.
/// Deterministic bounded sets avoid pairwise action comparisons.
pub(crate) fn coordinated_member_signature(action_key: &str, physical_target: &str) -> String {
    // Both fields are length-prefixed: a separator inside a process name or
    // target must never alias a different collection of physical members.
    // The bundle remains bounded by MAX_TARGET_CHARS at its caller.
    format!(
        "{}:{}{}:{}",
        action_key.len(),
        action_key,
        physical_target.len(),
        physical_target,
    )
}

pub fn coordinated_action_event(
    events: &CycleDecisionEvents,
    cycle: u64,
) -> Option<ActuatorDecisionEvent> {
    let mut families = BTreeSet::new();
    let mut seen_keys = BTreeSet::new();
    let mut action_keys = BTreeSet::new();
    for event in events.as_slice() {
        if event.outcome != ActuatorDecisionOutcome::Applied
            || !event.attribution.grants_local_authority()
            || event.asynchronous_command
            || event.proposal.proposed_cycle != cycle
            || event.observed_cycle != cycle
            || event.proposal.hierarchy.parent.is_some()
        {
            continue;
        }
        let family = event
            .proposal
            .action_key
            .split_once(':')
            .map_or(event.proposal.action_key.as_str(), |(family, _)| family);
        if family == "coordinated" {
            continue;
        }
        // Distinct physical PIDs can have the same human-readable action key
        // (for example two Editor Boosts). Even though this summary now
        // carries a bounded physical target for every member, it does not
        // carry each original kernel birth or individual terminal receipt.
        // Collapsing a duplicate action key would still be ambiguous. The
        // individual local Applied receipts remain in DecisionLedger.
        if !seen_keys.insert(event.proposal.action_key.clone()) {
            return None;
        }
        action_keys.insert((
            event.proposal.action_key.clone(),
            event.proposal.target.clone(),
        ));
        families.insert(family.to_string());
    }
    if families.len() < 2 {
        return None;
    }
    let action_key = format!(
        "coordinated:{}",
        families.into_iter().collect::<Vec<_>>().join("+")
    );
    let mut target = String::new();
    for (key, physical_target) in action_keys {
        let member = coordinated_member_signature(&key, &physical_target);
        if target.len().saturating_add(member.len()) > MAX_TARGET_CHARS {
            // An incomplete list would present a multi-member physical
            // action as a different, smaller treatment in TelemetryMedallion.
            // Refuse only the unprovable composite, preserving every original
            // local Applied receipt and its independent XNU undo obligation.
            return None;
        }
        target.push_str(&member);
    }
    Some(
        ActuatorDecisionEvent::local(
            action_key,
            target,
            cycle,
            ActuatorDecisionOutcome::Applied,
            "coordinated-audit",
            "multiple actuator families applied in one cycle",
        )
        .with_hierarchy(HierarchyCoordinates {
            level: 1,
            cohort: cycle,
            ..HierarchyCoordinates::default()
        }),
    )
}

/// Bounded, per-owner ledger. It is intentionally not global: callers keep a
/// cycle-local instance or their existing owner lock, avoiding new hot-path
/// synchronization and kernel authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct LearningAckFinality {
    decision_id: DecisionId,
    observed_outcome: Option<ObservedOutcome>,
    empirical_closure: EmpiricalClosure,
}

#[derive(Debug, Clone, Serialize)]
pub struct DecisionLedger {
    /// Preparation diagnostics are session-only, never actuator or learning evidence.
    #[serde(skip)]
    optional_admission: Option<super::optional_admission::OptionalAdmissionReceipt>,
    next_id: u64,
    pending_correlations: HashMap<u64, DecisionId>,
    pending: HashMap<DecisionId, DecisionEnvelope>,
    pending_order: VecDeque<DecisionId>,
    recent: VecDeque<ResolvedDecisionEpisode>,
    episodic: VecDeque<ResolvedDecisionEpisode>,
    learning_pending: VecDeque<ResolvedDecisionEpisode>,
    learning_pending_lost_decisions: VecDeque<DecisionId>,
    /// Decisions whose learning handoff reached a terminal ACK. A corrected
    /// measurement of the same actuation may replace truth before this point;
    /// afterward the episode is immutable because downstream state has already
    /// consumed it. A later actuation, such as a rollback window, never replaces
    /// the first measurement.
    learning_acks: VecDeque<LearningAckFinality>,
    /// Exact compact cohort facts used when each frozen credit was assigned.
    /// A checkpoint cannot silently gain confidence when a rival ages out.
    #[serde(default)]
    attribution_cohorts: BTreeMap<DecisionId, RetainedAttributionCohort>,
    duplicate_receipts_total: u64,
    expired_total: u64,
    unattributed_applied_total: u64,
    observed_outcomes_unmatched_total: u64,
    learning_pending_dropped_total: u64,
    learning_abandoned_total: u64,
    post_learning_replacement_rejected_total: u64,
    /// A closed window from a different actuation arrived while the first
    /// measurement was still the learning truth. The first one stays.
    #[serde(default)]
    later_actuation_measurement_retained_total: u64,
    outcome_revision: u64,
    /// Admitted cognitive actions still sitting in the action queue. Restart
    /// expires them instead of executing a target whose identity is no longer
    /// current. Older ledgers omit the field.
    #[serde(default)]
    pending_execution: Vec<CognitiveDecisionContext>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename = "DecisionLedger")]
struct DecisionLedgerPersisted {
    next_id: u64,
    pending_correlations: HashMap<u64, DecisionId>,
    pending: HashMap<DecisionId, DecisionEnvelope>,
    pending_order: VecDeque<DecisionId>,
    recent: VecDeque<ResolvedDecisionEpisode>,
    episodic: VecDeque<ResolvedDecisionEpisode>,
    #[serde(default, deserialize_with = "deserialize_learning_pending")]
    learning_pending: VecDeque<ResolvedDecisionEpisode>,
    #[serde(default, deserialize_with = "deserialize_learning_loss_ids")]
    learning_pending_lost_decisions: VecDeque<DecisionId>,
    #[serde(default, deserialize_with = "deserialize_learning_acks")]
    learning_acks: VecDeque<LearningAckFinality>,
    #[serde(default)]
    attribution_cohorts: BTreeMap<DecisionId, RetainedAttributionCohort>,
    duplicate_receipts_total: u64,
    expired_total: u64,
    unattributed_applied_total: u64,
    observed_outcomes_unmatched_total: u64,
    learning_pending_dropped_total: u64,
    learning_abandoned_total: u64,
    post_learning_replacement_rejected_total: u64,
    #[serde(default)]
    later_actuation_measurement_retained_total: u64,
    outcome_revision: u64,
    #[serde(default)]
    pending_execution: Vec<CognitiveDecisionContext>,
}

fn deserialize_learning_pending<'de, D>(
    deserializer: D,
) -> Result<VecDeque<ResolvedDecisionEpisode>, D::Error>
where
    D: Deserializer<'de>,
{
    struct LearningPendingVisitor;

    impl<'de> Visitor<'de> for LearningPendingVisitor {
        type Value = VecDeque<ResolvedDecisionEpisode>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MAX_LEARNING_PENDING} pending learning episodes"
            )
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut episodes = VecDeque::with_capacity(
                MAX_LEARNING_PENDING.min(sequence.size_hint().unwrap_or(0)),
            );
            while let Some(episode) = sequence.next_element()? {
                if episodes.len() == MAX_LEARNING_PENDING {
                    return Err(A::Error::invalid_length(MAX_LEARNING_PENDING + 1, &self));
                }
                episodes.push_back(episode);
            }
            Ok(episodes)
        }
    }

    deserializer.deserialize_seq(LearningPendingVisitor)
}

fn deserialize_learning_loss_ids<'de, D>(deserializer: D) -> Result<VecDeque<DecisionId>, D::Error>
where
    D: Deserializer<'de>,
{
    struct LearningLossVisitor;

    impl<'de> Visitor<'de> for LearningLossVisitor {
        type Value = VecDeque<DecisionId>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MAX_LEARNING_PENDING} pending learning-loss decision ids"
            )
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut ids = VecDeque::with_capacity(
                MAX_LEARNING_PENDING.min(sequence.size_hint().unwrap_or(0)),
            );
            while let Some(id) = sequence.next_element()? {
                if ids.len() == MAX_LEARNING_PENDING {
                    return Err(A::Error::invalid_length(MAX_LEARNING_PENDING + 1, &self));
                }
                ids.push_back(id);
            }
            Ok(ids)
        }
    }

    deserializer.deserialize_seq(LearningLossVisitor)
}

fn deserialize_learning_acks<'de, D>(
    deserializer: D,
) -> Result<VecDeque<LearningAckFinality>, D::Error>
where
    D: Deserializer<'de>,
{
    struct LearningAckVisitor;

    impl<'de> Visitor<'de> for LearningAckVisitor {
        type Value = VecDeque<LearningAckFinality>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MAX_LEARNING_PENDING} acknowledged learning finality records"
            )
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut records = VecDeque::with_capacity(
                MAX_LEARNING_PENDING.min(sequence.size_hint().unwrap_or(0)),
            );
            while let Some(record) = sequence.next_element()? {
                if records.len() == MAX_LEARNING_PENDING {
                    return Err(A::Error::invalid_length(MAX_LEARNING_PENDING + 1, &self));
                }
                records.push_back(record);
            }
            Ok(records)
        }
    }

    deserializer.deserialize_seq(LearningAckVisitor)
}

impl Default for DecisionLedger {
    fn default() -> Self {
        Self {
            optional_admission: None,
            next_id: 0,
            pending_correlations: HashMap::with_capacity(MAX_PENDING_DECISIONS),
            pending: HashMap::with_capacity(MAX_PENDING_DECISIONS),
            pending_order: VecDeque::with_capacity(MAX_PENDING_DECISIONS),
            recent: VecDeque::with_capacity(MAX_RECENT_DECISIONS),
            episodic: VecDeque::with_capacity(MAX_EPISODIC_DECISIONS),
            learning_pending: VecDeque::with_capacity(MAX_LEARNING_PENDING),
            learning_pending_lost_decisions: VecDeque::with_capacity(MAX_LEARNING_PENDING),
            learning_acks: VecDeque::with_capacity(MAX_LEARNING_PENDING),
            attribution_cohorts: BTreeMap::new(),
            duplicate_receipts_total: 0,
            expired_total: 0,
            unattributed_applied_total: 0,
            observed_outcomes_unmatched_total: 0,
            learning_pending_dropped_total: 0,
            learning_abandoned_total: 0,
            post_learning_replacement_rejected_total: 0,
            later_actuation_measurement_retained_total: 0,
            outcome_revision: 0,
            pending_execution: Vec::new(),
        }
    }
}

impl<'de> Deserialize<'de> for DecisionLedger {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let persisted = DecisionLedgerPersisted::deserialize(deserializer)?;
        let mut ledger = Self {
            optional_admission: None,
            next_id: persisted.next_id,
            pending_correlations: persisted.pending_correlations,
            pending: persisted.pending,
            pending_order: persisted.pending_order,
            recent: persisted.recent,
            episodic: persisted.episodic,
            learning_pending: persisted.learning_pending,
            learning_pending_lost_decisions: persisted.learning_pending_lost_decisions,
            learning_acks: persisted.learning_acks,
            attribution_cohorts: persisted.attribution_cohorts,
            duplicate_receipts_total: persisted.duplicate_receipts_total,
            expired_total: persisted.expired_total,
            unattributed_applied_total: persisted.unattributed_applied_total,
            observed_outcomes_unmatched_total: persisted.observed_outcomes_unmatched_total,
            learning_pending_dropped_total: persisted.learning_pending_dropped_total,
            learning_abandoned_total: persisted.learning_abandoned_total,
            post_learning_replacement_rejected_total: persisted
                .post_learning_replacement_rejected_total,
            later_actuation_measurement_retained_total: persisted
                .later_actuation_measurement_retained_total,
            outcome_revision: persisted.outcome_revision,
            pending_execution: persisted.pending_execution,
        };
        ledger.normalize_restored_state();
        Ok(ledger)
    }
}

impl DecisionLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_optional_admission(
        &mut self,
        receipt: super::optional_admission::OptionalAdmissionReceipt,
    ) {
        // Synchronously published once per daemon cycle; do not create a DecisionId.
        self.optional_admission = Some(receipt);
    }

    pub fn optional_admission(
        &self,
    ) -> Option<super::optional_admission::OptionalAdmissionReceipt> {
        self.optional_admission
    }

    pub fn effect_verification_snapshot(
        &self,
        cycle: u64,
        epoch: u64,
    ) -> crate::engine::effect_verification::EffectVerificationStatus {
        crate::engine::effect_verification::EffectVerificationStatus::from_envelopes(
            cycle,
            epoch,
            self.pending
                .values()
                .chain(self.recent.iter().map(|e| &e.envelope))
                .chain(self.episodic.iter().map(|e| &e.envelope))
                .chain(self.learning_pending.iter().map(|e| &e.envelope)),
        )
    }

    /// Replace the admitted actions that are still waiting in the action queue.
    /// The bound matches the queue: a restart can expire these, and it must
    /// not execute them.
    pub fn replace_pending_execution(
        &mut self,
        contexts: impl IntoIterator<Item = CognitiveDecisionContext>,
    ) {
        self.pending_execution.clear();
        for context in contexts {
            if self.pending_execution.len() == MAX_PENDING_EXECUTION {
                break;
            }
            self.pending_execution.push(context);
        }
    }

    pub fn pending_execution_len(&self) -> usize {
        self.pending_execution.len()
    }

    pub fn take_pending_execution(&mut self) -> Vec<CognitiveDecisionContext> {
        std::mem::take(&mut self.pending_execution)
    }

    /// Assign IDs and close one bounded cycle batch. Every returned episode
    /// contains the `DecisionId` shared by its proposal and receipt.
    pub fn ingest_cycle_events(
        &mut self,
        events: &mut CycleDecisionEvents,
    ) -> Vec<ResolvedDecisionEpisode> {
        let mut episodes = Vec::with_capacity(events.len());
        for event in events.drain() {
            if let Some(episode) = self.ingest_event(event) {
                episodes.push(episode);
            }
        }
        episodes
    }

    fn ingest_event(&mut self, event: ActuatorDecisionEvent) -> Option<ResolvedDecisionEpisode> {
        let settled_cycle = if event.observed_cycle > 0 {
            event.observed_cycle
        } else {
            event.proposal.proposed_cycle
        };
        if event.outcome == ActuatorDecisionOutcome::Pending {
            // Correlations are one-owner asynchronous identities, not lookup
            // hints. A second launch, even for the same target, makes the
            // receipt channel ambiguous. Keep a bounded poison tombstone so
            // neither completion can later impersonate the other.
            if let Some(correlation_id) = event.correlation_id {
                if self.pending_correlations.contains_key(&correlation_id) {
                    self.poison_async_correlation(correlation_id);
                    let id = self.propose(event.proposal);
                    self.reject(id, "duplicate pending correlation");
                    return self.settle(id, settled_cycle);
                }
            }
            let id = self.propose(event.proposal);
            if let Some(correlation_id) = event.correlation_id {
                if !event.attribution.grants_local_authority()
                    || self.pending_correlations.len() >= MAX_PENDING_DECISIONS
                {
                    self.reject(id, "untrusted or saturated pending correlation");
                    return self.settle(id, settled_cycle);
                }
                self.pending_correlations.insert(correlation_id, id);
                if let Some(envelope) = self.pending.get_mut(&id) {
                    envelope.ledger_correlation = Some(correlation_id);
                    envelope.pending_attribution = Some(event.attribution.bounded());
                    envelope.asynchronous_launch = event.asynchronous_command;
                }
                self.begin_execution(id);
                return None;
            }
            // A pending receipt that cannot be joined is not an actuator
            // failure. Recording one used to increment execution failures
            // for a command that had not run.
            self.reject(id, "pending event missing correlation");
            return self.settle(id, settled_cycle);
        }
        let terminal_exploration = event.proposal.exploration.clone();
        if event.asynchronous_command
            && event
                .correlation_id
                .and_then(|correlation| self.pending_correlations.get(&correlation).copied())
                .is_none()
        {
            // The command's worker completion is authenticated only by its
            // earlier exact Pending. Expiry, capacity eviction or restart
            // never turns an orphaned worker report into a fresh Applied.
            let id = self.propose(event.proposal);
            self.reject(id, "orphaned asynchronous completion");
            return self.settle(id, settled_cycle);
        }
        if let Some(correlation_id) = event.correlation_id {
            if let Some(owner) = self.pending_correlations.get(&correlation_id).copied() {
                let matched = owner.0 != 0
                    && self.pending.get(&owner).is_some_and(|pending| {
                        Self::matches_async_completion(pending, &event, settled_cycle)
                    });
                if !matched {
                    self.poison_async_correlation(correlation_id);
                    let id = self.propose(event.proposal);
                    self.reject(id, "unmatched asynchronous correlation");
                    return self.settle(id, settled_cycle);
                }
            }
        }
        let id = event
            .correlation_id
            .and_then(|correlation_id| self.pending_correlations.get(&correlation_id).copied())
            .unwrap_or_else(|| self.propose(event.proposal));
        if let Some(envelope) = self.pending.get_mut(&id) {
            if envelope.ledger_correlation.is_none() {
                envelope.ledger_correlation = event.correlation_id;
            }
            if let Some(terminal) = terminal_exploration {
                if terminal.valid()
                    && envelope.exploration.as_ref().is_some_and(|pending| {
                        pending.correlation == terminal.correlation
                            && pending.family == terminal.family
                            && pending.key == terminal.key
                    })
                {
                    if let Some(pending) = envelope.exploration.as_mut() {
                        pending.committed |= terminal.committed;
                        if terminal.cancelled.is_some() {
                            pending.cancelled = terminal.cancelled;
                        }
                    }
                }
            }
            envelope.terminal_attribution = Some(event.attribution.clone().bounded());
        }
        let closed = match event.outcome {
            ActuatorDecisionOutcome::Rejected => self.reject(id, &event.detail),
            ActuatorDecisionOutcome::Vetoed => self.veto(id, &event.detail),
            ActuatorDecisionOutcome::Expired => {
                self.close_without_execution(id, DecisionLifecycle::Expired, &event.detail)
            }
            outcome => {
                let disposition = match outcome {
                    ActuatorDecisionOutcome::Applied => ExecutionDisposition::Applied,
                    ActuatorDecisionOutcome::Blocked => ExecutionDisposition::Blocked,
                    ActuatorDecisionOutcome::Failed => ExecutionDisposition::Failed,
                    ActuatorDecisionOutcome::NoOp => ExecutionDisposition::NoOp,
                    ActuatorDecisionOutcome::Reverted => ExecutionDisposition::Reverted,
                    ActuatorDecisionOutcome::Rejected
                    | ActuatorDecisionOutcome::Vetoed
                    | ActuatorDecisionOutcome::Expired
                    | ActuatorDecisionOutcome::Pending => unreachable!(),
                };
                self.record_execution(
                    id,
                    ExecutionReceipt {
                        receipt_id: id.0,
                        disposition,
                        observed_cycle: settled_cycle,
                        attribution: Some(event.attribution),
                        detail: event.detail,
                        reversion_reason: event.reversion_reason,
                    },
                )
            }
        };
        let settled = closed.then(|| self.settle(id, settled_cycle)).flatten();
        if settled.is_some() {
            if let Some(correlation_id) = event.correlation_id {
                self.pending_correlations.remove(&correlation_id);
            }
        }
        settled
    }

    fn matches_async_completion(
        pending: &DecisionEnvelope,
        event: &ActuatorDecisionEvent,
        observed_cycle: u64,
    ) -> bool {
        let proposal = &event.proposal;
        let exploration_matches = match (&pending.exploration, &proposal.exploration) {
            (None, None) => true,
            (Some(original), Some(terminal)) => {
                original.correlation == terminal.correlation
                    && original.family == terminal.family
                    && original.key == terminal.key
            }
            _ => false,
        };
        pending.lifecycle == DecisionLifecycle::Executing
            && !pending.empirical_conflict
            && pending.asynchronous_launch == event.asynchronous_command
            && event.observed_cycle > 0
            && observed_cycle >= pending.proposed_cycle
            && (pending.expires_cycle == 0 || observed_cycle <= pending.expires_cycle)
            && pending.action_key == bounded_text(&proposal.action_key, MAX_ACTION_KEY_CHARS)
            && pending.target == bounded_text(&proposal.target, MAX_TARGET_CHARS)
            && pending.hierarchy == proposal.hierarchy
            && pending.canary_issuer == proposal.canary_issuer
            && pending.lab_issuer == proposal.lab_issuer
            && pending.lab_holdout_honoured == proposal.lab_holdout_honoured
            && pending.unified_intent == proposal.unified_intent
            && pending.cognitive_context == proposal.cognitive_context
            && exploration_matches
            && pending
                .pending_attribution
                .as_ref()
                .is_some_and(ReceiptAttribution::grants_local_authority)
            && (!pending.asynchronous_launch
                || pending.pending_attribution.as_ref() == Some(&event.attribution))
            && event.attribution.grants_local_authority()
    }

    fn poison_async_correlation(&mut self, correlation_id: u64) {
        if let Some(owner) = self.pending_correlations.get(&correlation_id).copied() {
            if let Some(envelope) = self.pending.get_mut(&owner) {
                envelope.empirical_conflict = true;
                envelope.revoke_unsupported_empirical();
                self.outcome_revision = self.outcome_revision.wrapping_add(1);
            }
        }
        // DecisionId(0) can never be allocated. It is a durable tombstone
        // within the existing bounded correlation index, not an execution.
        self.pending_correlations
            .insert(correlation_id, DecisionId(0));
    }

    pub fn propose(&mut self, proposal: DecisionProposal) -> DecisionId {
        if self.pending.len() >= MAX_PENDING_DECISIONS {
            if let Some(evicted_id) = self.pending_order.pop_front() {
                if let Some(mut evicted) = self.pending.remove(&evicted_id) {
                    self.retire_typed_async_poison(&evicted);
                    self.pending_correlations
                        .retain(|_, pending_id| *pending_id != evicted_id);
                    evicted.lifecycle = DecisionLifecycle::Expired;
                    evicted.terminal_reason = "pending-capacity".to_string();
                    self.expired_total = self.expired_total.saturating_add(1);
                    self.archive(evicted, proposal.proposed_cycle);
                }
            }
        }
        let id = self.allocate_id();
        let cognitive_context = proposal
            .cognitive_context
            .and_then(CognitiveDecisionContext::sanitized);
        let unified_intent = cognitive_context
            .as_ref()
            .map(|context| context.intent.clone())
            .or(proposal.unified_intent);
        let envelope = DecisionEnvelope {
            id,
            action_key: bounded_text(&proposal.action_key, MAX_ACTION_KEY_CHARS),
            target: bounded_text(&proposal.target, MAX_TARGET_CHARS),
            proposed_cycle: proposal.proposed_cycle,
            expires_cycle: proposal.expires_cycle,
            alternatives: proposal
                .alternatives
                .into_iter()
                .map(CandidateAlternative::bounded)
                .take(MAX_CANDIDATE_ALTERNATIVES)
                .collect(),
            hierarchy: proposal.hierarchy,
            predictions: proposal
                .predictions
                .into_iter()
                .map(PredictionRecord::bounded)
                .take(MAX_PREDICTIONS)
                .collect(),
            native_host_prediction: proposal
                .native_host_prediction
                .and_then(NativeHostPrediction::bounded)
                .filter(|host| host.source_cycle == proposal.proposed_cycle),
            native_process_response: None,
            adviser_contributions: proposal
                .adviser_contributions
                .into_iter()
                .map(AdviserContribution::bounded)
                .take(MAX_ADVISER_CONTRIBUTIONS)
                .collect(),
            causal_influence: proposal
                .causal_influence
                .filter(|influence| influence.valid()),
            exploration: proposal.exploration,
            survival_support: proposal
                .survival_support
                .and_then(SurvivalSupportTag::sanitized),
            unified_intent,
            cognitive_context,
            canary_issuer: proposal.canary_issuer,
            lab_issuer: proposal.lab_issuer,
            lab_holdout_honoured: proposal.lab_holdout_honoured,
            lifecycle: DecisionLifecycle::Proposed,
            terminal_attribution: None,
            terminal_reason: String::new(),
            receipt: None,
            observed_outcome: None,
            attributed_outcome: None,
            empirical_closure: EmpiricalClosure::Pending,
            empirical_conflict: false,
            ledger_correlation: None,
            asynchronous_launch: false,
            pending_attribution: None,
            janelia_shadow_proposal: None,
        };
        self.pending.insert(id, envelope);
        self.pending_order.push_back(id);
        id
    }

    pub fn record_execution(&mut self, id: DecisionId, receipt: ExecutionReceipt) -> bool {
        let Some(envelope) = self.pending.get_mut(&id) else {
            return false;
        };
        let receipt = receipt.bounded();
        let upgrading_applied_to_reverted = envelope.receipt.as_ref().is_some_and(|existing| {
            existing.disposition == ExecutionDisposition::Applied
                && receipt.disposition == ExecutionDisposition::Reverted
        });
        if envelope.receipt.is_some() && !upgrading_applied_to_reverted {
            self.duplicate_receipts_total = self.duplicate_receipts_total.saturating_add(1);
            return true;
        }
        if envelope.lifecycle.is_terminal() && !upgrading_applied_to_reverted {
            return false;
        }
        if receipt.disposition == ExecutionDisposition::Applied && receipt.attribution.is_none() {
            self.unattributed_applied_total = self.unattributed_applied_total.saturating_add(1);
        }
        envelope.lifecycle = match receipt.disposition {
            ExecutionDisposition::Applied => DecisionLifecycle::Applied,
            ExecutionDisposition::Blocked => DecisionLifecycle::Blocked,
            ExecutionDisposition::Failed => DecisionLifecycle::Failed,
            ExecutionDisposition::NoOp => DecisionLifecycle::NoOp,
            ExecutionDisposition::Reverted => DecisionLifecycle::Reverted,
        };
        if envelope.terminal_reason.is_empty() && !receipt.detail.is_empty() {
            envelope.terminal_reason = receipt.detail.clone();
        }
        envelope.receipt = Some(receipt);
        if envelope.revoke_unsupported_empirical() {
            self.outcome_revision = self.outcome_revision.wrapping_add(1);
        }
        true
    }

    /// Attach what telemetry measured to the decision the measurement names.
    ///
    /// This is not the receipt path and deliberately does not resemble it. A
    /// receipt arrives in the cycle the action ran; a measurement arrives after
    /// its window closed, by which time the decision has normally settled and
    /// the envelope lives in `recent`/`episodic`. Both copies are written:
    /// `episodic` is the authority-eligible subset of `recent`, and a reader of
    /// one must not see a different record from a reader of the other.
    ///
    /// A decision whose envelope the bounded queues already evicted counts as
    /// unmatched. The measurement is lost either way — what matters is that the
    /// loss is countable rather than silent.
    pub fn attach_observed_outcome(&mut self, outcome: ObservedOutcome) -> bool {
        let id = outcome.decision_id();
        if outcome.validate().is_err() {
            return false;
        }
        if self
            .pending
            .values()
            .chain(self.recent.iter().map(|episode| &episode.envelope))
            .chain(self.episodic.iter().map(|episode| &episode.envelope))
            .chain(
                self.learning_pending
                    .iter()
                    .map(|episode| &episode.envelope),
            )
            .any(|envelope| envelope.id == id && envelope.empirical_conflict)
        {
            // A restored disagreement is a durable terminal rejection even
            // when there was no Learning ACK at the moment of restart.
            return false;
        }
        // A DecisionId does not prove an action ran. No local measurement can
        // be attached to a withheld, failed, no-op or merely proposed action.
        // A receipted imported Apply may still be a conservative external
        // *rival*, but cannot receive local causal attribution itself.
        // Preserve unmatched accounting for unknown IDs below.
        if outcome.provenance() == EvidenceProvenance::ObservedLocal {
            let owners = self
                .pending
                .values()
                .chain(self.recent.iter().map(|episode| &episode.envelope))
                .chain(self.episodic.iter().map(|episode| &episode.envelope))
                .chain(
                    self.learning_pending
                        .iter()
                        .map(|episode| &episode.envelope),
                )
                .filter(|envelope| envelope.id == id);
            if owners
                .into_iter()
                .any(|envelope| !receipted_empirical_observation(envelope))
            {
                return false;
            }
        }
        if let Some(finality) = self
            .learning_acks
            .iter()
            .find(|finality| finality.decision_id == id)
        {
            if finality.observed_outcome.as_ref() == Some(&outcome) {
                return true;
            }
            // Learning ACK is the finality boundary. Accepting a conflicting
            // measurement after downstream state consumed the old one would
            // split durable ledger truth from RLCD/Core state. Fail closed and
            // keep the already-learned measurement immutable.
            self.post_learning_replacement_rejected_total = self
                .post_learning_replacement_rejected_total
                .saturating_add(1);
            return false;
        }
        let mut attached = false;
        let mut changed = false;
        let mut retained_later_actuation = false;
        let mut attach = |envelope: &mut DecisionEnvelope| {
            attached = true;
            if envelope.observed_outcome.as_ref() == Some(&outcome) {
                return;
            }
            // Same actuation may correct its own window. A rollback window has
            // a new action id and must not erase the measurement learning still
            // has to consume.
            if envelope
                .observed_outcome
                .as_ref()
                .is_some_and(|existing| existing.action_id() != outcome.action_id())
            {
                retained_later_actuation = true;
                return;
            }
            envelope.observed_outcome = Some(outcome.clone());
            envelope.attributed_outcome = None;
            envelope.empirical_closure = EmpiricalClosure::Measured;
            changed = true;
        };
        if let Some(envelope) = self.pending.get_mut(&id) {
            attach(envelope);
        }
        for episode in self.recent.iter_mut().chain(self.episodic.iter_mut()) {
            if episode.id == id {
                attach(&mut episode.envelope);
            }
        }
        for episode in &mut self.learning_pending {
            if episode.id == id {
                attach(&mut episode.envelope);
            }
        }
        if changed {
            self.attribution_cohorts.remove(&id);
        }
        if retained_later_actuation {
            self.later_actuation_measurement_retained_total = self
                .later_actuation_measurement_retained_total
                .saturating_add(1);
        }
        if !attached {
            self.observed_outcomes_unmatched_total =
                self.observed_outcomes_unmatched_total.saturating_add(1);
        } else if changed {
            self.outcome_revision = self.outcome_revision.wrapping_add(1);
        }
        attached
    }

    /// Attaches a later CPU/RSS response only to a locally applied process
    /// boost with exact pre-existing host scope. No Gold, utility training,
    /// execution receipt or attributed outcome is created by this channel.
    pub fn attach_native_process_response(
        &mut self,
        id: DecisionId,
        response: NativeProcessResponse,
    ) -> bool {
        let Some(response) = response.bounded() else {
            return false;
        };
        // All copies must agree before any mutation. Otherwise a conflicting
        // restored/late copy could make one ledger view show a measurement
        // that another refused, even while this method returns false.
        let matching = self
            .recent
            .iter()
            .chain(self.episodic.iter())
            .chain(self.learning_pending.iter())
            .filter(|episode| episode.id == id)
            .collect::<Vec<_>>();
        if matching.is_empty()
            || matching.iter().any(|episode| {
                !response.matches_applied(&episode.envelope)
                    || episode
                        .envelope
                        .native_process_response
                        .is_some_and(|old| old != response)
            })
        {
            return false;
        }
        let mut changed = false;
        for episode in self
            .recent
            .iter_mut()
            .chain(self.episodic.iter_mut())
            .chain(self.learning_pending.iter_mut())
        {
            if episode.id != id {
                continue;
            }
            if episode.envelope.native_process_response.is_none() {
                episode.envelope.native_process_response = Some(response);
                changed = true;
            }
        }
        if changed {
            self.outcome_revision = self.outcome_revision.wrapping_add(1);
        }
        true
    }

    /// Explicitly close an Applied decision whose causal observation cannot be
    /// resumed (for example across daemon restart). This is not a measured zero
    /// and does not invent Gold; it only prevents a durable outbox entry from
    /// waiting forever after its observation became unobservable.
    pub fn censor_empirical_outcome(&mut self, id: DecisionId) -> bool {
        let mut found = false;
        let mut changed = false;
        let mut censor = |envelope: &mut DecisionEnvelope| {
            found = true;
            if envelope.observed_outcome.is_none()
                && envelope.empirical_closure == EmpiricalClosure::Pending
            {
                envelope.empirical_closure = EmpiricalClosure::Censored;
                envelope.attributed_outcome = None;
                changed = true;
            }
        };
        if let Some(envelope) = self.pending.get_mut(&id) {
            censor(envelope);
        }
        for episode in self.recent.iter_mut().chain(self.episodic.iter_mut()) {
            if episode.id == id {
                censor(&mut episode.envelope);
            }
        }
        for episode in &mut self.learning_pending {
            if episode.id == id {
                censor(&mut episode.envelope);
            }
        }
        if changed {
            self.outcome_revision = self.outcome_revision.wrapping_add(1);
        }
        found
    }

    /// Attach a Janelia shadow prediction to the decision it names.
    ///
    /// Deliberately the same shape as [`Self::attach_observed_outcome`]: both
    /// arrive after the fact, from a party that is not the actuator, naming a
    /// decision that may be pending or already settled — so both write every
    /// copy of the envelope, and both report rather than assume a match.
    ///
    /// Two differences, each on purpose. The proposal arrives *before* the
    /// outcome rather than after, so the pending case is the common one here
    /// and the settled case the exception. And a miss is returned but not
    /// counted: the `janelia_*` counters are J5's, and a counter incremented
    /// here would be one J5 could not then define.
    ///
    /// This grants no authority. A proposal cannot change a lifecycle, a
    /// receipt, an attribution or an eligibility — it is stored beside them.
    pub fn attach_janelia_shadow_proposal(&mut self, proposal: JaneliaShadowProposal) -> bool {
        let id = proposal.decision_id();
        let mut attached = false;
        if let Some(envelope) = self.pending.get_mut(&id) {
            envelope.janelia_shadow_proposal = Some(proposal.clone());
            attached = true;
        }
        for episode in self
            .recent
            .iter_mut()
            .chain(self.episodic.iter_mut())
            .chain(self.learning_pending.iter_mut())
        {
            if episode.id == id {
                episode.envelope.janelia_shadow_proposal = Some(proposal.clone());
                attached = true;
            }
        }
        attached
    }

    /// The shadow prediction recorded for a decision, wherever its envelope
    /// now lives. Mirrors [`Self::attributed_outcome`]'s search order: pending
    /// first, then the settled queues.
    pub fn janelia_shadow_proposal(&self, id: DecisionId) -> Option<&JaneliaShadowProposal> {
        if let Some(proposal) = self
            .pending
            .get(&id)
            .and_then(|envelope| envelope.janelia_shadow_proposal.as_ref())
        {
            return Some(proposal);
        }
        self.recent
            .iter()
            .chain(self.episodic.iter())
            .chain(self.learning_pending.iter())
            .find(|episode| episode.id == id)
            .and_then(|episode| episode.envelope.janelia_shadow_proposal.as_ref())
    }

    /// J4's [`crate::engine::janelia_evaluation::from_envelope`], reached
    /// through the ledger's own envelope store rather than requiring a
    /// caller to already hold a `&DecisionEnvelope`. Mirrors
    /// [`Self::janelia_shadow_proposal`]'s and [`Self::attributed_outcome`]'s
    /// own search order: pending first, then the settled queues.
    ///
    /// `None` whenever `from_envelope` would be: no proposal, no observed
    /// outcome, or no live envelope for `id` at all. This is J5's real caller
    /// for J4's evaluation seam — the first one it has had.
    pub fn evaluate_janelia_shadow_proposal(
        &self,
        id: DecisionId,
        current_identity: WorldIdentity,
        now_ms: u64,
    ) -> Option<JaneliaShadowEvaluation> {
        if let Some(envelope) = self.pending.get(&id) {
            if let Some(evaluation) =
                crate::engine::janelia_evaluation::from_envelope(envelope, current_identity, now_ms)
            {
                return Some(evaluation);
            }
        }
        self.recent
            .iter()
            .chain(self.episodic.iter())
            .find_map(|episode| {
                (episode.id == id)
                    .then(|| {
                        crate::engine::janelia_evaluation::from_envelope(
                            &episode.envelope,
                            current_identity,
                            now_ms,
                        )
                    })
                    .flatten()
            })
    }

    /// Attribute every attached measurement that has not been attributed yet,
    /// against the others that share a window. Called after attach so the
    /// cohort is the ledger's, not a stale health cache built earlier in the
    /// cycle.
    ///
    /// Deliberately a one-shot per envelope, not a continuous recompute: the
    /// cohort behind `attached_observed_outcomes` is bounded
    /// (`recent`/`episodic`) and silently evicts, so re-running `attribute`
    /// against it on every cycle would raise a decision's confidence the
    /// moment a discounting rival's envelope aged out — a rise with zero new
    /// evidence behind it, purely because history was forgotten. Skipping
    /// envelopes that already carry an `attributed_outcome` makes that
    /// impossible: once computed, an attribution is frozen against the
    /// cohort that existed at that moment, and forgetting a rival afterward
    /// cannot touch it.
    pub fn attribute_attached_outcomes(&mut self) {
        if !self.has_unattributed_attached_outcome() {
            return;
        }
        let outcomes = self.attached_observed_outcomes();
        if outcomes.is_empty() {
            return;
        }
        let Ok(retained_cohort) = causal_saga_attribution::retain_cohort(&outcomes) else {
            return;
        };
        let mut changed = false;
        let mut assign = |envelope: &mut DecisionEnvelope| {
            if envelope.attributed_outcome.is_some()
                || envelope.empirical_conflict
                || !confirmed_local_empirical_action(envelope)
            {
                return;
            }
            if let Some(observed) = envelope.observed_outcome.as_ref() {
                let attributed = attribute(observed, &outcomes);
                if causal_saga_attribution::verify(observed, &retained_cohort, &attributed).is_ok()
                {
                    self.attribution_cohorts
                        .insert(envelope.id, retained_cohort.clone());
                    envelope.attributed_outcome = Some(attributed);
                    envelope.empirical_closure = EmpiricalClosure::Measured;
                    changed = true;
                } else {
                    // Producer/verifier disagreement is a durable fail-closed
                    // condition, never a reason to publish unverifiable credit.
                    envelope.empirical_conflict = true;
                    envelope.attributed_outcome = None;
                    changed = true;
                }
            }
        };
        for envelope in self.pending.values_mut() {
            assign(envelope);
        }
        for episode in self.recent.iter_mut().chain(self.episodic.iter_mut()) {
            assign(&mut episode.envelope);
        }
        for episode in &mut self.learning_pending {
            assign(&mut episode.envelope);
        }
        drop(assign);
        self.attribution_cohorts.retain(|id, _| {
            self.pending.contains_key(id)
                || self.recent.iter().any(|episode| episode.id == *id)
                || self.episodic.iter().any(|episode| episode.id == *id)
                || self
                    .learning_pending
                    .iter()
                    .any(|episode| episode.id == *id)
        });
        if changed {
            self.outcome_revision = self.outcome_revision.wrapping_add(1);
        }
    }

    /// Avoid cloning the bounded cohort on steady cycles. The scan is bounded
    /// and allocation-free; a clone is needed only when an outcome still needs
    /// first-time attribution.
    fn has_unattributed_attached_outcome(&self) -> bool {
        self.pending
            .values()
            .chain(self.recent.iter().map(|episode| &episode.envelope))
            .chain(self.episodic.iter().map(|episode| &episode.envelope))
            .chain(
                self.learning_pending
                    .iter()
                    .map(|episode| &episode.envelope),
            )
            .any(|envelope| {
                confirmed_local_empirical_action(envelope)
                    && envelope.observed_outcome.is_some()
                    && envelope.attributed_outcome.is_none()
            })
    }

    /// Attribution lives on the envelope after [`Self::attribute_attached_outcomes`].
    /// Readers must not take `revision()` as proof that this already ran — the
    /// token does not move when `attributed_outcome` is written.
    pub fn attributed_outcome(&self, id: DecisionId) -> Option<&AttributedOutcome> {
        let envelope = self.pending.get(&id).or_else(|| {
            self.recent
                .iter()
                .chain(self.episodic.iter())
                .find(|episode| episode.id == id)
                .map(|episode| &episode.envelope)
        })?;
        let observed = envelope.observed_outcome.as_ref()?;
        let attributed = envelope.attributed_outcome.as_ref()?;
        let retained = self.attribution_cohorts.get(&id)?;
        causal_saga_attribution::verify(observed, retained, attributed).ok()?;
        Some(attributed)
    }

    pub fn retained_attribution_cohort(
        &self,
        id: DecisionId,
    ) -> Option<&crate::engine::causal_saga_attribution::RetainedAttributionCohort> {
        self.attribution_cohorts.get(&id)
    }

    /// Only the exact local handoff about to be consumed, never a replay
    /// from the episodic archive or another action on the same target.
    pub fn learning_outcome(&self, id: DecisionId) -> Option<&ObservedOutcome> {
        let row = self.learning_pending.iter().find(|r| r.id == id)?;
        if row.envelope.empirical_closure != EmpiricalClosure::Measured
            || !row.empirical_intervention_eligible()
        {
            return None;
        }
        let attributed = row.envelope.attributed_outcome.as_ref()?;
        let retained = self.attribution_cohorts.get(&id)?;
        causal_saga_attribution::verify(
            row.envelope.observed_outcome.as_ref()?,
            retained,
            attributed,
        )
        .ok()?;
        row.envelope
            .observed_outcome
            .as_ref()
            .filter(|o| o.decision_id() == id)
    }

    pub(crate) fn retained_learning_record(
        &self,
        id: DecisionId,
    ) -> Option<&ResolvedDecisionEpisode> {
        self.learning_pending.iter().find(|row| row.id == id)
    }

    pub fn empirical_closure(&self, id: DecisionId) -> Option<EmpiricalClosure> {
        if let Some(envelope) = self.pending.get(&id) {
            return Some(envelope.empirical_closure);
        }
        self.learning_pending
            .iter()
            .find(|episode| episode.id == id)
            .or_else(|| self.recent.iter().find(|episode| episode.id == id))
            .or_else(|| self.episodic.iter().find(|episode| episode.id == id))
            .map(|episode| episode.envelope.empirical_closure)
    }

    fn attached_observed_outcomes(&self) -> Vec<ObservedOutcome> {
        let mut by_decision = BTreeMap::new();
        let mut push = |envelope: &DecisionEnvelope| {
            if !receipted_empirical_observation(envelope) {
                return;
            }
            let Some(outcome) = envelope.observed_outcome.as_ref() else {
                return;
            };
            by_decision
                .entry(outcome.decision_id())
                .or_insert_with(|| outcome.clone());
        };
        for envelope in self.pending.values() {
            push(envelope);
        }
        for episode in self.recent.iter().chain(self.episodic.iter()) {
            push(&episode.envelope);
        }
        for episode in &self.learning_pending {
            push(&episode.envelope);
        }
        by_decision.into_values().collect()
    }

    pub fn begin_execution(&mut self, id: DecisionId) -> bool {
        let Some(envelope) = self.pending.get_mut(&id) else {
            return false;
        };
        if envelope.lifecycle != DecisionLifecycle::Proposed {
            return false;
        }
        envelope.lifecycle = DecisionLifecycle::Executing;
        true
    }

    pub fn reject(&mut self, id: DecisionId, reason: &str) -> bool {
        self.close_without_execution(id, DecisionLifecycle::Rejected, reason)
    }

    pub fn veto(&mut self, id: DecisionId, reason: &str) -> bool {
        self.close_without_execution(id, DecisionLifecycle::Vetoed, reason)
    }

    pub fn block(&mut self, id: DecisionId, reason: &str) -> bool {
        self.close_without_execution(id, DecisionLifecycle::Blocked, reason)
    }

    pub fn pending(&self, id: DecisionId) -> Option<&DecisionEnvelope> {
        self.pending.get(&id)
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Exact Lab issuer join: one ledger DecisionId for one issued correlation.
    /// A bare correlation, or two root envelopes claiming it, is not a
    /// measurement key. A QoS restore child shares the correlation and is not
    /// the arm's measurement identity.
    pub fn decision_id_for_lab_correlation(
        &self,
        ledger_correlation_id: u64,
    ) -> Option<DecisionId> {
        if ledger_correlation_id == 0 {
            return None;
        }
        let mut found = None;
        let mut consider = |id: DecisionId, envelope: &DecisionEnvelope| {
            let Some(issue) = envelope.lab_issuer.as_ref() else {
                return;
            };
            if envelope.hierarchy.parent.is_some()
                || envelope.ledger_correlation != Some(ledger_correlation_id)
                || issue.correlation.ledger_correlation_id() != ledger_correlation_id
            {
                return;
            }
            found = Some(match found {
                None => id,
                Some(existing) if existing == id => existing,
                Some(_) => DecisionId(0),
            });
        };
        for episode in self
            .recent
            .iter()
            .chain(self.episodic.iter())
            .chain(self.learning_pending.iter())
        {
            consider(episode.id, &episode.envelope);
        }
        found.filter(|id| id.0 != 0)
    }

    pub fn pending_for_correlation(&self, correlation_id: u64) -> Option<DecisionId> {
        self.pending_correlations
            .get(&correlation_id)
            .copied()
            .filter(|id| id.0 != 0)
    }

    pub fn high_water(&self) -> u64 {
        self.next_id
    }

    /// Change token for bounded read-side projections.
    ///
    /// An attach can land on a pending envelope, a recent episode, or an
    /// episodic copy that has already left `recent`. Counting only `recent`
    /// would leave a cache keyed on this token stale in the other two cases.
    /// The scan is O(pending + recent + episodic), once per cycle.
    pub fn revision(&self) -> u64 {
        let recent = self.recent.back();
        let recent_token = recent.map_or(0, |episode| {
            episode.id.0 ^ episode.settled_cycle.rotate_left(17)
        });
        self.next_id
            ^ recent_token
            ^ (self.pending.len() as u64).rotate_left(29)
            ^ self.duplicate_receipts_total.rotate_left(7)
            ^ self.expired_total.rotate_left(13)
            ^ self.observed_outcomes_unmatched_total.rotate_left(3)
            ^ self
                .later_actuation_measurement_retained_total
                .rotate_left(5)
            ^ self.outcome_revision.rotate_left(47)
            ^ (self
                .pending
                .values()
                .filter(|envelope| envelope.observed_outcome.is_some())
                .count() as u64)
                .rotate_left(11)
            ^ (self
                .recent
                .iter()
                .filter(|episode| episode.envelope.observed_outcome.is_some())
                .count() as u64)
                .rotate_left(23)
            ^ (self
                .episodic
                .iter()
                .filter(|episode| episode.envelope.observed_outcome.is_some())
                .count() as u64)
                .rotate_left(41)
    }

    pub fn seed_high_water(&mut self, high_water: u64) {
        self.next_id = self.next_id.max(high_water);
    }

    /// Replace this ledger with a persisted snapshot while keeping any
    /// already-seeded high-water so decision IDs never rewind across restart.
    pub fn restore_from(&mut self, persisted: Self) {
        let high_water = self.high_water();
        *self = persisted;
        self.seed_high_water(high_water);
    }

    pub fn recent(&self) -> &VecDeque<ResolvedDecisionEpisode> {
        &self.recent
    }

    /// Learning candidates are owned by the ledger so every terminalization
    /// path (normal receipt, pending-capacity eviction, explicit expiry, and
    /// restored async completion) feeds the same bounded handoff. Applied
    /// decisions wait for empirical truth or an explicit censorship decision.
    pub fn learning_ready(
        &self,
        cycle: u64,
    ) -> Vec<crate::engine::unified_cognitive_learning::LearningEpisode> {
        self.learning_pending
            .iter()
            .filter(|episode| learning_episode_ready(episode, cycle))
            .filter(|episode| {
                if episode.envelope.empirical_closure != EmpiricalClosure::Measured {
                    return true;
                }
                let (Some(observed), Some(attributed), Some(retained)) = (
                    episode.envelope.observed_outcome.as_ref(),
                    episode.envelope.attributed_outcome.as_ref(),
                    self.attribution_cohorts.get(&episode.id),
                ) else {
                    return false;
                };
                causal_saga_attribution::verify(observed, retained, attributed).is_ok()
            })
            .filter_map(|episode| episode.to_unified_learning_episode().ok())
            .collect()
    }

    /// Ack only after `CognitiveRuntime::observe` has committed (or terminally
    /// rejected) the episode. This keeps validation failures retryable.
    pub fn acknowledge_learning(&mut self, id: DecisionId) -> bool {
        let Some(position) = self
            .learning_pending
            .iter()
            .position(|episode| episode.id == id)
        else {
            return false;
        };
        let Some(episode) = self.learning_pending.remove(position) else {
            return false;
        };
        if !self
            .learning_acks
            .iter()
            .any(|finality| finality.decision_id == id)
        {
            if self.learning_acks.len() >= MAX_LEARNING_PENDING {
                self.learning_acks.pop_front();
            }
            self.learning_acks.push_back(LearningAckFinality {
                decision_id: id,
                observed_outcome: episode.envelope.observed_outcome.clone(),
                empirical_closure: episode.envelope.empirical_closure,
            });
        }
        true
    }

    pub fn learning_pending_len(&self) -> usize {
        self.learning_pending.len()
    }

    pub fn learning_pending_dropped_total(&self) -> u64 {
        self.learning_pending_dropped_total
    }

    pub fn post_learning_replacement_rejected_total(&self) -> u64 {
        self.post_learning_replacement_rejected_total
    }

    pub fn learning_loss_pending(&self, id: DecisionId) -> bool {
        self.learning_pending_lost_decisions.contains(&id)
    }

    /// Acknowledge the explicit identity of a learning handoff lost at the
    /// ledger's bounded capacity boundary. Keeping the id until the telemetry
    /// join arrives prevents a later DecisionId reuse from turning old Gold
    /// into evidence for a new decision.
    pub fn acknowledge_learning_loss(&mut self, id: DecisionId) -> bool {
        let Some(position) = self
            .learning_pending_lost_decisions
            .iter()
            .position(|lost| *lost == id)
        else {
            return false;
        };
        self.learning_pending_lost_decisions.remove(position);
        true
    }

    pub fn has_learning_pending(&self, id: DecisionId) -> bool {
        self.learning_pending.iter().any(|episode| episode.id == id)
    }

    /// Terminalize a learning handoff only when its downstream evidence was
    /// explicitly lost at a bounded capacity boundary. This is not empirical
    /// censorship and never fabricates a zero-effect sample or reward.
    pub fn abandon_learning(&mut self, id: DecisionId) -> bool {
        let Some(position) = self
            .learning_pending
            .iter()
            .position(|episode| episode.id == id)
        else {
            return false;
        };
        self.learning_pending.remove(position);
        self.learning_abandoned_total = self.learning_abandoned_total.saturating_add(1);
        true
    }

    pub fn learning_abandoned_total(&self) -> u64 {
        self.learning_abandoned_total
    }

    /// Most recent Applied decision for the same target/action family. Used by
    /// delayed effect reconciliation to preserve `apply -> rollback` lineage
    /// without rewriting the original episode.
    pub fn latest_applied_parent_for(&self, target: &str, family: &str) -> Option<DecisionId> {
        let family_matches = |action_key: &str| {
            let actual = action_key
                .split_once(':')
                .map_or(action_key, |(prefix, _)| prefix);
            actual == family
                || matches!(
                    (actual, family),
                    ("thread_qos", "interaction_qos") | ("interaction_qos", "thread_qos")
                )
        };
        let requested_pid = target_pid_identity(target);
        let matches = |episode: &&ResolvedDecisionEpisode| {
            episode.envelope.lifecycle == DecisionLifecycle::Applied
                && (episode.envelope.target == target
                    || requested_pid.is_some_and(|pid| {
                        target_pid_identity(&episode.envelope.target) == Some(pid)
                    }))
                && family_matches(&episode.envelope.action_key)
        };
        self.recent
            .iter()
            .rev()
            .find(matches)
            .or_else(|| self.episodic.iter().rev().find(matches))
            .map(|episode| episode.id)
    }

    /// Recover the exact typed context of an already-known decision so a
    /// delayed rollback/recovery child can preserve causal lineage without
    /// re-running selection or fabricating a new proposal.
    pub fn cognitive_context_for(&self, id: DecisionId) -> Option<CognitiveDecisionContext> {
        // This lookup is used by physical-undo children. An in-flight or
        // restart-abandoned proposal must NEVER impersonate its Applied parent,
        // even when its map key was the parent's DecisionId in a bad checkpoint.
        if id.0 == 0 || self.pending.contains_key(&id) {
            return None;
        }
        let mut context: Option<CognitiveDecisionContext> = None;
        for episode in self
            .recent
            .iter()
            .chain(self.episodic.iter())
            .chain(self.learning_pending.iter())
            .filter(|episode| episode.id == id)
        {
            let valid_parent = episode.coherent_terminal_receipt()
                && episode.envelope.lifecycle == DecisionLifecycle::Applied
                && episode.envelope.hierarchy.parent.is_none()
                && episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                    receipt
                        .attribution
                        .as_ref()
                        .is_some_and(ReceiptAttribution::grants_local_authority)
                });
            if !valid_parent {
                return None;
            }
            let candidate = episode.envelope.cognitive_context.as_ref()?;
            if context
                .as_ref()
                .is_some_and(|existing| existing != candidate)
            {
                // No arbitrary recent-vs-episodic precedence for split owners.
                return None;
            }
            context = Some(candidate.clone());
        }
        context
    }

    fn envelope_matches_ledger_correlation(
        envelope: &DecisionEnvelope,
        ledger_correlation_id: u64,
    ) -> bool {
        if ledger_correlation_id == 0 {
            return false;
        }
        envelope.ledger_correlation == Some(ledger_correlation_id)
            || envelope.exploration.as_ref().is_some_and(|metadata| {
                metadata.correlation.ledger_correlation_id() == ledger_correlation_id
            })
    }

    /// Locally authenticated, non-conflicting receipts observed for a canary
    /// correlation, oldest first. A bare correlation is not causal authority.
    ///
    /// Walks pending then recent. Episodic is a clone of the authority-eligible
    /// recent subset, so it is not consulted — that would double-count Applied.
    pub fn dispositions_for_ledger_correlation(
        &self,
        ledger_correlation_id: u64,
    ) -> Vec<ExecutionDisposition> {
        let mut out = Vec::new();
        let mut push = |envelope: &DecisionEnvelope| {
            if envelope.empirical_conflict
                || !Self::envelope_matches_ledger_correlation(envelope, ledger_correlation_id)
            {
                return;
            }
            if let Some(receipt) = envelope.receipt.as_ref().filter(|receipt| {
                receipt.receipt_id > 0
                    && receipt
                        .attribution
                        .as_ref()
                        .is_some_and(ReceiptAttribution::grants_local_authority)
            }) {
                out.push(receipt.disposition);
            }
        };
        for envelope in self.pending.values() {
            push(envelope);
        }
        for episode in &self.recent {
            push(&episode.envelope);
        }
        out
    }

    pub fn episodic(&self) -> &VecDeque<ResolvedDecisionEpisode> {
        &self.episodic
    }

    pub fn duplicate_receipts_total(&self) -> u64 {
        self.duplicate_receipts_total
    }

    pub fn unattributed_applied_total(&self) -> u64 {
        self.unattributed_applied_total
    }

    /// Measurements that arrived after their envelope was gone.
    pub fn observed_outcomes_unmatched_total(&self) -> u64 {
        self.observed_outcomes_unmatched_total
    }

    /// Rollback windows that arrived after the original measurement and were
    /// refused as replacements.
    pub fn later_actuation_measurement_retained_total(&self) -> u64 {
        self.later_actuation_measurement_retained_total
    }

    /// Expire decisions that reached their declared cycle. The pass is bounded
    /// by `MAX_PENDING_DECISIONS` and performs no ordering or global work.
    pub fn expire(&mut self, cycle: u64) -> usize {
        let mut retained = VecDeque::with_capacity(self.pending_order.len());
        let mut expired = 0;
        while let Some(id) = self.pending_order.pop_front() {
            let due = self.pending.get(&id).is_some_and(|envelope| {
                !envelope.lifecycle.is_terminal()
                    && envelope.expires_cycle > 0
                    && envelope.expires_cycle <= cycle
            });
            if !due {
                retained.push_back(id);
                continue;
            }
            if let Some(mut envelope) = self.pending.remove(&id) {
                self.retire_typed_async_poison(&envelope);
                self.pending_correlations
                    .retain(|_, pending_id| *pending_id != id);
                envelope.lifecycle = DecisionLifecycle::Expired;
                envelope.terminal_reason = "expired".to_string();
                self.expired_total = self.expired_total.saturating_add(1);
                self.archive(envelope, cycle);
                expired += 1;
            }
        }
        self.pending_order = retained;
        expired
    }

    /// A daemon restart cannot resume an in-memory syscall/async worker from
    /// the previous process. Terminal receipts that crashed before settle are
    /// archived as-is; every non-terminal proposal is explicitly abandoned as
    /// Expired so it cannot remain pending forever or receive a new process's
    /// completion by correlation accident.
    pub fn abandon_pending_on_restart(&mut self, cycle: u64) -> usize {
        let mut abandoned = 0;
        while let Some(id) = self.pending_order.pop_front() {
            let Some(mut envelope) = self.pending.remove(&id) else {
                continue;
            };
            self.retire_typed_async_poison(&envelope);
            self.pending_correlations
                .retain(|_, pending_id| *pending_id != id);
            if !envelope.lifecycle.is_terminal() {
                envelope.lifecycle = DecisionLifecycle::Expired;
                envelope.terminal_reason = "restart-abandoned".to_string();
                self.expired_total = self.expired_total.saturating_add(1);
            } else if envelope.terminal_reason.is_empty() {
                envelope.terminal_reason = "restart-settle".to_string();
            }
            self.archive(envelope, cycle);
            abandoned += 1;
        }
        self.pending_correlations.clear();
        abandoned
    }

    pub fn settle(
        &mut self,
        id: DecisionId,
        settled_cycle: u64,
    ) -> Option<ResolvedDecisionEpisode> {
        let envelope = self.pending.get(&id)?;
        if !envelope.lifecycle.is_terminal() {
            return None;
        }
        let envelope = self.pending.remove(&id)?;
        self.retire_typed_async_poison(&envelope);
        remove_pending_id(&mut self.pending_order, id);
        self.pending_correlations
            .retain(|_, pending_id| *pending_id != id);
        Some(self.archive(envelope, settled_cycle))
    }

    fn retire_typed_async_poison(&mut self, envelope: &DecisionEnvelope) {
        // Every real async-command worker completion is explicitly tagged.
        // It is rejected as orphaned if the old Pending is gone, even after
        // this zero-ID tombstone is reclaimed. Legacy/untagged ambiguous
        // channels retain their poison until restart (fail closed).
        if envelope.asynchronous_launch && envelope.empirical_conflict {
            if let Some(correlation) = envelope.ledger_correlation {
                if self.pending_correlations.get(&correlation) == Some(&DecisionId(0)) {
                    self.pending_correlations.remove(&correlation);
                }
            }
        }
    }

    fn archive(
        &mut self,
        mut envelope: DecisionEnvelope,
        settled_cycle: u64,
    ) -> ResolvedDecisionEpisode {
        envelope.revoke_unsupported_empirical();
        let id = envelope.id;
        let authority_eligible = episode_authority_eligible(&envelope);
        let episode = ResolvedDecisionEpisode {
            id,
            lifecycle: DecisionLifecycle::Settled,
            settled_cycle,
            authority_eligible,
            envelope,
        };
        push_bounded(&mut self.recent, episode.clone(), MAX_RECENT_DECISIONS);
        if episode.authority_eligible {
            push_bounded(&mut self.episodic, episode.clone(), MAX_EPISODIC_DECISIONS);
        }
        self.enqueue_learning_episode(episode.clone());
        episode
    }

    fn enqueue_learning_episode(&mut self, episode: ResolvedDecisionEpisode) {
        if episode.envelope.cognitive_context.is_none() {
            return;
        }
        // A projection that never materialized already has its terminal. It is
        // not an admission rejection and must not occupy a learning handoff.
        if let Some(context) = episode.envelope.cognitive_context.as_ref() {
            if context.materialization_id().is_some()
                && context.materialization_reason() != "materialized"
                && context.admission_id().is_none()
            {
                return;
            }
        }
        // Effect-ledger expiry is a child of the decision that applied the
        // effect. Its context is copied for lineage. Reverted, failed,
        // blocked, and no-op receipts are not a second lesson for that
        // nomination, and they do not wait on a learning join.
        if episode.envelope.hierarchy.parent.is_some() {
            return;
        }
        if self.learning_pending.len() >= MAX_LEARNING_PENDING {
            if let Some(lost) = self.learning_pending.pop_front() {
                if self.learning_pending_lost_decisions.len() >= MAX_LEARNING_PENDING {
                    self.learning_pending_lost_decisions.pop_front();
                }
                if !self.learning_pending_lost_decisions.contains(&lost.id) {
                    self.learning_pending_lost_decisions.push_back(lost.id);
                }
            }
            self.learning_pending_dropped_total =
                self.learning_pending_dropped_total.saturating_add(1);
        }
        self.learning_pending.push_back(episode);
    }

    fn allocate_id(&mut self) -> DecisionId {
        let mut occupied = HashSet::with_capacity(MAX_RESERVED_DECISION_IDS);
        occupied.extend(self.pending.keys().copied());
        occupied.extend(self.recent.iter().map(|episode| episode.id));
        occupied.extend(self.episodic.iter().map(|episode| episode.id));
        occupied.extend(self.learning_pending.iter().map(|episode| episode.id));
        occupied.extend(self.learning_pending_lost_decisions.iter().copied());
        for _ in 0..=MAX_RESERVED_DECISION_IDS {
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id == 0 {
                continue;
            }
            let id = DecisionId(self.next_id);
            if !occupied.contains(&id) {
                return id;
            }
        }
        unreachable!("the bounded ledger must leave an unused decision id");
    }

    /// A checkpoint contains several bounded materialized views of the same
    /// envelope. Reconcile them before attribution so restore never exposes one
    /// DecisionId with two different measurements. If two distinct valid
    /// measurements survived, fail closed to Censored instead of choosing one
    /// as truth after the fact.
    fn reconcile_restored_measurement_copies(&mut self, owners: &BTreeMap<DecisionId, u8>) {
        // A single DecisionId may have several independently persisted views.
        // An Applied/local claim in one view never repairs an invalid receipt
        // in another view: all copies must agree on empirical ownership.
        let acked: BTreeMap<DecisionId, LearningAckFinality> = self
            .learning_acks
            .iter()
            .cloned()
            .map(|finality| (finality.decision_id, finality))
            .collect();
        let mut truth = BTreeMap::<DecisionId, (Option<ObservedOutcome>, bool, bool)>::new();
        let mut collect = |envelope: &DecisionEnvelope| {
            let entry = truth.entry(envelope.id).or_insert((None, false, false));
            entry.2 |= envelope.empirical_closure == EmpiricalClosure::Censored;
            if let Some(outcome) = envelope.observed_outcome.as_ref() {
                match entry.0.as_ref() {
                    Some(existing) if existing != outcome => entry.1 = true,
                    None => entry.0 = Some(outcome.clone()),
                    _ => {}
                }
            }
        };
        for envelope in self.pending.values() {
            collect(envelope);
        }
        for episode in self
            .recent
            .iter()
            .chain(self.episodic.iter())
            .chain(self.learning_pending.iter())
        {
            collect(&episode.envelope);
        }

        let mut changed = false;
        let mut reconcile = |envelope: &mut DecisionEnvelope| {
            let owner_class = owners.get(&envelope.id).copied().unwrap_or(0);
            let trusted_across_copies = owner_class == 1 || owner_class == 2;
            let incoming_local =
                envelope.observed_outcome.as_ref().is_some_and(|outcome| {
                    outcome.provenance() == EvidenceProvenance::ObservedLocal
                }) || acked
                    .get(&envelope.id)
                    .and_then(|ack| ack.observed_outcome.as_ref())
                    .is_some_and(|outcome| {
                        outcome.provenance() == EvidenceProvenance::ObservedLocal
                    })
                    || truth
                        .get(&envelope.id)
                        .and_then(|(observed, _, _)| observed.as_ref())
                        .is_some_and(|outcome| {
                            outcome.provenance() == EvidenceProvenance::ObservedLocal
                        });
            if owner_class == 3 || (!trusted_across_copies && incoming_local) {
                envelope.empirical_conflict = true;
                let had_outcome = envelope.observed_outcome.take().is_some();
                let had_attribution = envelope.attributed_outcome.take().is_some();
                if had_outcome
                    || had_attribution
                    || envelope.empirical_closure != EmpiricalClosure::Censored
                {
                    changed = true;
                }
                envelope.empirical_closure = EmpiricalClosure::Censored;
                return;
            }
            if let Some(finality) = acked.get(&envelope.id) {
                match finality.observed_outcome.as_ref() {
                    Some(canonical) => {
                        if envelope.observed_outcome.as_ref() != Some(canonical) {
                            envelope.observed_outcome = Some(canonical.clone());
                            envelope.attributed_outcome = None;
                            changed = true;
                        } else if envelope
                            .attributed_outcome
                            .as_ref()
                            .is_some_and(|attributed| !attributed.matches_observed(canonical))
                        {
                            envelope.attributed_outcome = None;
                            changed = true;
                        }
                        if envelope.empirical_closure != EmpiricalClosure::Measured {
                            envelope.empirical_closure = EmpiricalClosure::Measured;
                            changed = true;
                        }
                    }
                    None => {
                        let had_outcome = envelope.observed_outcome.take().is_some();
                        let had_attribution = envelope.attributed_outcome.take().is_some();
                        if had_outcome
                            || had_attribution
                            || envelope.empirical_closure != finality.empirical_closure
                        {
                            changed = true;
                        }
                        envelope.empirical_closure = finality.empirical_closure;
                    }
                }
                return;
            }
            let Some((canonical, conflict, censored)) = truth.get(&envelope.id) else {
                return;
            };
            if *conflict {
                envelope.empirical_conflict = true;
                let had_outcome = envelope.observed_outcome.take().is_some();
                let had_attribution = envelope.attributed_outcome.take().is_some();
                if had_outcome
                    || had_attribution
                    || envelope.empirical_closure != EmpiricalClosure::Censored
                {
                    changed = true;
                }
                envelope.empirical_closure = EmpiricalClosure::Censored;
                return;
            }
            if let Some(canonical) = canonical {
                if envelope.observed_outcome.as_ref() != Some(canonical) {
                    envelope.observed_outcome = Some(canonical.clone());
                    envelope.attributed_outcome = None;
                    changed = true;
                } else if envelope
                    .attributed_outcome
                    .as_ref()
                    .is_some_and(|attributed| !attributed.matches_observed(canonical))
                {
                    envelope.attributed_outcome = None;
                    changed = true;
                }
                if envelope.empirical_closure != EmpiricalClosure::Measured {
                    envelope.empirical_closure = EmpiricalClosure::Measured;
                    changed = true;
                }
            } else if *censored {
                if envelope.attributed_outcome.take().is_some()
                    || envelope.empirical_closure != EmpiricalClosure::Censored
                {
                    changed = true;
                }
                envelope.observed_outcome = None;
                envelope.empirical_closure = EmpiricalClosure::Censored;
            }
        };
        for envelope in self.pending.values_mut() {
            reconcile(envelope);
        }
        for episode in self
            .recent
            .iter_mut()
            .chain(self.episodic.iter_mut())
            .chain(self.learning_pending.iter_mut())
        {
            reconcile(&mut episode.envelope);
        }
        // The invariant is also checked *after* ACK/canonical reconciliation,
        // not only by the earlier deserialization sanitizer.
        for envelope in self.pending.values_mut().chain(
            self.recent
                .iter_mut()
                .chain(self.episodic.iter_mut())
                .chain(self.learning_pending.iter_mut())
                .map(|episode| &mut episode.envelope),
        ) {
            if envelope.revoke_unsupported_empirical() {
                changed = true;
            }
        }
        // Normalization computed this cached authority before the raw owner
        // copies were reconciled. A contradictory local/imported receipt must
        // not retain its earlier Applied authority after empirical_conflict.
        for episode in self
            .recent
            .iter_mut()
            .chain(self.episodic.iter_mut())
            .chain(self.learning_pending.iter_mut())
        {
            let eligible = episode_authority_eligible(&episode.envelope);
            if episode.authority_eligible != eligible {
                episode.authority_eligible = eligible;
                changed = true;
            }
        }
        if changed {
            self.outcome_revision = self.outcome_revision.wrapping_add(1);
        }
    }

    /// 0 = nonreceipted, 1 = imported Applied/Reverted descriptor,
    /// 2 = local Applied/Reverted, 3 = permanently inconsistent owners.
    /// Mixed ownership *must not* carry a canonical
    /// local measurement from an imported view into a locally eligible view.
    fn restored_empirical_ownership(&self) -> BTreeMap<DecisionId, u8> {
        let mut owners = BTreeMap::new();
        // Same DecisionId must also mean the *same* target, process birth,
        // provenance and receipt. Matching only disposition/locality would
        // let a copied measurement attach to a different application's view.
        let mut stamps = BTreeMap::new();
        let mut record = |owner_id: DecisionId, envelope: &DecisionEnvelope| {
            let authority: u8 = if owner_id != envelope.id || envelope.empirical_conflict {
                3
            } else if !receipted_empirical_observation(envelope) {
                0
            } else if confirmed_local_empirical_action(envelope) {
                2
            } else {
                1
            };
            let stamp = (
                envelope.action_key.clone(),
                envelope.target.clone(),
                envelope.proposed_cycle,
                envelope.receipt.clone(),
                // The same local receipt cannot be reused to impersonate a
                // different randomized arm (or an admitted Lab holdout) on
                // another restored copy of the same DecisionId.
                envelope.ledger_correlation,
                envelope.exploration.clone(),
                envelope.canary_issuer.clone(),
                envelope.lab_issuer.clone(),
                envelope.lab_holdout_honoured,
                envelope.unified_intent.clone(),
                envelope.native_host_prediction,
            );
            let matching_identity = match stamps.get(&owner_id) {
                Some(existing) => existing == &stamp,
                None => {
                    stamps.insert(owner_id, stamp);
                    true
                }
            };
            owners
                .entry(owner_id)
                .and_modify(|consensus: &mut u8| {
                    if *consensus != authority || !matching_identity {
                        *consensus = 3;
                    }
                })
                .or_insert(authority);
        };
        for (id, envelope) in &self.pending {
            record(*id, envelope);
        }
        for episode in self
            .recent
            .iter()
            .chain(self.episodic.iter())
            .chain(self.learning_pending.iter())
        {
            record(episode.id, &episode.envelope);
        }
        owners
    }

    fn normalize_restored_state(&mut self) {
        // Capture ownership *before* rejecting ineligible episodic copies.
        // Dropping a forged Blocked/Imported copy must not silently make the
        // remaining Applied copy appear to have unanimous local authority.
        let raw_empirical_owner = self.restored_empirical_ownership();
        self.pending_execution.truncate(MAX_PENDING_EXECUTION);
        let mut restored = std::mem::take(&mut self.pending);
        let mut pending = HashMap::with_capacity(MAX_PENDING_DECISIONS);
        let mut order = VecDeque::with_capacity(MAX_PENDING_DECISIONS);
        for id in restored.keys() {
            self.next_id = self.next_id.max(id.0);
        }
        if pending_order_is_valid(&self.pending_order, &restored) {
            for id in std::mem::take(&mut self.pending_order) {
                let envelope = restored
                    .remove(&id)
                    .expect("validated pending order must reference a pending envelope");
                self.insert_restored_pending(id, envelope, &mut pending, &mut order);
            }
        } else {
            self.pending_order.clear();
            for (id, envelope) in select_reconstructed_pending(restored) {
                self.insert_restored_pending(id, envelope, &mut pending, &mut order);
            }
        }
        self.pending = pending;
        self.pending_order = order;
        // Persisted legacy indexes can point to another Pending envelope or
        // omit a competing owner. They are untrusted after recovery. Preserve
        // poison tombstones and turn every mismatch/duplicate into one rather
        // than reconstructing a positive asynchronous join from a guessed ID.
        let mut recovered_owners: HashMap<u64, DecisionId> = HashMap::new();
        for (id, envelope) in &self.pending {
            if let Some(correlation_id) = envelope.ledger_correlation.filter(|c| *c > 0) {
                recovered_owners
                    .entry(correlation_id)
                    .and_modify(|owner| {
                        if *owner != *id {
                            *owner = DecisionId(0);
                        }
                    })
                    .or_insert(*id);
            }
        }
        self.pending_correlations.retain(|correlation, id| {
            if *correlation == 0 {
                return false;
            }
            if id.0 != 0 && recovered_owners.get(correlation) != Some(id) {
                *id = DecisionId(0);
            }
            true
        });
        for (correlation, owner) in recovered_owners {
            if let Some(indexed) = self.pending_correlations.get_mut(&correlation) {
                if *indexed != owner {
                    *indexed = DecisionId(0);
                }
            } else if self.pending_correlations.len() < MAX_PENDING_DECISIONS {
                // A missing index cannot make an old in-flight action a fresh
                // terminal receipt. Keep a negative witness for this epoch.
                self.pending_correlations.insert(correlation, DecisionId(0));
            }
        }

        self.recent = normalize_episodes(std::mem::take(&mut self.recent), MAX_RECENT_DECISIONS);
        self.episodic = normalize_episodes(
            std::mem::take(&mut self.episodic)
                .into_iter()
                .filter(|episode| episode_authority_eligible(&episode.envelope))
                .collect(),
            MAX_EPISODIC_DECISIONS,
        );
        self.learning_pending =
            normalize_learning_pending(std::mem::take(&mut self.learning_pending));
        let live_learning: HashSet<_> = self
            .learning_pending
            .iter()
            .map(|episode| episode.id)
            .collect();
        let mut seen_losses = HashSet::with_capacity(self.learning_pending_lost_decisions.len());
        self.learning_pending_lost_decisions
            .retain(|id| id.0 > 0 && !live_learning.contains(id) && seen_losses.insert(*id));
        while self.learning_pending_lost_decisions.len() > MAX_LEARNING_PENDING {
            self.learning_pending_lost_decisions.pop_front();
        }
        if let Some(high_water) = self
            .learning_pending_lost_decisions
            .iter()
            .map(|id| id.0)
            .max()
        {
            self.next_id = self.next_id.max(high_water);
        }
        let live_archived: HashSet<_> = self
            .recent
            .iter()
            .chain(self.episodic.iter())
            .map(|episode| episode.id)
            .collect();
        let mut empirical_owner = self.restored_empirical_ownership();
        for (id, raw_authority) in raw_empirical_owner {
            if let Some(normalized_authority) = empirical_owner.get_mut(&id) {
                if *normalized_authority != raw_authority {
                    *normalized_authority = 3;
                }
            }
        }
        let mut seen_acked = HashSet::with_capacity(self.learning_acks.len());
        self.learning_acks.retain_mut(|finality| {
            let id = finality.decision_id;
            if id.0 == 0 || !live_archived.contains(&id) || !seen_acked.insert(id) {
                return false;
            }
            // A split-identity checkpoint has no common empirical truth,
            // even if its ACK happens to contain a nonlocal Bronze control.
            // Otherwise ACK stays Measured while all envelopes are censored.
            if empirical_owner.get(&id) == Some(&3) {
                finality.observed_outcome = None;
                finality.empirical_closure = EmpiricalClosure::Censored;
                return true;
            }
            let eligible = matches!(empirical_owner.get(&id), Some(1 | 2));
            let invalid_local = finality.observed_outcome.as_ref().is_some_and(|outcome| {
                outcome.provenance() == EvidenceProvenance::ObservedLocal && !eligible
            });
            finality.observed_outcome =
                sanitized_observed_outcome(finality.observed_outcome.take(), finality.decision_id)
                    .filter(|outcome| {
                        outcome.provenance() != EvidenceProvenance::ObservedLocal || eligible
                    });
            finality.empirical_closure = if invalid_local {
                EmpiricalClosure::Censored
            } else if finality.observed_outcome.is_some() {
                EmpiricalClosure::Measured
            } else if finality.empirical_closure == EmpiricalClosure::Censored {
                EmpiricalClosure::Censored
            } else {
                EmpiricalClosure::Pending
            };
            true
        });
        while self.learning_acks.len() > MAX_LEARNING_PENDING {
            self.learning_acks.pop_front();
        }
        self.reconcile_restored_measurement_copies(&empirical_owner);
        self.verify_restored_attributions();
        self.attribute_attached_outcomes();
    }

    /// A persisted attribution is accepted only when its retained cohort hash
    /// and every derived field independently reproduce from the original
    /// observation. Missing legacy proof is not reconstructed from a newer,
    /// potentially smaller cohort: that would manufacture confidence.
    fn verify_restored_attributions(&mut self) {
        while self.attribution_cohorts.len() > MAX_RETAINED_DECISION_IDS {
            self.attribution_cohorts.pop_first();
        }
        let proofs = &self.attribution_cohorts;
        let verify = |envelope: &mut DecisionEnvelope| {
            let Some(attributed) = envelope.attributed_outcome.as_ref() else {
                return;
            };
            let valid = envelope
                .observed_outcome
                .as_ref()
                .and_then(|observed| {
                    proofs.get(&envelope.id).map(|cohort| {
                        causal_saga_attribution::verify(observed, cohort, attributed).is_ok()
                    })
                })
                .unwrap_or(false);
            if !valid {
                envelope.attributed_outcome = None;
                envelope.empirical_conflict = true;
                envelope.empirical_closure = EmpiricalClosure::Censored;
                // Retain original measured bytes for ACK finality and
                // forensic comparison; do not trust them for new credit
                // without a valid independently replayed cohort.
            }
        };
        for envelope in self.pending.values_mut() {
            verify(envelope);
        }
        for episode in self
            .recent
            .iter_mut()
            .chain(self.episodic.iter_mut())
            .chain(self.learning_pending.iter_mut())
        {
            verify(&mut episode.envelope);
        }
        // Immutable closure captures are Copy; last-use ends the borrow.
        self.attribution_cohorts.retain(|id, _| {
            self.pending.contains_key(id)
                || self.recent.iter().any(|episode| episode.id == *id)
                || self.episodic.iter().any(|episode| episode.id == *id)
                || self
                    .learning_pending
                    .iter()
                    .any(|episode| episode.id == *id)
        });
    }

    fn insert_restored_pending(
        &mut self,
        id: DecisionId,
        envelope: DecisionEnvelope,
        pending: &mut HashMap<DecisionId, DecisionEnvelope>,
        order: &mut VecDeque<DecisionId>,
    ) {
        pending.insert(id, envelope.bounded(id));
        order.push_back(id);
    }

    fn close_without_execution(
        &mut self,
        id: DecisionId,
        lifecycle: DecisionLifecycle,
        reason: &str,
    ) -> bool {
        let Some(envelope) = self.pending.get_mut(&id) else {
            return false;
        };
        if envelope.lifecycle.is_terminal() || envelope.receipt.is_some() {
            return false;
        }
        envelope.lifecycle = lifecycle;
        envelope.terminal_reason = bounded_text(reason, MAX_REASON_CHARS);
        if envelope.revoke_unsupported_empirical() {
            self.outcome_revision = self.outcome_revision.wrapping_add(1);
        }
        true
    }
}

impl CandidateAlternative {
    pub(crate) fn bounded(mut self) -> Self {
        self.action_key = bounded_text(&self.action_key, MAX_ACTION_KEY_CHARS);
        self.target = bounded_text(&self.target, MAX_TARGET_CHARS);
        self.expected_utility = finite_unit(self.expected_utility);
        self.uncertainty = finite_unit(self.uncertainty).max(0.0);
        self
    }
}

impl PredictionRecord {
    pub(crate) fn bounded(mut self) -> Self {
        self.source = bounded_text(&self.source, MAX_SOURCE_CHARS);
        let calibration_valid = self.expected_utility.is_finite()
            && (-1.0..=1.0).contains(&self.expected_utility)
            && self.uncertainty.is_finite()
            && self.uncertainty > 0.0;
        self.expected_utility = finite_unit(self.expected_utility);
        self.uncertainty = if calibration_valid {
            finite_unit(self.uncertainty).max(0.0)
        } else {
            0.0
        };
        self.positive_probability = self
            .positive_probability
            .filter(|probability| probability.is_finite() && (0.0..=1.0).contains(probability));
        self
    }
}

impl AdviserContribution {
    pub(crate) fn bounded(mut self) -> Self {
        self.adviser = bounded_text(&self.adviser, MAX_SOURCE_CHARS);
        self.support = finite_unit(self.support);
        self.uncertainty = finite_unit(self.uncertainty).max(0.0);
        self
    }
}

impl ExecutionReceipt {
    fn bounded(mut self) -> Self {
        self.attribution = self
            .attribution
            .and_then(|attribution| match attribution.bounded() {
                ReceiptAttribution::Local { source } if source.is_empty() => None,
                attribution => Some(attribution),
            });
        self.detail = bounded_text(&self.detail, MAX_REASON_CHARS);
        self
    }
}

impl DecisionEnvelope {
    /// Historical/late windows may be useful as descriptive controls, but
    /// only an exact local Applied/Reverted receipt owns causal evidence.
    fn revoke_unsupported_empirical(&mut self) -> bool {
        if self.empirical_conflict {
            let had_observed = self.observed_outcome.take().is_some();
            let had_attributed = self.attributed_outcome.take().is_some();
            let had_native = self.native_process_response.take().is_some();
            let changed = had_observed
                || had_attributed
                || had_native
                || self.empirical_closure != EmpiricalClosure::Censored;
            self.empirical_closure = EmpiricalClosure::Censored;
            return changed;
        }
        if confirmed_local_empirical_action(self) {
            return false;
        }
        let mut changed = self.attributed_outcome.take().is_some();
        if !receipted_empirical_observation(self)
            && self
                .observed_outcome
                .as_ref()
                .is_some_and(|outcome| outcome.provenance() == EvidenceProvenance::ObservedLocal)
        {
            self.observed_outcome = None;
            self.empirical_closure = EmpiricalClosure::Censored;
            changed = true;
        }
        changed
    }

    fn bounded(mut self, id: DecisionId) -> Self {
        self.id = id;
        self.action_key = bounded_text(&self.action_key, MAX_ACTION_KEY_CHARS);
        self.target = bounded_text(&self.target, MAX_TARGET_CHARS);
        self.alternatives = self
            .alternatives
            .into_iter()
            .map(CandidateAlternative::bounded)
            .take(MAX_CANDIDATE_ALTERNATIVES)
            .collect();
        self.predictions = self
            .predictions
            .into_iter()
            .map(PredictionRecord::bounded)
            .take(MAX_PREDICTIONS)
            .collect();
        self.native_host_prediction = self
            .native_host_prediction
            .and_then(NativeHostPrediction::bounded)
            .filter(|host| host.source_cycle == self.proposed_cycle);
        self.adviser_contributions = self
            .adviser_contributions
            .into_iter()
            .map(AdviserContribution::bounded)
            .take(MAX_ADVISER_CONTRIBUTIONS)
            .collect();
        self.causal_influence = self.causal_influence.filter(|influence| influence.valid());
        self.survival_support = self
            .survival_support
            .and_then(SurvivalSupportTag::sanitized);
        self.cognitive_context = self
            .cognitive_context
            .and_then(CognitiveDecisionContext::sanitized);
        if let Some(context) = self.cognitive_context.as_ref() {
            self.unified_intent = Some(context.intent.clone());
        }
        self.terminal_reason = bounded_text(&self.terminal_reason, MAX_REASON_CHARS);
        self.terminal_attribution =
            self.terminal_attribution
                .and_then(|attribution| match attribution.bounded() {
                    ReceiptAttribution::Local { source } if source.is_empty() => None,
                    attribution => Some(attribution),
                });
        self.receipt = self.receipt.map(ExecutionReceipt::bounded);
        self.observed_outcome = sanitized_observed_outcome(self.observed_outcome, id);
        self.revoke_unsupported_empirical();
        self.attributed_outcome = self.attributed_outcome.filter(|attributed| {
            self.observed_outcome
                .as_ref()
                .is_some_and(|observed| attributed.matches_observed(observed))
        });
        self.empirical_closure = if self.observed_outcome.is_some() {
            EmpiricalClosure::Measured
        } else if self.empirical_closure == EmpiricalClosure::Censored {
            EmpiricalClosure::Censored
        } else {
            EmpiricalClosure::Pending
        };
        // Identity only, deliberately. A restored proposal copied onto another
        // decision would read as a prediction about an action it never saw, so
        // that one is dropped here. Stale or incomplete *provenance* is not
        // dropped: J4 must be able to count `provenance-incomplete` as a
        // fail-closed reason, and a record deleted here is a record it can
        // never count.
        self.janelia_shadow_proposal = self
            .janelia_shadow_proposal
            .filter(|proposal| proposal.decision_id() == id);
        // Validate against the *sanitized* receipt and unified process
        // identity, after all restore-time overrides/normalization.
        self.native_process_response = self
            .native_process_response
            .and_then(NativeProcessResponse::bounded)
            .filter(|response| response.matches_applied(&self));
        self
    }
}

/// Keep a restored measurement only if it validates and names this envelope.
///
/// Deserialisation does not go through `ObservedOutcome::measured`, so this is
/// where a hand-edited or truncated file is refused. The identity check is the
/// one that matters: an outcome copied onto another decision would read as a
/// measurement of an action that never produced it.
fn sanitized_observed_outcome(
    mut outcome: Option<ObservedOutcome>,
    id: DecisionId,
) -> Option<ObservedOutcome> {
    let outcome = outcome.as_mut()?;
    if outcome.decision_id() != id || outcome.validate().is_err() {
        return None;
    }
    outcome.timestamp_unix = outcome.post_state.timestamp_unix;
    outcome.observed_metrics.state_delta =
        WorldStateDelta::between(&outcome.pre_state, &outcome.post_state);
    outcome.external_context = ExternalContext::between(&outcome.pre_state, &outcome.post_state);
    outcome.validate().is_ok().then(|| outcome.clone())
}

fn bounded_text(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn deserialize_source<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    struct BoundedSourceVisitor;

    impl Visitor<'_> for BoundedSourceVisitor {
        type Value = String;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a bounded decision source string")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(bounded_text(value, MAX_SOURCE_CHARS))
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(bounded_text(&value, MAX_SOURCE_CHARS))
        }
    }

    deserializer.deserialize_string(BoundedSourceVisitor)
}

fn deserialize_action_key<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_checked_text(deserializer, MAX_ACTION_KEY_CHARS, "candidate action key")
}

fn deserialize_target<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_checked_text(deserializer, MAX_TARGET_CHARS, "candidate target")
}

fn deserialize_checked_text<'de, D>(
    deserializer: D,
    max_chars: usize,
    description: &'static str,
) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    struct CheckedTextVisitor {
        max_chars: usize,
        description: &'static str,
    }

    impl Visitor<'_> for CheckedTextVisitor {
        type Value = String;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "{} of at most {} characters",
                self.description, self.max_chars
            )
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if value.chars().nth(self.max_chars).is_some() {
                return Err(E::invalid_length(self.max_chars + 1, &self));
            }
            Ok(value.to_string())
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if value.chars().nth(self.max_chars).is_some() {
                return Err(E::invalid_length(self.max_chars + 1, &self));
            }
            Ok(value)
        }
    }

    deserializer.deserialize_str(CheckedTextVisitor {
        max_chars,
        description,
    })
}

fn serialize_action_key<S>(value: &str, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serialize_checked_text(
        value,
        serializer,
        MAX_ACTION_KEY_CHARS,
        "candidate action key",
    )
}

fn serialize_target<S>(value: &str, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serialize_checked_text(value, serializer, MAX_TARGET_CHARS, "candidate target")
}

fn serialize_checked_text<S>(
    value: &str,
    serializer: S,
    max_chars: usize,
    description: &'static str,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if value.chars().nth(max_chars).is_some() {
        return Err(serde::ser::Error::custom(format_args!(
            "{description} exceeds {max_chars} characters"
        )));
    }
    serializer.serialize_str(value)
}

fn finite_unit(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn remove_pending_id(order: &mut VecDeque<DecisionId>, id: DecisionId) {
    if let Some(index) = order.iter().position(|candidate| *candidate == id) {
        order.remove(index);
    }
}

fn push_bounded<T>(queue: &mut VecDeque<T>, value: T, limit: usize) {
    if queue.len() >= limit {
        queue.pop_front();
    }
    queue.push_back(value);
}

fn pending_order_is_valid(
    order: &VecDeque<DecisionId>,
    pending: &HashMap<DecisionId, DecisionEnvelope>,
) -> bool {
    if order.len() != pending.len() || order.len() > MAX_PENDING_DECISIONS {
        return false;
    }
    let mut seen = HashSet::with_capacity(order.len());
    order
        .iter()
        .all(|id| pending.contains_key(id) && seen.insert(*id))
}

struct RestoredPending {
    id: DecisionId,
    envelope: DecisionEnvelope,
}

impl PartialEq for RestoredPending {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.envelope.proposed_cycle == other.envelope.proposed_cycle
    }
}

impl Eq for RestoredPending {}

impl PartialOrd for RestoredPending {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RestoredPending {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.envelope
            .proposed_cycle
            .cmp(&other.envelope.proposed_cycle)
            .then_with(|| self.id.cmp(&other.id))
    }
}

fn select_reconstructed_pending(
    pending: HashMap<DecisionId, DecisionEnvelope>,
) -> Vec<(DecisionId, DecisionEnvelope)> {
    let mut selected = BinaryHeap::with_capacity(MAX_PENDING_DECISIONS + 1);
    for (id, envelope) in pending {
        selected.push(Reverse(RestoredPending { id, envelope }));
        if selected.len() > MAX_PENDING_DECISIONS {
            selected.pop();
        }
    }
    let mut reconstructed: Vec<_> = selected
        .into_iter()
        .map(|Reverse(candidate)| (candidate.id, candidate.envelope))
        .collect();
    reconstructed.sort_by(|(left_id, left), (right_id, right)| {
        left.proposed_cycle
            .cmp(&right.proposed_cycle)
            .then_with(|| left_id.cmp(right_id))
    });
    reconstructed
}

fn normalize_episodes(
    episodes: VecDeque<ResolvedDecisionEpisode>,
    limit: usize,
) -> VecDeque<ResolvedDecisionEpisode> {
    let mut normalized = VecDeque::with_capacity(limit);
    for mut episode in episodes {
        episode.envelope = episode.envelope.bounded(episode.id);
        episode.authority_eligible = episode_authority_eligible(&episode.envelope);
        if normalized.len() >= limit {
            normalized.pop_front();
        }
        normalized.push_back(episode);
    }
    normalized
}

fn normalize_learning_pending(
    episodes: VecDeque<ResolvedDecisionEpisode>,
) -> VecDeque<ResolvedDecisionEpisode> {
    let mut normalized: VecDeque<ResolvedDecisionEpisode> =
        VecDeque::with_capacity(MAX_LEARNING_PENDING);
    for mut episode in episodes {
        episode.envelope = episode.envelope.bounded(episode.id);
        if episode.id.0 == 0
            || episode.envelope.cognitive_context.is_none()
            || normalized.iter().any(|existing| existing.id == episode.id)
        {
            continue;
        }
        episode.authority_eligible = episode_authority_eligible(&episode.envelope);
        if normalized.len() >= MAX_LEARNING_PENDING {
            normalized.pop_front();
        }
        normalized.push_back(episode);
    }
    normalized
}

fn target_pid_identity(target: &str) -> Option<u32> {
    let marker = target.find("pid:")? + 4;
    let digits: String = target[marker..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    (!digits.is_empty())
        .then(|| digits.parse::<u32>().ok())
        .flatten()
}

fn learning_episode_ready(episode: &ResolvedDecisionEpisode, _cycle: u64) -> bool {
    let empirical_ready = || match episode.envelope.empirical_closure {
        EmpiricalClosure::Measured => {
            episode.envelope.observed_outcome.is_some()
                && episode.envelope.attributed_outcome.is_some()
        }
        EmpiricalClosure::Censored => true,
        EmpiricalClosure::Pending => false,
    };
    match episode.envelope.lifecycle {
        // Descriptive/imported/unattributed Applies never receive Apollo's
        // causal result. They can be ACKed as no-effect handoffs; waiting for
        // an attribution that is forbidden would orphan their learning outbox.
        DecisionLifecycle::Applied if !confirmed_local_empirical_action(&episode.envelope) => true,
        DecisionLifecycle::Applied => empirical_ready(),
        // A successful EffectLedger rollback is a second intervention, not a
        // gate outcome about the original action. When it carries local receipt
        // provenance TelemetryMedallion opens a Recovery window for it, so the
        // learning outbox must obey the same measured/censored closure contract
        // as Applied instead of ACKing the syscall immediately.
        DecisionLifecycle::Reverted if confirmed_local_empirical_action(&episode.envelope) => {
            empirical_ready()
        }
        DecisionLifecycle::Rejected
        | DecisionLifecycle::Vetoed
        | DecisionLifecycle::Blocked
        | DecisionLifecycle::Failed
        | DecisionLifecycle::NoOp
        | DecisionLifecycle::Reverted
        | DecisionLifecycle::Expired => true,
        DecisionLifecycle::Proposed | DecisionLifecycle::Executing | DecisionLifecycle::Settled => {
            false
        }
    }
}

fn episode_authority_eligible(envelope: &DecisionEnvelope) -> bool {
    !envelope.empirical_conflict
        && envelope.lifecycle == DecisionLifecycle::Applied
        && envelope.receipt.as_ref().is_some_and(|receipt| {
            receipt.disposition == ExecutionDisposition::Applied
                && receipt
                    .attribution
                    .as_ref()
                    .is_some_and(ReceiptAttribution::grants_local_authority)
        })
        && envelope
            .exploration
            .as_ref()
            .is_none_or(ExplorationMetadata::clean_treatment)
}

/// One source of empirical action ownership for live, replay and restart.
/// This intentionally includes *local Reverted* recovery but not Blocked
/// control, NoOp, Failed, proposed, imported or contaminated experiments.
fn receipted_empirical_observation(envelope: &DecisionEnvelope) -> bool {
    !envelope.empirical_conflict
        && envelope.receipt.as_ref().is_some_and(|receipt| {
            matches!(
                (envelope.lifecycle, receipt.disposition),
                (DecisionLifecycle::Applied, ExecutionDisposition::Applied)
                    | (DecisionLifecycle::Reverted, ExecutionDisposition::Reverted)
            ) && receipt.attribution.is_some()
        })
        && envelope
            .exploration
            .as_ref()
            .is_none_or(ExplorationMetadata::clean_treatment)
}

/// Local receipt is the extra permission needed for *causal attribution*.
/// Imported-but-receipted external actions are only conservative confounders.
fn confirmed_local_empirical_action(envelope: &DecisionEnvelope) -> bool {
    receipted_empirical_observation(envelope)
        && envelope
            .receipt
            .as_ref()
            .and_then(|receipt| receipt.attribution.as_ref())
            .is_some_and(ReceiptAttribution::grants_local_authority)
}

const SAGA_LEDGER_FILE: &str = "decision-ledger.apcb";
const SAGA_LEDGER_DOMAIN: &str = "apollo-decision-ledger-v1";
const MAX_VERIFIED_LEDGER_PROOFS: usize = 8;

/// Costo de la última persistencia Saga. No autoriza ni omite verificación.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SagaPersistCost {
    pub normalize_ns: u64,
    pub encode_ns: u64,
    pub verify_ns: u64,
    pub disk_auth_ns: u64,
    pub hmac_ns: u64,
    pub write_sync_ns: u64,
    pub body_bytes: u64,
    pub reused_proof: bool,
    pub rewrote: bool,
}

struct VerifiedSagaProof {
    directory: std::path::PathBuf,
    key: super::causal_saga::Digest,
    body: Vec<u8>,
}

fn saga_proof_cache() -> &'static Mutex<Vec<VerifiedSagaProof>> {
    static CACHE: OnceLock<Mutex<Vec<VerifiedSagaProof>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn last_saga_persist_slot() -> &'static Mutex<SagaPersistCost> {
    static LAST: OnceLock<Mutex<SagaPersistCost>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(SagaPersistCost::default()))
}

pub fn last_saga_persist_cost() -> SagaPersistCost {
    *last_saga_persist_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn store_saga_persist_cost(cost: SagaPersistCost) {
    *last_saga_persist_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = cost;
}

fn elapsed_ns(started: Instant) -> u64 {
    started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

fn cached_proof_matches(
    directory: &std::path::Path,
    key: &super::causal_saga::Digest,
    body: &[u8],
) -> bool {
    let cache = saga_proof_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.iter().any(|proof| {
        proof.directory == directory && proof.key == *key && proof.body.as_slice() == body
    })
}

fn remember_verified_proof(
    directory: &std::path::Path,
    key: &super::causal_saga::Digest,
    body: &[u8],
) {
    let mut cache = saga_proof_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = cache.iter_mut().find(|proof| proof.directory == directory) {
        existing.key = *key;
        existing.body = body.to_vec();
        return;
    }
    if cache.len() >= MAX_VERIFIED_LEDGER_PROOFS {
        cache.remove(0);
    }
    cache.push(VerifiedSagaProof {
        directory: directory.to_path_buf(),
        key: *key,
        body: body.to_vec(),
    });
}

fn forget_verified_proof(directory: &std::path::Path) {
    let mut cache = saga_proof_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.retain(|proof| proof.directory != directory);
}

/// El archivo durable autentica el mismo cuerpo que la prueba en memoria.
/// Un archivo ausente, histórico o alterado no reutiliza la prueba.
fn durable_ledger_matches(
    directory: &std::path::Path,
    key: &super::causal_saga::Digest,
    body: &[u8],
) -> bool {
    let target = directory.join(SAGA_LEDGER_FILE);
    let Ok(bytes) = std::fs::read(&target) else {
        return false;
    };
    if bytes.first() == Some(&b'{') || bytes.len() < 32 {
        return false;
    }
    let (stored, tag) = bytes.split_at(bytes.len() - 32);
    stored == body && super::causal_saga::hmac(key, stored).as_slice() == tag
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SagaLedgerFrame {
    domain: String,
    ledger: DecisionLedger,
}

fn saga_ledger_directory_ok(directory: &std::path::Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unsafe saga ledger directory",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        if !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unsafe saga ledger directory",
            ));
        }
    }
    Ok(())
}

/// Persist the DecisionLedger that Outcome publication consumes.
/// HMAC authenticates the local APCB frame. It is not rollback-resistant
/// external authority.
///
/// Proof reuse is allowed only when the newly encoded canonical body is
/// identical to a body that already passed the typed decode round-trip, and
/// the durable file still authenticates those exact bytes. Any delta takes
/// the full verification path. Reuse does not publish knowledge or grant
/// execution authority.
pub fn persist_saga_ledger(
    directory: &std::path::Path,
    ledger: &DecisionLedger,
    key: &super::causal_saga::Digest,
) -> std::io::Result<()> {
    saga_ledger_directory_ok(directory)?;
    let mut cost = SagaPersistCost::default();
    // Decode always runs restore normalization. Persist the fixed point of that
    // normalization so a live ledger that has attached a measurement but has
    // not yet attributed it can still be conserved. Normalization may complete
    // attribution; it must not be skipped, and Silver stays Silver.
    let normalize_started = Instant::now();
    let mut canonical = ledger.clone();
    canonical.normalize_restored_state();
    let frame = SagaLedgerFrame {
        domain: SAGA_LEDGER_DOMAIN.to_string(),
        ledger: canonical,
    };
    cost.normalize_ns = elapsed_ns(normalize_started);
    let encode_started = Instant::now();
    let body = super::canonical_binary::encode(&frame)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    cost.encode_ns = elapsed_ns(encode_started);
    cost.body_bytes = body.len() as u64;

    let disk_started = Instant::now();
    let disk_matches = durable_ledger_matches(directory, key, &body);
    cost.disk_auth_ns = elapsed_ns(disk_started);
    if disk_matches && cached_proof_matches(directory, key, &body) {
        cost.reused_proof = true;
        cost.rewrote = false;
        store_saga_persist_cost(cost);
        return Ok(());
    }

    let verify_started = Instant::now();
    let verified = match super::canonical_binary_decode::decode::<SagaLedgerFrame>(&body) {
        Ok(decoded) if decoded.domain == SAGA_LEDGER_DOMAIN => Ok(()),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "saga ledger domain rejected",
        )),
        Err(error) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
    };
    cost.verify_ns = elapsed_ns(verify_started);
    if let Err(error) = verified {
        forget_verified_proof(directory);
        store_saga_persist_cost(cost);
        return Err(error);
    }

    let hmac_started = Instant::now();
    let mut bytes = body.clone();
    bytes.extend_from_slice(&super::causal_saga::hmac(key, &body));
    cost.hmac_ns = elapsed_ns(hmac_started);
    let write_started = Instant::now();
    let target = directory.join(SAGA_LEDGER_FILE);
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    use std::io::Write;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(&target).map_err(|error| error.error)?;
    std::fs::File::open(directory)?.sync_all()?;
    cost.write_sync_ns = elapsed_ns(write_started);
    cost.rewrote = true;
    remember_verified_proof(directory, key, &body);
    store_saga_persist_cost(cost);
    Ok(())
}

/// Load the saga DecisionLedger. Historic JSON is rejected and never recertified.
pub fn load_saga_ledger(
    directory: &std::path::Path,
    key: &super::causal_saga::Digest,
) -> std::io::Result<Option<DecisionLedger>> {
    saga_ledger_directory_ok(directory)?;
    let target = directory.join(SAGA_LEDGER_FILE);
    let bytes = match std::fs::read(&target) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if bytes.first() == Some(&b'{') || bytes.len() < 32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "historic JSON decision ledger is not saga authority",
        ));
    }
    let (body, tag) = bytes.split_at(bytes.len() - 32);
    if super::causal_saga::hmac(key, body).as_slice() != tag {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "saga ledger authentication failed",
        ));
    }
    let frame = super::canonical_binary_decode::decode::<SagaLedgerFrame>(body)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    if frame.domain != SAGA_LEDGER_DOMAIN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unknown saga ledger domain",
        ));
    }
    Ok(Some(frame.ledger))
}

#[cfg(test)]
mod tests {
    use super::{
        coordinated_action_event, last_saga_persist_cost, load_saga_ledger, persist_saga_ledger,
        sanitized_observed_outcome, select_reconstructed_pending, ActuatorDecisionEvent,
        ActuatorDecisionOutcome, AdviserContribution, BinaryPredictionTarget, CandidateAlternative,
        CycleDecisionEvents, DecisionEnvelope, DecisionId, DecisionLedger, DecisionLifecycle,
        DecisionProposal, EmpiricalClosure, ExecutionDisposition, ExecutionReceipt,
        MeasurementWindow, NativeHostPrediction, NativeProcessResponse, ObservedOutcome,
        PredictionRecord, ReceiptAttribution, ResolvedDecisionEpisode, ReversionReason,
        SurvivalSupportTag, TelemetryOutcomeSample, MAX_ADVISER_CONTRIBUTIONS,
        MAX_CANDIDATE_ALTERNATIVES, MAX_CYCLE_DECISION_EVENTS, MAX_PENDING_DECISIONS,
        MAX_PREDICTIONS, MAX_RECENT_DECISIONS, SAGA_LEDGER_FILE,
    };
    use crate::engine::credit_assignment::{attribute, AttributionConfidence};
    use crate::engine::exploration_scheduler::{
        ActionClass, ExplorationArm, ExplorationContext, ExplorationOrigin, HardwareIdentity,
        ProbeCorrelation,
    };
    use crate::engine::lab_pair_proof::LabArmIssue;
    use crate::engine::microexperiment_lab::{
        ArmKind, LabPhase, MicroexperimentLab, PairCandidate, PairGates,
    };
    use crate::engine::survival_evolution::SafeActionClass;
    use crate::engine::telemetry_medallion::{
        ActuatorFamily, ActuatorObjective, EvidenceProvenance, EvidenceTier,
        TelemetryContextSummary, WorldStateDelta,
    };

    #[test]
    fn native_process_response_attaches_only_to_original_locally_applied_decision() {
        let host = NativeHostPrediction {
            daemon_epoch: 77,
            source_cycle: 15,
            capability_revision: 3,
            workload_id: 64,
            observed_cpu_fraction: 0.75,
            ..NativeHostPrediction::default()
        };
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        for (pid, outcome) in [
            (123, ActuatorDecisionOutcome::Applied),
            (124, ActuatorDecisionOutcome::Blocked),
        ] {
            let action = crate::engine::types::RootAction::BoostProcess {
                pid,
                name: "Editor".to_string(),
                reason: "native-response-test".to_string(),
                decision_reason: crate::engine::audit_types::DecisionReason::CausalInference,
                start_sec: 1024,
                start_usec: 12,
            };
            let mut event = crate::engine::execute_actions::decision_event_for_root_action_from(
                &action,
                outcome,
                "actuation-broker",
                "actual result".to_string(),
            )
            .with_native_host_prediction(host);
            event.set_cycle(15);
            events.push(event);
        }
        let resolved = ledger.ingest_cycle_events(&mut events);
        assert_eq!(resolved.len(), 2);
        let response = NativeProcessResponse {
            daemon_epoch: 77,
            capability_revision: 3,
            workload_id: 64,
            source_cycle: 15,
            observed_cycle: 19,
            pid: 123,
            start_sec: 1024,
            start_usec: 12,
            elapsed_ms: 5_001,
            cpu_time_delta_ns: 1_500_000_000,
            rss_before_bytes: 100_000_000,
            rss_after_bytes: 110_000_000,
        };
        let applied = resolved[0].id;
        let blocked = resolved[1].id;
        assert!(!ledger.attach_native_process_response(
            blocked,
            NativeProcessResponse {
                pid: 124,
                ..response
            },
        ));
        assert!(!ledger.attach_native_process_response(
            applied,
            NativeProcessResponse {
                pid: 124,
                ..response
            },
        ));
        assert!(!ledger.attach_native_process_response(
            applied,
            NativeProcessResponse {
                elapsed_ms: 4_999,
                ..response
            },
        ));
        assert!(!ledger.attach_native_process_response(
            applied,
            NativeProcessResponse {
                cpu_time_delta_ns: u64::MAX,
                ..response
            },
        ));
        assert!(!ledger.attach_native_process_response(
            applied,
            NativeProcessResponse {
                daemon_epoch: 80,
                ..response
            },
        ));
        assert!(ledger.attach_native_process_response(applied, response));
        assert!(ledger.attach_native_process_response(applied, response));
        assert!(!ledger.attach_native_process_response(
            applied,
            NativeProcessResponse {
                rss_after_bytes: 140_000_000,
                ..response
            },
        ));
        let applied_episode = ledger
            .recent()
            .iter()
            .find(|entry| entry.id == applied)
            .unwrap();
        assert_eq!(
            applied_episode.envelope.native_process_response,
            Some(response)
        );
        assert!(applied_episode.envelope.observed_outcome.is_none());
        assert_eq!(
            applied_episode.envelope.empirical_closure,
            EmpiricalClosure::Pending
        );

        let json = serde_json::to_vec(&ledger).unwrap();
        let restored: DecisionLedger = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            restored
                .recent()
                .iter()
                .find(|entry| entry.id == applied)
                .unwrap()
                .envelope
                .native_process_response,
            Some(response),
        );
        let mut conflicting: serde_json::Value = serde_json::from_slice(&json).unwrap();
        conflicting["recent"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["id"] == applied.0)
            .unwrap()["envelope"]["receipt"]["attribution"] = serde_json::json!("imported");
        let mut censored: DecisionLedger = serde_json::from_value(conflicting).unwrap();
        assert!(censored
            .recent()
            .iter()
            .chain(censored.episodic().iter())
            .filter(|episode| episode.id == applied)
            .all(|episode| episode.envelope.empirical_conflict
                && episode.envelope.native_process_response.is_none()));
        assert!(
            !censored.attach_native_process_response(applied, response),
            "descriptive native follow-through must not survive split ownership"
        );
        let mut forged: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let recent = forged["recent"].as_array_mut().unwrap();
        let forged_response = serde_json::to_value(NativeProcessResponse {
            pid: 999,
            ..response
        })
        .unwrap();
        let target = recent
            .iter_mut()
            .find(|entry| entry["id"] == applied.0)
            .unwrap();
        target["envelope"]["native_process_response"] = forged_response;
        let sanitized: DecisionLedger = serde_json::from_value(forged).unwrap();
        assert_eq!(
            sanitized
                .recent()
                .iter()
                .find(|entry| entry.id == applied)
                .unwrap()
                .envelope
                .native_process_response,
            None,
        );
    }

    #[test]
    fn native_host_forecast_is_bounded_and_retained_only_for_original_cycle() {
        let host = NativeHostPrediction {
            daemon_epoch: 57,
            source_cycle: 83,
            capability_revision: 6,
            workload_id: 67,
            cpu_sample_age_ms: 225,
            observed_cpu_fraction: 0.92,
            max_core_cpu_fraction: Some(1.0),
            pegged_core_fraction: Some(0.4),
            selected_cpu_forecast_5s: Some(0.95),
            descriptive_pressure_5s: Some(0.3),
        };
        let mut ledger = DecisionLedger::new();
        let first = ledger.propose(DecisionProposal {
            action_key: "boost:example".into(),
            proposed_cycle: 83,
            native_host_prediction: Some(host),
            ..DecisionProposal::default()
        });
        assert_eq!(
            ledger.pending(first).unwrap().native_host_prediction,
            Some(host)
        );
        let json = serde_json::to_string(ledger.pending(first).unwrap()).unwrap();
        let restored: DecisionEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.native_host_prediction, Some(host));
        let older: DecisionEnvelope =
            serde_json::from_str(r#"{"proposed_cycle":83,"action_key":"boost:example"}"#).unwrap();
        assert_eq!(older.native_host_prediction, None);
        let mismatch = ledger.propose(DecisionProposal {
            proposed_cycle: 84,
            native_host_prediction: Some(host),
            ..DecisionProposal::default()
        });
        assert_eq!(
            ledger.pending(mismatch).unwrap().native_host_prediction,
            None
        );
        for broken in [
            NativeHostPrediction {
                cpu_sample_age_ms: 3_001,
                ..host
            },
            NativeHostPrediction {
                observed_cpu_fraction: f64::NAN,
                ..host
            },
            NativeHostPrediction {
                max_core_cpu_fraction: Some(1.2),
                ..host
            },
            NativeHostPrediction {
                selected_cpu_forecast_5s: Some(-0.1),
                ..host
            },
            NativeHostPrediction {
                capability_revision: 0,
                ..host
            },
            NativeHostPrediction {
                daemon_epoch: 0,
                ..host
            },
        ] {
            assert!(broken.bounded().is_none());
        }
        let mut batch = CycleDecisionEvents::default();
        batch.push(ActuatorDecisionEvent::local(
            "boost:example",
            "pid:123",
            83,
            ActuatorDecisionOutcome::Blocked,
            "native-predictive-gate",
            "withheld",
        ));
        batch.push(ActuatorDecisionEvent::local(
            "freeze:example",
            "pid:124",
            83,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "applied",
        ));
        assert_eq!(batch.attach_native_host_prediction(host), 1);
        assert_eq!(
            batch.as_slice()[0].proposal.native_host_prediction,
            Some(host)
        );
        assert_eq!(batch.as_slice()[1].proposal.native_host_prediction, None);
    }

    fn valid_survival_support() -> SurvivalSupportTag {
        SurvivalSupportTag {
            installation_id: 7,
            daemon_epoch: 11,
            capability_revision: 13,
            session_revision: 17,
            generation: 19,
            strategy_id: 23,
            source_episode_id: 29,
            recurrence_episode_id: 31,
            action_class: SafeActionClass::InteractionQos,
            advised_cycle: 37,
            valid_through_cycle: 41,
            context_match_q: 8_500,
            strategy_uncertainty_q: 1_500,
        }
    }

    #[test]
    fn reversion_provenance_survives_ledger_ingestion_and_legacy_defaults() {
        let mut events = CycleDecisionEvents::default();
        let mut event = ActuatorDecisionEvent::local(
            "boost:effect_reconcile",
            "pid:42",
            2,
            ActuatorDecisionOutcome::Reverted,
            "effect-ledger-reconcile",
            "TTL release",
        );
        event.reversion_reason = ReversionReason::TtlExpired;
        event.proposal.hierarchy.parent = Some(DecisionId(17));
        events.push(event);
        let mut ledger = DecisionLedger::new();
        let resolved = ledger.ingest_cycle_events(&mut events);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].envelope.hierarchy.parent, Some(DecisionId(17)));
        let receipt = resolved[0].envelope.receipt.as_ref().unwrap();
        assert_eq!(receipt.reversion_reason, ReversionReason::TtlExpired);
        let mut legacy = serde_json::to_value(receipt).unwrap();
        legacy.as_object_mut().unwrap().remove("reversion_reason");
        assert_eq!(
            serde_json::from_value::<ExecutionReceipt>(legacy)
                .unwrap()
                .reversion_reason,
            ReversionReason::Unknown
        );
    }

    #[test]
    fn rollout_withhold_is_a_receipt_and_not_an_execution() {
        use crate::engine::actuation_metrics::ActuationMetrics;
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity, CognitiveProcessTarget,
            ExpectedOutcome, IntentRationale, OutcomeDirection, ProcessIntent, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::telemetry_medallion::ActuatorObjective;
        use crate::engine::unified_cognitive_learning::{
            GateOutcome, UnifiedLearner, UnifiedLearningState,
        };
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let context = CognitiveDecisionContext::try_new(
            identity,
            UnifiedIntent::ProcessBoost(ProcessIntent {
                target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
                rationale: IntentRationale {
                    reason: "interactive".into(),
                    decision_reason: DecisionReason::InteractiveFocus,
                },
            }),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
        )
        .unwrap();
        assert!(context.materialization_id().is_none());
        let mut events = CycleDecisionEvents::default();
        events.push(super::rollout_withheld_event(4, 1, context));

        let mut metrics = ActuationMetrics::default();
        metrics.record_cycle(4, &events);
        assert_eq!(metrics.applied, 0);
        assert_eq!(metrics.failed, 0);
        assert_eq!(metrics.blocked, 0);
        assert_eq!(metrics.cognitive_receipts.blocked, 1);

        let mut ledger = DecisionLedger::new();
        let settled = ledger.ingest_cycle_events(&mut events);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].envelope.lifecycle, DecisionLifecycle::Blocked);
        assert!(settled[0]
            .envelope
            .cognitive_context
            .as_ref()
            .is_some_and(|context| {
                context.materialization_id().is_none() && context.execution_id().is_none()
            }));
        let ready = ledger.learning_ready(4);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].gate, GateOutcome::Blocked);
        assert!(ready[0].effect.is_none());
        assert!(ready[0].rlcd_feedback.is_none());
        let mut learning = UnifiedLearningState::default();
        UnifiedLearner
            .apply(&mut learning, ready[0].clone())
            .unwrap();
        assert_eq!(learning.action_authority(), 0.5);
        assert_eq!(learning.rlcd_summary().record_count, 0);
    }

    #[test]
    fn a_shadow_apply_without_a_receipt_is_not_counted_as_withheld() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity, CognitiveProcessTarget,
            ExpectedOutcome, IntentRationale, OutcomeDirection, ProcessIntent, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::telemetry_medallion::ActuatorObjective;
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let context = CognitiveDecisionContext::try_new(
            identity,
            UnifiedIntent::ProcessBoost(ProcessIntent {
                target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
                rationale: IntentRationale {
                    reason: "interactive".into(),
                    decision_reason: DecisionReason::InteractiveFocus,
                },
            }),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
        )
        .unwrap();
        let mut events = CycleDecisionEvents::default();
        let missing = super::record_shadow_withholds(&mut events, 4, [None]);
        assert_eq!(missing.recorded, 0);
        assert_eq!(missing.unreceipted, 1);
        assert!(events.as_slice().is_empty());

        let recorded =
            super::record_shadow_withholds(&mut events, 4, [Some((1, context.clone())), None]);
        assert_eq!(recorded.recorded, 1);
        assert_eq!(recorded.unreceipted, 1);
        assert_eq!(events.len(), 1);

        while events.len() < MAX_CYCLE_DECISION_EVENTS {
            assert!(events.push(super::rollout_withheld_event(
                4,
                events.len() as u32,
                context.clone(),
            )));
        }
        assert_eq!(events.dropped_total(), 0);
        let refused = super::record_shadow_withholds(&mut events, 4, [Some((9, context))]);
        assert_eq!(refused.recorded, 0);
        assert_eq!(refused.unreceipted, 1);
        assert_eq!(events.dropped_total(), 1);
        assert_eq!(
            recorded.recorded + recorded.unreceipted,
            2,
            "every shadow Apply is either a receipt or an explicit miss"
        );
    }

    #[test]
    fn execution_failure_keeps_its_reason_and_does_not_train() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity, CognitiveProcessTarget,
            ExpectedOutcome, IntentRationale, OutcomeDirection, ProcessIntent, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::telemetry_medallion::ActuatorObjective;
        use crate::engine::unified_cognitive_learning::{
            GateOutcome, UnifiedLearner, UnifiedLearningState,
        };
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let context = CognitiveDecisionContext::try_new(
            identity,
            UnifiedIntent::ProcessBoost(ProcessIntent {
                target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
                rationale: IntentRationale {
                    reason: "interactive".into(),
                    decision_reason: DecisionReason::InteractiveFocus,
                },
            }),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
        )
        .unwrap();
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "boost:Editor",
                "Editor",
                4,
                ActuatorDecisionOutcome::Failed,
                "test-actuator",
                "process-missing",
            )
            .with_cognitive_context(context),
        );
        let mut ledger = DecisionLedger::new();
        let settled = ledger.ingest_cycle_events(&mut events);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].envelope.lifecycle, DecisionLifecycle::Failed);
        assert_eq!(settled[0].envelope.terminal_reason, "process-missing");
        let ready = ledger.learning_ready(4);
        assert_eq!(ready[0].gate, GateOutcome::Failed);
        assert_eq!(ready[0].terminal_reason, "process-missing");
        assert!(ready[0].effect.is_none());
        assert!(ready[0].rlcd_feedback.is_none());
        let mut learning = UnifiedLearningState::default();
        UnifiedLearner
            .apply(&mut learning, ready[0].clone())
            .unwrap();
        assert_eq!(learning.action_authority(), 0.5);
        assert_eq!(learning.rlcd_summary().record_count, 0);
    }

    /// The broker receipt is Applied. The objective window is +0.20. The Apollo
    /// lesson is −0.40. RLCD and the next nomination follow the lesson, and
    /// the floors stay 0.60 and 0.75.
    #[test]
    fn broker_positive_window_with_apollo_harm_caps_the_same_family() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::capability_graph::CapabilityGraph;
        use crate::engine::cognitive_contract::{
            admission_id_for, execution_id_for, ActionNomination, BoundedProbability,
            BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity, CognitiveProcessTarget,
            EvidenceOrigin, ExpectedOutcome, ExpertId, IntentRationale, NominationSource,
            OutcomeDirection, ProcessIntent, ProposalId, SignalFamily, UnifiedIntent,
        };
        use crate::engine::cognitive_generation::CognitiveGeneration;
        use crate::engine::cognitive_model::CognitiveCore;
        use crate::engine::cognitive_runtime::{
            CognitiveRequest, CognitiveRollout, CognitiveRuntime,
        };
        use crate::engine::installation_identity::InstallationId;
        use crate::engine::model_calibration::CalibrationProvenance;
        use crate::engine::rsi::GenerationId;
        use crate::engine::telemetry_medallion::{
            ActuatorEpisodeContext, ActuatorFamily, DecisionAttribution, HardwareRegime,
            ResolvedActuatorEvidence, UtilityDecomposition,
        };
        use crate::engine::unified_cognitive_heads::{
            DISRUPTIVE_APPLY_CONFIDENCE_FLOOR, DISRUPTIVE_APPLY_PROBABILITY_FLOOR,
            SOFT_APPLY_CONFIDENCE_FLOOR, SOFT_APPLY_PROBABILITY_FLOOR,
        };
        use crate::engine::unified_cognitive_learning::{
            AttributionQuality, GateOutcome, RlcdOutcomeFeedback, UnifiedLearner,
            UnifiedLearningState,
        };
        use crate::engine::unified_cognitive_state::{
            LegacyCoreSignals, RegionInput, UnifiedState, UnifiedStateInputs,
        };
        use crate::engine::world_state::WorldIdentity;
        use crate::engine::world_state::{FeatureStore, WorldStateSnapshot};

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 4,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        });
        let mut ledger = DecisionLedger::new();
        let mut learning = UnifiedLearningState::default();
        for index in 0..8_u64 {
            let opened = 10 + index * 10;
            let mut context = CognitiveDecisionContext::try_new_scored_with_proposal(
                identity,
                intent.clone(),
                BoundedSupportSet::new(),
                ExpectedOutcome {
                    objective: ActuatorObjective::Responsiveness,
                    direction: OutcomeDirection::Improve,
                    horizon_cycles: 2,
                },
                BoundedProbability::try_new(0.80).unwrap(),
                BoundedProbability::try_new(0.80).unwrap(),
                Some(ProposalId::new(identity, index as u32)),
            )
            .unwrap();
            let materialization_id = 80 + index;
            context.stamp_materialization(materialization_id, "materialized");
            let admission_id = admission_id_for(materialization_id, "admitted");
            context.stamp_admission(admission_id, "admitted");
            let crate::engine::cognitive_contract::UnifiedIntent::ProcessBoost(process) = &intent
            else {
                panic!("the measured family is a boost");
            };
            let action = crate::engine::action_types::RootAction::BoostProcess {
                pid: process.target.pid,
                name: process.target.name.clone(),
                reason: process.rationale.reason.clone(),
                decision_reason: process.rationale.decision_reason.clone(),
                start_sec: process.target.start_sec,
                start_usec: process.target.start_usec,
            };
            let mut event = crate::engine::execute_actions::decision_event_for_root_action(
                &action,
                ActuatorDecisionOutcome::Applied,
                "applied".into(),
            );
            event.set_cycle(opened);
            let mut events = CycleDecisionEvents::default();
            events.push(event.with_cognitive_context(context));
            events.stamp_execution_lineage();
            let settled = ledger.ingest_cycle_events(&mut events).remove(0);
            assert!(
                settled.envelope.action_key.starts_with("boost:"),
                "the broker constructor names the boost family, got {}",
                settled.envelope.action_key
            );
            assert_eq!(settled.envelope.lifecycle, DecisionLifecycle::Applied);
            assert!(
                ledger.learning_ready(opened).is_empty(),
                "an applied syscall is not a measured effect"
            );
            let pre = context_at(opened, 0.20);
            let post = context_at(opened + 3, 0.46);
            let outcome = ObservedOutcome::measured(
                100 + index,
                settled.id,
                TelemetryOutcomeSample::for_test(
                    &pre,
                    &post,
                    MeasurementWindow {
                        opened_cycle: opened,
                        closed_cycle: opened + 3,
                        horizon_cycles: 3,
                    },
                    0.20,
                    0.93,
                    EvidenceProvenance::ObservedLocal,
                    EvidenceTier::Gold,
                ),
            )
            .expect("both ends of the window are measurements");
            assert!(ledger.attach_observed_outcome(outcome));
            ledger.attribute_attached_outcomes();
            let mut episode = ledger
                .learning_ready(opened + 3)
                .into_iter()
                .find(|episode| episode.decision_id == settled.id)
                .expect("the measured decision is ready to learn");
            assert_eq!(episode.gate, GateOutcome::Admitted);
            assert_eq!(episode.tier, EvidenceTier::Bronze);
            assert!(
                episode.effect.as_ref().unwrap().utility_delta > 0.0,
                "the ledger effect keeps the positive objective window"
            );
            assert_eq!(episode.materialization_id, Some(materialization_id));
            assert_eq!(episode.admission_id, Some(admission_id));
            assert_eq!(
                episode.execution_id,
                Some(execution_id_for(admission_id, "applied"))
            );
            assert_eq!(episode.attribution, AttributionQuality::Local);
            let evidence = ResolvedActuatorEvidence {
                id: 500 + index,
                decision_id: Some(settled.id),
                family: ActuatorFamily::Boost,
                objective: ActuatorObjective::Responsiveness,
                action_key: "boost:Editor".to_string(),
                target: "Editor".to_string(),
                workload: "idle".to_string(),
                issued_cycle: opened,
                resolved_cycle: opened + 3,
                resolved_timestamp_unix: post.timestamp_unix,
                hardware_regime: HardwareRegime::default(),
                installation_id: InstallationId::default(),
                horizon_cycles: 2,
                tier: EvidenceTier::Gold,
                provenance: EvidenceProvenance::ObservedLocal,
                quality: 0.93,
                raw_utility_delta: 0.20,
                counterfactual_delta: 0.0,
                net_utility_delta: 0.20,
                attribution: DecisionAttribution::default(),
                calibration_provenance: CalibrationProvenance::default(),
                world_model_bellman_target: None,

                world_model_state_prediction_error: None,
                learning_details: None,
                utility: UtilityDecomposition {
                    apollo_utility: -0.40,
                    ..UtilityDecomposition::default()
                },
                perceptual_latency_improvement: 0.0,
                net_state_delta: WorldStateDelta::default(),
                context_before: ActuatorEpisodeContext {
                    valid: true,
                    memory_pressure: 0.20,
                    ..ActuatorEpisodeContext::default()
                },
                effective: true,
                confounder_count: 0,
                target_present_after: Some(true),
                gold_distill: None,
            };
            episode
                .finalize_with_actuator_evidence(&evidence, true)
                .unwrap();
            episode
                .attach_rlcd_feedback(RlcdOutcomeFeedback {
                    objective: ActuatorObjective::Responsiveness,
                    horizon_cycles: 2,
                    pressure_before: 0.20,
                    effective: evidence.effective,
                    utility: evidence.utility.apollo_utility as f32,
                    quality: 0.93,
                })
                .unwrap();
            UnifiedLearner
                .apply(&mut learning, episode)
                .expect("lineage-complete negative gold trains");
            assert!(ledger.acknowledge_learning(settled.id));
        }
        let summary = learning.rlcd_summary();
        assert_eq!(summary.harmful_observations, 8);
        assert_eq!(summary.useful_observations, 0);
        assert!(learning.action_authority() < 0.5);
        let mut nomination = ActionNomination::try_new_scored(
            identity,
            NominationSource::NativeTargeting,
            EvidenceOrigin::try_new(1, SignalFamily::Planning, ExpertId::Native, 1).unwrap(),
            intent.clone(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.20).unwrap(),
            EvidenceTier::Bronze,
        )
        .unwrap();
        assert!(learning.calibrate_nomination(&mut nomination, Some(0.20)));
        assert!(nomination.probability.get() < 0.50);
        assert!(nomination.probability.get() < SOFT_APPLY_PROBABILITY_FLOOR);
        assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
        assert_eq!(SOFT_APPLY_CONFIDENCE_FLOOR, 0.60);
        assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);
        assert_eq!(DISRUPTIVE_APPLY_CONFIDENCE_FLOOR, 0.75);

        let generation = CognitiveGeneration::new(GenerationId(1), Some(GenerationId(0)), 1)
            .with_learning(learning);
        let mut runtime =
            CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
        let world = identity.world;
        let snapshot =
            WorldStateSnapshot::new(world, 1, FeatureStore::try_new(1, vec![0.2]).unwrap())
                .unwrap();
        let capabilities =
            CapabilityGraph::try_new(world.capability_revision, "test", vec![]).unwrap();
        let state = UnifiedState::encode(
            &snapshot,
            &capabilities,
            UnifiedStateInputs {
                generation: GenerationId(1),
                workload: RegionInput::fresh(vec![0.1]),
                memory: RegionInput::fresh(vec![0.20]),
                scheduling: RegionInput::fresh(vec![0.1]),
                visual: RegionInput::fresh(vec![0.1]),
                io_network: RegionInput::fresh(vec![0.1]),
                media: RegionInput::fresh(vec![0.1]),
                energy_thermal: RegionInput::fresh(vec![0.1]),
                survival: RegionInput::fresh(vec![0.1]),
                temporal_causal: RegionInput::fresh(vec![0.1]),
                legacy: LegacyCoreSignals {
                    pressure: Some(0.20),
                    ..LegacyCoreSignals::default()
                },
                ..UnifiedStateInputs::default()
            },
        )
        .unwrap();
        let output = runtime.decide(CognitiveRequest {
            state: Some(state),
            nominations: vec![ActionNomination::try_new_scored(
                identity,
                NominationSource::NativeTargeting,
                EvidenceOrigin::try_new(2, SignalFamily::Planning, ExpertId::Native, 2).unwrap(),
                intent,
                ExpectedOutcome {
                    objective: ActuatorObjective::Responsiveness,
                    direction: OutcomeDirection::Improve,
                    horizon_cycles: 2,
                },
                BoundedProbability::try_new(0.80).unwrap(),
                BoundedProbability::try_new(0.80).unwrap(),
                BoundedProbability::try_new(0.20).unwrap(),
                EvidenceTier::Bronze,
            )
            .unwrap()],
            ..CognitiveRequest::default()
        });
        let plan = output
            .plan
            .expect("the measured family still receives a plan");
        assert!(plan.decisions.is_empty());
        assert_eq!(
            CognitiveCore::materialize_unified_report(&plan).materialized_count(),
            0
        );
        assert_eq!(output.status.apply_selected, 0);
        assert!(runtime.learning().action_authority() < 0.5);
    }

    #[test]
    fn measured_negative_lineage_survives_restart_and_still_trains_once() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            admission_id_for, execution_id_for, BoundedProbability, BoundedSupportSet,
            CognitiveDecisionContext, CognitiveIdentity, CognitiveProcessTarget, ExpectedOutcome,
            IntentRationale, OutcomeDirection, ProcessIntent, ProposalId, UnifiedIntent,
        };
        use crate::engine::installation_identity::InstallationId;
        use crate::engine::model_calibration::CalibrationProvenance;
        use crate::engine::rsi::GenerationId;
        use crate::engine::telemetry_medallion::{
            ActuatorEpisodeContext, ActuatorFamily, DecisionAttribution, HardwareRegime,
            ResolvedActuatorEvidence, UtilityDecomposition,
        };
        use crate::engine::unified_cognitive_learning::{
            GateOutcome, RlcdOutcomeFeedback, UnifiedLearner, UnifiedLearningState,
        };
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 4,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let mut context = CognitiveDecisionContext::try_new_scored_with_proposal(
            identity,
            UnifiedIntent::ProcessBoost(ProcessIntent {
                target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
                rationale: IntentRationale {
                    reason: "interactive".into(),
                    decision_reason: DecisionReason::InteractiveFocus,
                },
            }),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.80).unwrap(),
            Some(ProposalId::new(identity, 1)),
        )
        .unwrap();
        context.stamp_materialization(91, "materialized");
        let admission_id = admission_id_for(91, "admitted");
        context.stamp_admission(admission_id, "admitted");
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "boost:Editor",
                "Editor",
                10,
                ActuatorDecisionOutcome::Applied,
                "actuation-broker",
                "applied",
            )
            .with_cognitive_context(context),
        );
        events.stamp_execution_lineage();
        let mut ledger = DecisionLedger::new();
        let settled = ledger.ingest_cycle_events(&mut events).remove(0);
        let pre = context_at(10, 0.20);
        let post = context_at(13, 0.46);
        let outcome = ObservedOutcome::measured(
            140,
            settled.id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 10,
                    closed_cycle: 13,
                    horizon_cycles: 3,
                },
                -0.40,
                0.93,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Gold,
            ),
        )
        .unwrap();
        assert!(ledger.attach_observed_outcome(outcome));
        ledger.attribute_attached_outcomes();

        let encoded = serde_json::to_vec(&ledger).unwrap();
        let restored: DecisionLedger = serde_json::from_slice(&encoded).unwrap();
        let mut episode = restored
            .learning_ready(13)
            .into_iter()
            .find(|episode| episode.decision_id == settled.id)
            .expect("restart keeps the measured handoff");
        assert_eq!(episode.gate, GateOutcome::Admitted);
        assert!(episode.effect.as_ref().unwrap().utility_delta < 0.0);
        assert_eq!(episode.materialization_id, Some(91));
        assert_eq!(episode.admission_id, Some(admission_id));
        assert_eq!(
            episode.execution_id,
            Some(execution_id_for(admission_id, "applied"))
        );
        let evidence = ResolvedActuatorEvidence {
            id: 540,
            decision_id: Some(settled.id),
            family: ActuatorFamily::Boost,
            objective: ActuatorObjective::Responsiveness,
            action_key: "boost:Editor".to_string(),
            target: "Editor".to_string(),
            workload: "idle".to_string(),
            issued_cycle: 10,
            resolved_cycle: 13,
            resolved_timestamp_unix: post.timestamp_unix,
            hardware_regime: HardwareRegime::default(),
            installation_id: InstallationId::default(),
            horizon_cycles: 2,
            tier: EvidenceTier::Gold,
            provenance: EvidenceProvenance::ObservedLocal,
            quality: 0.93,
            raw_utility_delta: -0.40,
            counterfactual_delta: 0.0,
            net_utility_delta: -0.40,
            attribution: DecisionAttribution::default(),
            calibration_provenance: CalibrationProvenance::default(),
            world_model_bellman_target: None,

            world_model_state_prediction_error: None,
            learning_details: None,
            utility: UtilityDecomposition {
                apollo_utility: -0.40,
                ..UtilityDecomposition::default()
            },
            perceptual_latency_improvement: 0.0,
            net_state_delta: WorldStateDelta::default(),
            context_before: ActuatorEpisodeContext {
                valid: true,
                memory_pressure: 0.20,
                ..ActuatorEpisodeContext::default()
            },
            effective: false,
            confounder_count: 0,
            target_present_after: Some(true),
            gold_distill: None,
        };
        episode
            .finalize_with_actuator_evidence(&evidence, true)
            .unwrap();
        episode
            .attach_rlcd_feedback(RlcdOutcomeFeedback {
                objective: ActuatorObjective::Responsiveness,
                horizon_cycles: 2,
                pressure_before: 0.20,
                effective: false,
                utility: -0.40,
                quality: 0.93,
            })
            .unwrap();
        let mut learning = UnifiedLearningState::default();
        UnifiedLearner.apply(&mut learning, episode).unwrap();
        assert_eq!(learning.rlcd_summary().harmful_observations, 1);
        assert!(learning.action_authority() < 0.5);

        let mut consumed = restored;
        assert!(consumed.acknowledge_learning(settled.id));
        let again = serde_json::to_vec(&consumed).unwrap();
        let after_ack: DecisionLedger = serde_json::from_slice(&again).unwrap();
        assert!(
            after_ack.learning_ready(13).is_empty(),
            "an acknowledged measurement must not train a second time after restart"
        );
    }

    fn context_at(cycle: u64, memory_pressure: f64) -> TelemetryContextSummary {
        TelemetryContextSummary {
            cycle,
            timestamp_unix: 1_760_000_000 + cycle as i64,
            workload: "idle".to_string(),
            memory_pressure,
            fluidity_score: 1.0,
            ..TelemetryContextSummary::default()
        }
    }

    #[test]
    fn native_prediction_execution_future_host_measurement_and_ttl_undo_keep_distinct_provenance() {
        let host = NativeHostPrediction {
            daemon_epoch: 98,
            source_cycle: 10,
            capability_revision: 2,
            cpu_sample_age_ms: 200,
            observed_cpu_fraction: 0.78,
            selected_cpu_forecast_5s: Some(0.91),
            ..NativeHostPrediction::default()
        };
        let mut ledger = DecisionLedger::new();
        let mut applied = CycleDecisionEvents::default();
        applied.push(
            ActuatorDecisionEvent::local(
                "boost:Editor",
                "Editor:pid:123",
                10,
                ActuatorDecisionOutcome::Applied,
                "actuation-broker",
                "task policy and nice applied",
            )
            .with_native_host_prediction(host),
        );
        let applied_id = ledger.ingest_cycle_events(&mut applied).remove(0).id;
        let recorded = ledger
            .recent()
            .iter()
            .find(|row| row.id == applied_id)
            .unwrap();
        assert_eq!(recorded.envelope.native_host_prediction, Some(host));
        assert!(recorded.envelope.observed_outcome.is_none());
        let pre = context_at(10, 0.22);
        let post = context_at(13, 0.24);
        let future = ObservedOutcome::measured(
            181,
            applied_id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 10,
                    closed_cycle: 13,
                    horizon_cycles: 3,
                },
                -0.15,
                0.80,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Silver,
            ),
        )
        .unwrap();
        assert!(ledger.attach_observed_outcome(future));
        let measured = ledger
            .recent()
            .iter()
            .find(|row| row.id == applied_id)
            .unwrap();
        assert!(measured.envelope.observed_outcome.is_some());
        assert_eq!(measured.envelope.native_host_prediction, Some(host));

        let mut restore = CycleDecisionEvents::default();
        let mut rollback = ActuatorDecisionEvent::local(
            "boost:Editor",
            "Editor:pid:123",
            14,
            ActuatorDecisionOutcome::Reverted,
            "effect-ledger-reconcile",
            "exact-birth-checked boost TTL undo",
        );
        rollback.proposal.hierarchy.parent = Some(applied_id);
        rollback.reversion_reason = ReversionReason::TtlExpired;
        restore.push(rollback);
        let reverted = ledger.ingest_cycle_events(&mut restore).remove(0);
        assert_eq!(reverted.envelope.hierarchy.parent, Some(applied_id));
        assert_eq!(
            reverted.envelope.receipt.unwrap().reversion_reason,
            ReversionReason::TtlExpired,
        );
        assert!(ledger
            .recent()
            .iter()
            .find(|row| row.id == applied_id)
            .unwrap()
            .envelope
            .observed_outcome
            .is_some());
    }

    #[test]
    fn applied_decision_completes_its_lifecycle() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal {
            action_key: "freeze:background".to_string(),
            proposed_cycle: 10,
            expires_cycle: 20,
            ..DecisionProposal::default()
        });

        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 1,
                disposition: ExecutionDisposition::Applied,
                observed_cycle: 11,
                attribution: Some(ReceiptAttribution::local("actuation-broker")),
                ..ExecutionReceipt::default()
            },
        ));
        assert_eq!(
            ledger.pending(id).unwrap().lifecycle,
            DecisionLifecycle::Applied
        );

        let episode = ledger.settle(id, 12).unwrap();
        assert_eq!(episode.id, id);
        assert_eq!(episode.lifecycle, DecisionLifecycle::Settled);
        assert!(episode.authority_eligible);
        assert!(ledger.pending(id).is_none());
        assert_eq!(ledger.recent().len(), 1);
        assert_eq!(ledger.episodic().len(), 1);
    }

    #[test]
    fn terminal_receipt_lifecycle_and_settlement_must_agree_before_issuer_credit() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal {
            action_key: "interaction_qos:foreground@standard".into(),
            proposed_cycle: 10,
            ..DecisionProposal::default()
        });
        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 91,
                disposition: ExecutionDisposition::Applied,
                observed_cycle: 10,
                attribution: Some(ReceiptAttribution::local("acceleration-lease")),
                ..ExecutionReceipt::default()
            }
        ));
        let original = ledger.settle(id, 11).unwrap();
        assert!(original.coherent_terminal_receipt());
        assert!(super::episode_authority_eligible(&original.envelope));

        let mut wrong_lifecycle = original.clone();
        wrong_lifecycle.envelope.lifecycle = DecisionLifecycle::Blocked;
        assert!(!wrong_lifecycle.coherent_terminal_receipt());
        assert!(!super::episode_authority_eligible(
            &wrong_lifecycle.envelope
        ));

        let mut fake_revert = original.clone();
        fake_revert.envelope.receipt.as_mut().unwrap().disposition = ExecutionDisposition::Reverted;
        assert!(!fake_revert.coherent_terminal_receipt());
        assert!(!super::episode_authority_eligible(&fake_revert.envelope));

        let mut arrived_after_settlement = original.clone();
        arrived_after_settlement.settled_cycle = 9;
        assert!(!arrived_after_settlement.coherent_terminal_receipt());

        let mut envelope_mismatch = original.clone();
        envelope_mismatch.envelope.id = DecisionId(id.0 + 1);
        assert!(!envelope_mismatch.coherent_terminal_receipt());

        let mut archived_as_pending = original.clone();
        archived_as_pending.lifecycle = DecisionLifecycle::Executing;
        assert!(!archived_as_pending.coherent_terminal_receipt());

        let mut conflicted = original;
        conflicted.envelope.empirical_conflict = true;
        assert!(!conflicted.coherent_terminal_receipt());
    }

    #[test]
    fn duplicate_receipts_are_idempotent_and_counted() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal::default());
        let receipt = ExecutionReceipt {
            receipt_id: 9,
            disposition: ExecutionDisposition::Failed,
            observed_cycle: 3,
            detail: "first result".to_string(),
            ..ExecutionReceipt::default()
        };

        assert!(ledger.record_execution(id, receipt));
        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 10,
                disposition: ExecutionDisposition::Applied,
                observed_cycle: 4,
                detail: "replayed result".to_string(),
                ..ExecutionReceipt::default()
            },
        ));

        let envelope = ledger.pending(id).unwrap();
        assert_eq!(envelope.lifecycle, DecisionLifecycle::Failed);
        assert_eq!(envelope.receipt.as_ref().unwrap().receipt_id, 9);
        assert_eq!(ledger.duplicate_receipts_total(), 1);
    }

    #[test]
    fn an_applied_receipt_may_upgrade_to_reverted_on_the_same_decision() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal::default());
        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 1,
                disposition: ExecutionDisposition::Applied,
                observed_cycle: 3,
                attribution: Some(ReceiptAttribution::local("lease")),
                ..ExecutionReceipt::default()
            },
        ));
        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 2,
                disposition: ExecutionDisposition::Reverted,
                observed_cycle: 4,
                attribution: Some(ReceiptAttribution::local("lease")),
                detail: "ttl released".to_string(),
                reversion_reason: ReversionReason::TtlExpired,
            },
        ));
        let envelope = ledger.pending(id).unwrap();
        assert_eq!(envelope.lifecycle, DecisionLifecycle::Reverted);
        assert_eq!(
            envelope.receipt.as_ref().unwrap().disposition,
            ExecutionDisposition::Reverted
        );
        assert_eq!(ledger.duplicate_receipts_total(), 0);
    }

    #[test]
    fn admitted_apply_has_no_execution_lineage_until_the_buffer_is_stamped() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            admission_id_for, execution_id_for, BoundedSupportSet, CognitiveDecisionContext,
            CognitiveIdentity, CognitiveProcessTarget, ExpectedOutcome, IntentRationale,
            OutcomeDirection, ProcessIntent, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
        use crate::engine::unified_cognitive_learning::{
            AttributionQuality, LearningEpisode, MeasuredEffect, RlcdOutcomeFeedback,
            UnifiedLearner, UnifiedLearningState,
        };
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        });
        let admitted = |sequence: u32| {
            let mut context = CognitiveDecisionContext::try_new(
                identity,
                intent.clone(),
                BoundedSupportSet::new(),
                ExpectedOutcome {
                    objective: ActuatorObjective::Responsiveness,
                    direction: OutcomeDirection::Improve,
                    horizon_cycles: 2,
                },
            )
            .unwrap();
            context.stamp_materialization(40 + u64::from(sequence), "materialized");
            let materialization_id = context.materialization_id().unwrap();
            context.stamp_admission(admission_id_for(materialization_id, "admitted"), "admitted");
            context
        };
        let applied = |context: CognitiveDecisionContext, cycle: u64| {
            ActuatorDecisionEvent::local(
                "boost:editor",
                "Editor:pid:7",
                cycle,
                ActuatorDecisionOutcome::Applied,
                "side-bridge",
                "applied",
            )
            .with_cognitive_context(context)
        };

        let mut ledger = DecisionLedger::new();
        let mut bare = CycleDecisionEvents::default();
        bare.push(applied(admitted(1), 3));
        let settled = ledger.ingest_cycle_events(&mut bare).remove(0);
        assert!(settled
            .envelope
            .cognitive_context
            .as_ref()
            .unwrap()
            .execution_id()
            .is_none());
        let mut untrained = LearningEpisode::from_resolved(
            identity,
            intent.clone(),
            BoundedSupportSet::new(),
            &settled,
        )
        .unwrap();
        untrained.tier = EvidenceTier::Gold;
        untrained.attribution = AttributionQuality::Local;
        untrained.effect = Some(MeasuredEffect {
            utility_delta: 0.20,
            confidence: 0.90,
        });
        untrained.rlcd_feedback = Some(RlcdOutcomeFeedback {
            objective: ActuatorObjective::Responsiveness,
            horizon_cycles: 2,
            pressure_before: 0.20,
            effective: true,
            utility: 0.20,
            quality: 0.90,
        });
        let mut learning = UnifiedLearningState::default();
        assert_eq!(
            UnifiedLearner.apply(&mut learning, untrained).unwrap_err(),
            "actuator learning requires materialization, admission, and execution lineage"
        );
        assert_eq!(learning.action_authority(), 0.5);
        assert_eq!(learning.rlcd_summary().useful_observations, 0);

        let mut stamped = CycleDecisionEvents::default();
        let context = admitted(2);
        let admission_id = context.admission_id().unwrap();
        stamped.push(applied(context, 4));
        let mut blocked = CycleDecisionEvents::default();
        blocked.push(
            ActuatorDecisionEvent::local(
                "boost:editor",
                "Editor:pid:7",
                4,
                ActuatorDecisionOutcome::Blocked,
                "admission",
                "admission-unattributed",
            )
            .with_cognitive_context(admitted(3)),
        );
        stamped.stamp_execution_lineage();
        blocked.stamp_execution_lineage();
        let trained = ledger.ingest_cycle_events(&mut stamped).remove(0);
        let execution_id = trained
            .envelope
            .cognitive_context
            .as_ref()
            .unwrap()
            .execution_id()
            .unwrap();
        assert_eq!(execution_id, execution_id_for(admission_id, "applied"));
        assert_eq!(
            trained
                .envelope
                .cognitive_context
                .as_ref()
                .unwrap()
                .execution_result(),
            "applied"
        );
        let refused = ledger.ingest_cycle_events(&mut blocked).remove(0);
        assert!(refused
            .envelope
            .cognitive_context
            .as_ref()
            .unwrap()
            .execution_id()
            .is_none());
        let mut episode =
            LearningEpisode::from_resolved(identity, intent, BoundedSupportSet::new(), &trained)
                .unwrap();
        episode.tier = EvidenceTier::Gold;
        episode.attribution = AttributionQuality::Local;
        episode.effect = Some(MeasuredEffect {
            utility_delta: 0.20,
            confidence: 0.90,
        });
        episode.rlcd_feedback = Some(RlcdOutcomeFeedback {
            objective: ActuatorObjective::Responsiveness,
            horizon_cycles: 2,
            pressure_before: 0.20,
            effective: true,
            utility: 0.20,
            quality: 0.90,
        });
        UnifiedLearner.apply(&mut learning, episode).unwrap();
        assert_eq!(learning.rlcd_summary().useful_observations, 1);
        assert_eq!(learning.action_authority(), 0.5);
    }

    #[test]
    fn a_measured_window_reaches_the_applied_candidate_and_stays_bronze() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            admission_id_for, BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity,
            CognitiveProcessTarget, ExpectedOutcome, IntentRationale, OutcomeDirection,
            ProcessIntent, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::telemetry_medallion::{
            EvidenceProvenance, EvidenceTier, TelemetryContextSummary, TelemetryOutcomeSample,
        };
        use crate::engine::unified_cognitive_learning::{UnifiedLearner, UnifiedLearningState};
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        });
        let mut context = CognitiveDecisionContext::try_new(
            identity,
            intent,
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: crate::engine::telemetry_medallion::ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
        )
        .unwrap();
        context.stamp_materialization(91, "materialized");
        let materialization_id = context.materialization_id().unwrap();
        context.stamp_admission(admission_id_for(materialization_id, "admitted"), "admitted");
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "boost:editor",
                "Editor:pid:7",
                4,
                ActuatorDecisionOutcome::Applied,
                "actuation-broker",
                "applied",
            )
            .with_cognitive_context(context),
        );
        events.stamp_execution_lineage();
        let mut ledger = DecisionLedger::new();
        let settled = ledger.ingest_cycle_events(&mut events).remove(0);
        assert!(ledger.learning_ready(4).is_empty());

        let pre = TelemetryContextSummary {
            cycle: 4,
            timestamp_unix: 1_760_000_004,
            workload: "idle".to_string(),
            memory_pressure: 0.40,
            fluidity_score: 0.90,
            ..TelemetryContextSummary::default()
        };
        let post = TelemetryContextSummary {
            cycle: 7,
            timestamp_unix: 1_760_000_007,
            workload: "idle".to_string(),
            memory_pressure: 0.30,
            fluidity_score: 0.90,
            ..TelemetryContextSummary::default()
        };
        let outcome = ObservedOutcome::measured(
            7,
            settled.id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 4,
                    closed_cycle: 7,
                    horizon_cycles: 3,
                },
                0.20,
                0.93,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Gold,
            ),
        )
        .expect("measured window");
        assert!(ledger.attach_observed_outcome(outcome));
        ledger.attribute_attached_outcomes();
        let original = ledger.learning_pending.back().unwrap().clone();
        assert!(original.empirical_intervention_eligible());
        for case in 0..7 {
            let mut bad = original.clone();
            match case {
                0 => bad.envelope.id = DecisionId(original.id.0 + 1),
                1 => {
                    bad.settled_cycle =
                        original.envelope.receipt.as_ref().unwrap().observed_cycle - 1
                }
                2 => bad.lifecycle = DecisionLifecycle::Executing,
                3 => bad.envelope.lifecycle = DecisionLifecycle::Failed,
                4 => {
                    bad.envelope.receipt.as_mut().unwrap().disposition =
                        ExecutionDisposition::Reverted
                }
                5 => bad.envelope.empirical_conflict = true,
                _ => bad.envelope.receipt.as_mut().unwrap().receipt_id = 0,
            }
            assert!(!bad.empirical_intervention_eligible());
            let descriptive = bad.to_unified_learning_episode().unwrap();
            assert_eq!(
                descriptive.attribution,
                crate::engine::unified_cognitive_learning::AttributionQuality::ImportedOrUnknown
            );
            assert!(descriptive.effect.is_none(), "forged case {case}");
            assert_eq!(
                descriptive.gate,
                crate::engine::unified_cognitive_learning::GateOutcome::Failed,
                "an impossible Applied terminal cannot train an admitted actuator gate"
            );
        }
        let mut ready = ledger.learning_ready(7);
        assert_eq!(ready.len(), 1);
        let episode = ready.remove(0);
        assert_eq!(episode.materialization_id, Some(materialization_id));
        assert!(episode.admission_id.is_some());
        assert_eq!(episode.execution_result, "applied");
        assert!(episode.execution_id.is_some());
        assert_eq!(episode.tier, EvidenceTier::Bronze);
        assert!(episode.effect.is_some());
        let mut learning = UnifiedLearningState::default();
        UnifiedLearner.apply(&mut learning, episode).unwrap();
        assert_eq!(learning.rlcd_summary().useful_observations, 0);
        assert_eq!(learning.action_authority(), 0.5);
    }

    #[test]
    fn a_materialization_terminal_does_not_enter_the_learning_handoff() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            admission_id_for, BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity,
            CognitiveProcessTarget, ExpectedOutcome, IntentRationale, OutcomeDirection,
            ProcessIntent, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        });
        let expected = ExpectedOutcome {
            objective: crate::engine::telemetry_medallion::ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        };
        let mut expired = CognitiveDecisionContext::try_new(
            identity,
            intent.clone(),
            BoundedSupportSet::new(),
            expected.clone(),
        )
        .unwrap();
        expired.stamp_materialization(91, "expired");
        let mut blocked =
            CognitiveDecisionContext::try_new(identity, intent, BoundedSupportSet::new(), expected)
                .unwrap();
        blocked.stamp_materialization(92, "materialized");
        blocked.stamp_admission(admission_id_for(92, "not-a-known-gate"), "not-a-known-gate");
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "unified:materialization",
                "cognitive-core",
                4,
                ActuatorDecisionOutcome::Rejected,
                "materialization",
                "expired",
            )
            .with_cognitive_context(expired),
        );
        events.push(
            ActuatorDecisionEvent::local(
                "boost:editor",
                "Editor:pid:7",
                4,
                ActuatorDecisionOutcome::Blocked,
                "admission",
                "not-a-known-gate",
            )
            .with_cognitive_context(blocked),
        );
        let mut ledger = DecisionLedger::new();
        ledger.ingest_cycle_events(&mut events);
        let ready = ledger.learning_ready(4);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].materialization_id, Some(92));
        assert!(ready[0].admission_id.is_some());
        assert!(ready[0].execution_id.is_none());
        assert_eq!(ledger.learning_pending_len(), 1);
    }

    #[test]
    fn pending_execution_survives_restore_and_restart_expires_it_without_an_effect() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity, CognitiveProcessTarget,
            ExpectedOutcome, IntentRationale, OutcomeDirection, ProcessIntent, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let cognitive_context = CognitiveDecisionContext::try_new(
            identity,
            UnifiedIntent::ProcessBoost(ProcessIntent {
                target: CognitiveProcessTarget::try_new(77, "Editor".into(), 8, 0).unwrap(),
                rationale: IntentRationale {
                    reason: "queued".into(),
                    decision_reason: DecisionReason::InteractiveFocus,
                },
            }),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
        )
        .unwrap();
        let mut ledger = DecisionLedger::new();
        ledger.replace_pending_execution(std::iter::once(cognitive_context));
        assert_eq!(ledger.pending_execution_len(), 1);
        let restored: DecisionLedger =
            serde_json::from_str(&serde_json::to_string(&ledger).unwrap()).unwrap();
        assert_eq!(restored.pending_execution_len(), 1);
        let mut ledger = restored;
        let pending = ledger.take_pending_execution();
        assert_eq!(ledger.pending_execution_len(), 0);
        assert_eq!(pending.len(), 1);
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "unified:pending-execution",
                "cognitive-core",
                0,
                ActuatorDecisionOutcome::Expired,
                "restart",
                "restart interrupted pending execution",
            )
            .with_cognitive_context(pending.into_iter().next().unwrap()),
        );
        let episodes = ledger.ingest_cycle_events(&mut events);
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].lifecycle, DecisionLifecycle::Settled);
        assert_eq!(episodes[0].envelope.lifecycle, DecisionLifecycle::Expired);
        assert!(!episodes[0].authority_eligible);
        assert!(episodes[0].envelope.observed_outcome.is_none());
        assert!(episodes[0].envelope.attributed_outcome.is_none());
        assert!(episodes[0].envelope.receipt.is_none());
        let ready = ledger.learning_ready(0);
        assert_eq!(ready.len(), 1);
        assert_eq!(
            ready[0].gate,
            crate::engine::unified_cognitive_learning::GateOutcome::Expired
        );
        assert!(ready[0].effect.is_none());
        assert!(ready[0].rlcd_feedback.is_none());
    }

    #[test]
    fn measured_reverted_intervention_becomes_local_learning_without_applied_authority() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity, CognitiveProcessTarget,
            ExpectedOutcome, IntentRationale, OutcomeDirection, ProcessIntent, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::unified_cognitive_learning::{AttributionQuality, GateOutcome};
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let cognitive_context = CognitiveDecisionContext::try_new(
            identity,
            UnifiedIntent::ProcessBoost(ProcessIntent {
                target: CognitiveProcessTarget::try_new(412, "Editor".into(), 8, 0).unwrap(),
                rationale: IntentRationale {
                    reason: "rollback-lineage".into(),
                    decision_reason: DecisionReason::InteractiveFocus,
                },
            }),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Recovery,
                direction: OutcomeDirection::Recover,
                horizon_cycles: 3,
            },
        )
        .unwrap();

        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "boost:effect_reconcile",
                "pid:412",
                20,
                ActuatorDecisionOutcome::Reverted,
                "effect-ledger-reconcile",
                "ttl released",
            )
            .with_cognitive_context(cognitive_context),
        );
        let recovery = ledger.ingest_cycle_events(&mut events).pop().unwrap();
        assert!(!recovery.authority_eligible);
        assert!(recovery.empirical_intervention_eligible());

        let pre = context(20, 0.62);
        let post = context(23, 0.44);
        assert!(ledger.attach_observed_outcome(measured(77, recovery.id, &pre, &post, 3,)));
        ledger.attribute_attached_outcomes();

        let ready = ledger.learning_ready(23);
        let episode = ready
            .iter()
            .find(|episode| episode.decision_id == recovery.id)
            .expect("measured recovery is ready for the unified learner");
        assert_eq!(episode.gate, GateOutcome::Reverted);
        assert_eq!(episode.attribution, AttributionQuality::Local);
        assert!(episode.effect.is_some());
    }

    // ── an outcome is measured, not declared ────────────────────────────────

    /// One admitted telemetry context, as the medallion hands them over.
    fn context(cycle: u64, memory_pressure: f64) -> TelemetryContextSummary {
        TelemetryContextSummary {
            cycle,
            timestamp_unix: 1_760_000_000 + cycle as i64,
            workload: "idle".to_string(),
            memory_pressure,
            fluidity_score: 1.0,
            ..TelemetryContextSummary::default()
        }
    }

    fn applied_episode(ledger: &mut DecisionLedger, cycle: u64) -> ResolvedDecisionEpisode {
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "freeze:background",
            "Slack:pid:412",
            cycle,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "sigstop returned 0",
        ));
        ledger.ingest_cycle_events(&mut events).remove(0)
    }

    #[test]
    fn staggered_rival_discounts_the_first_window_before_the_rival_closes() {
        let mut ledger = DecisionLedger::new();
        let a = applied_episode(&mut ledger, 10);
        let b = applied_episode(&mut ledger, 11);
        let pre = context(10, 0.50);
        let post = context(13, 0.38);
        let a_outcome = measured(71, a.id, &pre, &post, 3).with_intervention_overlap(true);
        assert!(ledger.attach_observed_outcome(a_outcome));
        ledger.attribute_attached_outcomes();
        let first = ledger.attributed_outcome(a.id).unwrap().clone();
        assert!(
            matches!(first.attribution_confidence(), AttributionConfidence::Known(c) if c < 0.93)
        );

        assert!(ledger.attach_observed_outcome(measured(
            72,
            b.id,
            &context(11, 0.50),
            &context(14, 0.38),
            3,
        )));
        ledger.attribute_attached_outcomes();
        assert_eq!(ledger.attributed_outcome(a.id), Some(&first));
        let restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert_eq!(restored.attributed_outcome(a.id), Some(&first));
    }

    #[test]
    fn restored_credit_with_a_false_retained_cohort_hash_is_censored() {
        let mut ledger = DecisionLedger::new();
        let a = applied_episode(&mut ledger, 10);
        let b = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        assert!(ledger.attach_observed_outcome(measured(71, a.id, &pre, &post, 3)));
        assert!(ledger.attach_observed_outcome(measured(72, b.id, &pre, &post, 3)));
        ledger.attribute_attached_outcomes();
        assert!(ledger.attributed_outcome(a.id).is_some());

        let mut checkpoint = serde_json::to_value(&ledger).unwrap();
        let key = a.id.0.to_string();
        checkpoint["attribution_cohorts"][key.as_str()]["digest"][0] = serde_json::json!(255);
        let restored: DecisionLedger = serde_json::from_value(checkpoint).unwrap();

        assert!(restored.attributed_outcome(a.id).is_none());
        let episode = restored
            .recent()
            .iter()
            .find(|episode| episode.id == a.id)
            .unwrap();
        assert!(episode.envelope.empirical_conflict);
        assert_eq!(
            episode.envelope.empirical_closure,
            EmpiricalClosure::Censored
        );
        // An invalid proof revokes attribution authority but must not
        // destroy the independently retained physical measurement.
        assert!(episode.envelope.observed_outcome.is_some());
        assert!(episode.envelope.attributed_outcome.is_none());
    }

    #[test]
    fn rollback_parent_lookup_matches_the_same_pid_across_target_renderings() {
        let mut ledger = DecisionLedger::new();
        let applied = applied_episode(&mut ledger, 10);

        assert_eq!(
            ledger.latest_applied_parent_for("pid:412", "freeze"),
            Some(applied.id)
        );
        assert_eq!(
            ledger.latest_applied_parent_for("pid:413", "freeze"),
            None,
            "a nearby PID must never inherit another process's lineage"
        );
    }

    fn measured(
        action_id: u64,
        decision_id: DecisionId,
        pre: &TelemetryContextSummary,
        post: &TelemetryContextSummary,
        horizon_cycles: u64,
    ) -> ObservedOutcome {
        ObservedOutcome::measured(
            action_id,
            decision_id,
            TelemetryOutcomeSample::for_test(
                pre,
                post,
                MeasurementWindow {
                    opened_cycle: pre.cycle,
                    closed_cycle: post.cycle,
                    horizon_cycles,
                },
                0.12,
                0.93,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Gold,
            ),
        )
        .expect("telemetry supplied both ends of a window")
    }

    /// The claim C2 exists for. `ExecutionReceipt` says the syscall returned,
    /// which is a statement about Apollo rather than about the machine, and it
    /// may not become the second kind by sitting on the same envelope.
    #[test]
    fn an_execution_receipt_alone_cannot_produce_an_observed_outcome() {
        let mut ledger = DecisionLedger::new();
        let episode = applied_episode(&mut ledger, 10);

        let receipt = episode
            .envelope
            .receipt
            .as_ref()
            .expect("the syscall returned and the receipt records it");
        assert_eq!(receipt.disposition, ExecutionDisposition::Applied);
        assert!(
            episode.envelope.observed_outcome.is_none(),
            "an execution receipt alone must not produce an ObservedOutcome"
        );

        // And the only constructor refuses what an execution path could offer:
        // one instant, twice. A receipt carries a single `observed_cycle`, so
        // it cannot describe a span.
        let instant = context(receipt.observed_cycle, 0.42);
        assert!(
            ObservedOutcome::measured(
                7,
                episode.id,
                TelemetryOutcomeSample::for_test(
                    &instant,
                    &instant,
                    MeasurementWindow {
                        opened_cycle: receipt.observed_cycle,
                        closed_cycle: receipt.observed_cycle,
                        horizon_cycles: 3,
                    },
                    0.0,
                    1.0,
                    EvidenceProvenance::ObservedLocal,
                    EvidenceTier::Gold,
                ),
            )
            .is_none(),
            "one instant measured twice is not a measurement window"
        );
    }

    #[test]
    fn a_measured_outcome_attaches_to_the_settled_envelope_it_names() {
        let mut ledger = DecisionLedger::new();
        let episode = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.62);
        let post = context(13, 0.41);

        let outcome = measured(9, episode.id, &pre, &post, 3);
        assert!(ledger.attach_observed_outcome(outcome.clone()));

        let attached = ledger
            .recent()
            .back()
            .and_then(|episode| episode.envelope.observed_outcome.as_ref())
            .expect("the archived envelope carries what telemetry measured");
        assert_eq!(attached.decision_id(), episode.id);
        assert_eq!(attached.action_id(), 9);
        assert_eq!(attached.provenance(), EvidenceProvenance::ObservedLocal);
        assert_eq!(attached.tier(), EvidenceTier::Gold);
        assert_eq!(attached.measurement_window().closed_cycle, 13);
        assert!(
            attached.observed_metrics().state_delta.pressure < 0.0,
            "pressure fell across the window and the record says so"
        );
        assert_eq!(
            ledger
                .episodic()
                .back()
                .and_then(|episode| episode.envelope.observed_outcome.as_ref()),
            Some(&outcome),
            "the authority-eligible copy must not disagree with the recent one"
        );
        assert_eq!(ledger.observed_outcomes_unmatched_total(), 0);
    }

    #[test]
    fn changed_second_measurement_invalidates_and_recomputes_attribution_but_duplicate_is_idempotent(
    ) {
        let mut ledger = DecisionLedger::new();
        let episode = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.62);
        let first_post = context(13, 0.41);
        let first = measured(9, episode.id, &pre, &first_post, 3);

        assert!(ledger.attach_observed_outcome(first.clone()));
        ledger.attribute_attached_outcomes();
        let first_effect = ledger
            .attributed_outcome(episode.id)
            .expect("first measurement is attributed")
            .effect();
        let after_first = ledger.revision();

        assert!(ledger.attach_observed_outcome(first));
        assert_eq!(
            ledger.revision(),
            after_first,
            "an exact duplicate must not invalidate a settled attribution"
        );
        assert!(ledger.attributed_outcome(episode.id).is_some());

        let second_post = context(13, 0.54);
        assert!(ledger.attach_observed_outcome(measured(9, episode.id, &pre, &second_post, 3,)));
        assert_ne!(ledger.revision(), after_first);
        assert!(
            ledger.attributed_outcome(episode.id).is_none(),
            "a changed measurement must make the old attribution stale immediately"
        );

        ledger.attribute_attached_outcomes();
        let second_effect = ledger
            .attributed_outcome(episode.id)
            .expect("replacement measurement is re-attributed")
            .effect();
        assert_ne!(second_effect, first_effect);
    }

    #[test]
    fn a_later_actuation_does_not_replace_the_measurement_learning_still_owns() {
        let mut ledger = DecisionLedger::new();
        let episode = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.62);
        let first_post = context(13, 0.80);
        let original = measured(9, episode.id, &pre, &first_post, 3);
        assert!(ledger.attach_observed_outcome(original.clone()));

        let recovery_post = context(16, 0.40);
        assert!(ledger.attach_observed_outcome(measured(
            10,
            episode.id,
            &first_post,
            &recovery_post,
            3,
        )));
        assert_eq!(ledger.later_actuation_measurement_retained_total(), 1);
        assert_eq!(
            ledger
                .recent()
                .back()
                .and_then(|episode| episode.envelope.observed_outcome.as_ref()),
            Some(&original),
            "the rollback window is a second actuation and keeps the first measurement"
        );
        assert_eq!(ledger.observed_outcomes_unmatched_total(), 0);
    }

    #[test]
    fn conflicting_restored_measurement_copies_fail_closed_to_one_censored_truth() {
        let mut ledger = DecisionLedger::new();
        let episode = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.62);
        let first_post = context(13, 0.41);
        let first = measured(9, episode.id, &pre, &first_post, 3);
        assert!(ledger.attach_observed_outcome(first));
        ledger.attribute_attached_outcomes();
        let before_revision = ledger.revision();

        let second_post = context(13, 0.54);
        let second = measured(9, episode.id, &pre, &second_post, 3);
        let second_attribution = attribute(&second, std::slice::from_ref(&second));
        let episodic = ledger
            .episodic
            .iter_mut()
            .find(|candidate| candidate.id == episode.id)
            .expect("authority copy");
        episodic.envelope.observed_outcome = Some(second);
        episodic.envelope.attributed_outcome = Some(second_attribution);
        episodic.envelope.empirical_closure = EmpiricalClosure::Measured;

        let encoded = serde_json::to_vec(&ledger).expect("serialize conflicting checkpoint");
        let restored: DecisionLedger =
            serde_json::from_slice(&encoded).expect("restore conflicting checkpoint");

        for restored_episode in restored
            .recent
            .iter()
            .chain(restored.episodic.iter())
            .filter(|candidate| candidate.id == episode.id)
        {
            assert!(restored_episode.envelope.observed_outcome.is_none());
            assert!(restored_episode.envelope.attributed_outcome.is_none());
            assert_eq!(
                restored_episode.envelope.empirical_closure,
                EmpiricalClosure::Censored
            );
        }
        assert_ne!(restored.revision(), before_revision);
    }

    #[test]
    fn learning_ack_is_the_finality_boundary_for_conflicting_measurements() {
        let mut ledger = DecisionLedger::new();
        let episode = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.62);
        let first_post = context(13, 0.41);
        let first = measured(9, episode.id, &pre, &first_post, 3);
        assert!(ledger.attach_observed_outcome(first.clone()));
        ledger.attribute_attached_outcomes();

        ledger
            .learning_pending
            .push_back(ledger.recent.back().expect("recent episode").clone());
        assert!(ledger.acknowledge_learning(episode.id));
        let revision_after_ack = ledger.revision();

        let second_post = context(13, 0.54);
        assert!(!ledger.attach_observed_outcome(measured(9, episode.id, &pre, &second_post, 3,)));
        assert_eq!(ledger.post_learning_replacement_rejected_total(), 1);
        assert_eq!(ledger.revision(), revision_after_ack);
        assert_eq!(
            ledger
                .recent()
                .iter()
                .find(|candidate| candidate.id == episode.id)
                .and_then(|candidate| candidate.envelope.observed_outcome.as_ref()),
            Some(&first)
        );
        assert!(
            ledger.attach_observed_outcome(first),
            "an exact replay after ACK remains idempotent"
        );
    }

    #[test]
    fn restore_keeps_acked_measurement_but_censors_invalid_legacy_attribution() {
        let mut ledger = DecisionLedger::new();
        let episode = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.62);
        let first_post = context(13, 0.41);
        let first = measured(9, episode.id, &pre, &first_post, 3);
        assert!(ledger.attach_observed_outcome(first.clone()));
        ledger.attribute_attached_outcomes();
        ledger
            .learning_pending
            .push_back(ledger.recent.back().expect("recent episode").clone());
        assert!(ledger.acknowledge_learning(episode.id));

        let second_post = context(13, 0.54);
        let second = measured(9, episode.id, &pre, &second_post, 3);
        let episodic = ledger
            .episodic
            .iter_mut()
            .find(|candidate| candidate.id == episode.id)
            .expect("authority copy");
        episodic.envelope.observed_outcome = Some(second.clone());
        episodic.envelope.attributed_outcome =
            Some(attribute(&second, std::slice::from_ref(&second)));
        episodic.envelope.empirical_closure = EmpiricalClosure::Measured;

        let encoded = serde_json::to_vec(&ledger).expect("serialize corrupt checkpoint");
        let restored: DecisionLedger =
            serde_json::from_slice(&encoded).expect("restore corrupt checkpoint");

        for restored_episode in restored
            .recent
            .iter()
            .chain(restored.episodic.iter())
            .filter(|candidate| candidate.id == episode.id)
        {
            assert_eq!(
                restored_episode.envelope.observed_outcome.as_ref(),
                Some(&first),
                "ACK finality must repair corrupt sibling copies back to the exact learned measurement"
            );
            match restored_episode.envelope.empirical_closure {
                EmpiricalClosure::Censored => {
                    assert!(restored_episode.envelope.attributed_outcome.is_none());
                }
                EmpiricalClosure::Measured => {
                    // A repaired sibling may legitimately retain credit only
                    // when the original measurement and committed cohort can
                    // independently reproduce that exact attribution.
                    let credit = restored_episode
                        .envelope
                        .attributed_outcome
                        .as_ref()
                        .expect("Measured closure requires attribution");
                    let original = restored_episode
                        .envelope
                        .observed_outcome
                        .as_ref()
                        .expect("retained original");
                    let cohort = restored
                        .attribution_cohorts
                        .get(&episode.id)
                        .expect("retained original cohort");
                    assert_eq!(
                        crate::engine::causal_saga_attribution::verify(original, cohort, credit),
                        Ok(())
                    );
                }
                _ => panic!("an ACK cannot produce a new unsupported empirical state"),
            }
        }
        assert_ne!(
            restored
                .episodic
                .iter()
                .find(|candidate| candidate.id == episode.id)
                .and_then(|candidate| candidate.envelope.observed_outcome.as_ref()),
            Some(&second)
        );
    }

    /// A window closes cycles after its decision settled, so the envelope can
    /// already have left the bounded queues. That measurement is lost either
    /// way; it is counted rather than dropped in silence.
    #[test]
    fn a_measurement_whose_envelope_is_gone_is_counted_not_silent() {
        let mut ledger = DecisionLedger::new();
        let pre = context(10, 0.62);
        let post = context(13, 0.41);

        assert!(!ledger.attach_observed_outcome(measured(9, DecisionId(9_999), &pre, &post, 3)));

        assert_eq!(ledger.observed_outcomes_unmatched_total(), 1);
    }

    /// A file on disk did not come through `measured`. An outcome naming
    /// another decision is the one way a measurement could be read as
    /// belonging to an action that never produced it.
    #[test]
    fn a_restored_outcome_naming_another_decision_is_dropped() {
        let mut ledger = DecisionLedger::new();
        let episode = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        let outcome = measured(9, episode.id, &pre, &post, 3);

        assert_eq!(
            sanitized_observed_outcome(Some(outcome.clone()), episode.id),
            Some(outcome.clone())
        );
        assert_eq!(
            sanitized_observed_outcome(Some(outcome), DecisionId(episode.id.0 + 1)),
            None,
            "an outcome may only stay on the decision it measured"
        );
    }

    /// The window is the only field of the sample the producer hands in whole
    /// rather than deriving, so it is the only one that can disagree with the
    /// contexts it claims to span. A window naming cycles 500..900 over two
    /// contexts at 10..13 describes a measurement nobody took.
    #[test]
    fn a_window_that_does_not_name_the_contexts_it_measured_is_refused() {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);

        assert!(
            ObservedOutcome::measured(
                9,
                DecisionId(11),
                TelemetryOutcomeSample::for_test(
                    &pre,
                    &post,
                    MeasurementWindow {
                        opened_cycle: 500,
                        closed_cycle: 900,
                        horizon_cycles: 400,
                    },
                    0.12,
                    0.93,
                    EvidenceProvenance::ObservedLocal,
                    EvidenceTier::Gold,
                ),
            )
            .is_none(),
            "a window spanning cycles 500..900 did not measure contexts at 10..13"
        );
    }

    /// `measured` derives the effect, the external context and the timestamp
    /// from the two contexts. Deserialisation does not, so a hand-edited file
    /// is the one place those three can be replaced with something the
    /// contexts do not support — a zeroed effect, an erased confounder.
    #[test]
    fn a_restored_measurement_that_contradicts_its_own_contexts_is_dropped() {
        let id = DecisionId(41);
        let mut pre = context(10, 0.62);
        let mut post = context(13, 0.41);
        pre.thermal_score = 0.0;
        post.thermal_score = 0.66;
        pre.operation_failures_total = 4;
        post.operation_failures_total = 5;
        let original = measured(9, id, &pre, &post, 3);
        assert_eq!(
            sanitized_observed_outcome(Some(original.clone()), id),
            Some(original.clone()),
            "a measurement the constructor produced must survive restore"
        );

        let mut forged_effect = original.clone();
        forged_effect.observed_metrics.state_delta = WorldStateDelta::default();
        assert_eq!(
            forged_effect.validate(),
            Err("a measured effect must be derived from the contexts it names")
        );

        let mut forged_thermal = original.clone();
        forged_thermal.external_context.thermal_shift = 0.0;
        assert_eq!(
            forged_thermal.validate(),
            Err("external context must be derived from the contexts it names")
        );

        let mut forged_failures = original.clone();
        forged_failures.external_context.operation_failures_delta = 0;
        assert_eq!(
            forged_failures.validate(),
            Err("external context must be derived from the contexts it names")
        );

        let mut forged_window = original.clone();
        forged_window.measurement_window.opened_cycle = 1;
        assert_eq!(
            forged_window.validate(),
            Err("the measurement window must name the contexts it measured")
        );

        let mut forged_timestamp = original;
        forged_timestamp.timestamp_unix += 900;
        assert_eq!(
            forged_timestamp.validate(),
            Err("the outcome timestamp must come from the closing context")
        );
    }

    /// The two refusals a reader of `validate` is most likely to read as
    /// belt-and-braces and delete. An outcome with no actuation identity can
    /// never be credited to an action, and a utility delta outside [-1, 1] is
    /// not the normalised quantity every consumer downstream assumes.
    #[test]
    fn an_outcome_without_an_actuation_identity_is_not_a_measurement() {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);

        assert!(
            ObservedOutcome::measured(
                0,
                DecisionId(11),
                TelemetryOutcomeSample::for_test(
                    &pre,
                    &post,
                    MeasurementWindow {
                        opened_cycle: 10,
                        closed_cycle: 13,
                        horizon_cycles: 3,
                    },
                    0.12,
                    0.93,
                    EvidenceProvenance::ObservedLocal,
                    EvidenceTier::Gold,
                ),
            )
            .is_none(),
            "action id 0 names no actuation, so nothing can be credited for it"
        );
    }

    #[test]
    fn a_utility_delta_outside_the_normalised_range_is_not_a_measurement() {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        let refuse = |utility_delta: f64| {
            ObservedOutcome::measured(
                9,
                DecisionId(11),
                TelemetryOutcomeSample::for_test(
                    &pre,
                    &post,
                    MeasurementWindow {
                        opened_cycle: 10,
                        closed_cycle: 13,
                        horizon_cycles: 3,
                    },
                    utility_delta,
                    0.93,
                    EvidenceProvenance::ObservedLocal,
                    EvidenceTier::Gold,
                ),
            )
        };

        assert!(refuse(f64::NAN).is_none(), "NaN is not a measured utility");
        assert!(
            refuse(f64::INFINITY).is_none(),
            "an unbounded utility is not a measured one"
        );
        assert!(
            refuse(1.5).is_none(),
            "utility_delta is normalised to [-1, 1] and every consumer assumes it"
        );
        assert!(
            refuse(-1.5).is_none(),
            "the lower bound is the same claim as the upper one"
        );
    }

    #[test]
    fn a_synthetic_window_cannot_store_a_gold_tier() {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        let outcome = ObservedOutcome::measured(
            9,
            DecisionId(11),
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 10,
                    closed_cycle: 13,
                    horizon_cycles: 3,
                },
                0.12,
                0.93,
                EvidenceProvenance::SyntheticCounter,
                EvidenceTier::Gold,
            ),
        )
        .expect("the window elapsed");
        assert_eq!(outcome.provenance(), EvidenceProvenance::SyntheticCounter);
        assert_eq!(
            outcome.tier(),
            EvidenceTier::Bronze,
            "quarantine belongs in the constructor, not in a later reader"
        );
    }

    #[test]
    fn restored_non_local_gold_is_dropped_not_believed() {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        let outcome = measured(9, DecisionId(11), &pre, &post, 3);
        let mut patched = serde_json::to_value(&outcome).expect("serialise");
        patched["provenance"] = serde_json::json!("synthetic_counter");
        patched["tier"] = serde_json::json!("gold");
        let restored: ObservedOutcome =
            serde_json::from_value(patched).expect("fields are still shaped");
        assert_eq!(
            restored.validate(),
            Err("non-local provenance cannot carry a tier above bronze")
        );
        assert!(sanitized_observed_outcome(Some(restored), DecisionId(11)).is_none());
    }

    #[test]
    fn attaching_an_outcome_or_losing_it_changes_the_revision_token() {
        let mut ledger = DecisionLedger::new();
        let episode = applied_episode(&mut ledger, 10);
        let before = ledger.revision();
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        assert!(ledger.attach_observed_outcome(measured(9, episode.id, &pre, &post, 3)));
        assert_ne!(
            ledger.revision(),
            before,
            "a cache behind revision() must see the attach"
        );
        let after_attach = ledger.revision();
        assert!(!ledger.attach_observed_outcome(measured(9, DecisionId(9_999), &pre, &post, 3)));
        assert_ne!(
            ledger.revision(),
            after_attach,
            "an unmatched measurement must also move the token"
        );
    }

    #[test]
    fn attaching_to_a_pending_envelope_moves_the_revision_token() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal {
            action_key: "freeze:background".to_string(),
            proposed_cycle: 10,
            ..DecisionProposal::default()
        });
        let before = ledger.revision();
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        assert!(!ledger.attach_observed_outcome(measured(9, id, &pre, &post, 3)));
        assert!(
            ledger.pending(id).unwrap().observed_outcome.is_none(),
            "a proposal alone has no authority to claim a real local measurement"
        );
        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 99,
                disposition: ExecutionDisposition::Applied,
                observed_cycle: 10,
                attribution: Some(ReceiptAttribution::local("actuation-broker")),
                ..ExecutionReceipt::default()
            }
        ));
        assert!(ledger.attach_observed_outcome(measured(9, id, &pre, &post, 3)));
        assert_ne!(
            ledger.revision(),
            before,
            "a locally receipted measurement can arrive before settle"
        );
        assert!(ledger
            .pending(id)
            .is_some_and(|envelope| envelope.observed_outcome.is_some()));
    }

    #[test]
    fn blocked_and_other_nonapplied_receipts_cannot_own_local_causality_or_rival_discount() {
        let mut ledger = DecisionLedger::new();
        let pre = context(10, 0.50);
        let post = context(13, 0.30);
        let mut applied = CycleDecisionEvents::default();
        applied.push(ActuatorDecisionEvent::local(
            "boost:Editor",
            "Editor:pid:123",
            10,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "kernel write confirmed",
        ));
        let actual = ledger.ingest_cycle_events(&mut applied).remove(0);
        let local = measured(100, actual.id, &pre, &post, 3);
        assert!(ledger.attach_observed_outcome(local));

        for outcome in [
            ActuatorDecisionOutcome::Blocked,
            ActuatorDecisionOutcome::NoOp,
            ActuatorDecisionOutcome::Failed,
            ActuatorDecisionOutcome::Rejected,
            ActuatorDecisionOutcome::Vetoed,
        ] {
            let mut events = CycleDecisionEvents::default();
            events.push(ActuatorDecisionEvent::local(
                "boost:Editor",
                "Editor:pid:123",
                10,
                outcome,
                "actuation-broker",
                "not applied",
            ));
            let refused = ledger.ingest_cycle_events(&mut events).remove(0);
            let fake = measured(1000 + refused.id.0, refused.id, &pre, &post, 3);
            assert!(!ledger.attach_observed_outcome(fake));
            assert!(ledger
                .recent()
                .iter()
                .find(|episode| episode.id == refused.id)
                .unwrap()
                .envelope
                .observed_outcome
                .is_none());
            assert!(ledger.attributed_outcome(refused.id).is_none());
        }
        ledger.attribute_attached_outcomes();
        let attributed = ledger
            .attributed_outcome(actual.id)
            .expect("local applied authority");
        assert!(
            attributed.competing_actions().is_empty(),
            "withheld/no-op/failed actions cannot discount a real cohort"
        );

        // An external *Applied* action can be a conservative competitor,
        // unlike a Blocked/no-op, but cannot receive Apollo's causal credit.
        let imported = ledger.propose(DecisionProposal {
            action_key: "boost:Editor".into(),
            proposed_cycle: 10,
            ..DecisionProposal::default()
        });
        assert!(ledger.record_execution(
            imported,
            ExecutionReceipt {
                receipt_id: 10,
                disposition: ExecutionDisposition::Applied,
                attribution: Some(ReceiptAttribution::Imported),
                observed_cycle: 10,
                ..ExecutionReceipt::default()
            }
        ));
        ledger.settle(imported, 10).unwrap();
        assert!(ledger.attach_observed_outcome(measured(222, imported, &pre, &post, 3)));
        ledger.attribute_attached_outcomes();
        assert!(ledger.attributed_outcome(imported).is_none());
    }

    #[test]
    fn nonlocal_blocked_control_remains_descriptive_and_reverted_local_remains_measurable() {
        let pre = context(20, 0.50);
        let post = context(23, 0.40);
        let mut ledger = DecisionLedger::new();
        let mut blocked = CycleDecisionEvents::default();
        blocked.push(ActuatorDecisionEvent::local(
            "boost:Editor",
            "Editor:pid:123",
            20,
            ActuatorDecisionOutcome::Blocked,
            "native-predictive-gate",
            "withheld",
        ));
        let control = ledger.ingest_cycle_events(&mut blocked).remove(0);
        let synthetic = ObservedOutcome::measured(
            50,
            control.id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 20,
                    closed_cycle: 23,
                    horizon_cycles: 3,
                },
                0.0,
                0.95,
                EvidenceProvenance::SyntheticCounter,
                EvidenceTier::Bronze,
            ),
        )
        .unwrap();
        assert!(ledger.attach_observed_outcome(synthetic));
        ledger.attribute_attached_outcomes();
        assert!(
            ledger.attributed_outcome(control.id).is_none(),
            "descriptive no-action control is not a causal result"
        );
        assert!(!ledger.recent().back().unwrap().authority_eligible);

        let mut reverted = CycleDecisionEvents::default();
        reverted.push(ActuatorDecisionEvent::local(
            "boost:effect_reconcile",
            "pid:123",
            20,
            ActuatorDecisionOutcome::Reverted,
            "effect-ledger-reconcile",
            "TTL undo confirmed",
        ));
        let recovery = ledger.ingest_cycle_events(&mut reverted).remove(0);
        assert!(
            !recovery.authority_eligible,
            "recovery is not an Applied boost"
        );
        assert!(recovery.empirical_intervention_eligible());
        assert!(ledger.attach_observed_outcome(measured(51, recovery.id, &pre, &post, 3)));
        ledger.attribute_attached_outcomes();
        assert!(
            ledger.attributed_outcome(recovery.id).is_some(),
            "genuine local reversible recovery still receives a measured window"
        );
        assert!(ledger.attributed_outcome(control.id).is_none());
    }

    #[test]
    fn restored_blocked_local_window_and_ack_cannot_resurrect_causal_credit() {
        let pre = context(10, 0.52);
        let post = context(13, 0.21);
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "boost:Editor",
            "Editor:pid:123",
            10,
            ActuatorDecisionOutcome::Blocked,
            "native-predictive-gate",
            "withheld",
        ));
        let blocked = ledger.ingest_cycle_events(&mut events).remove(0);
        let forged = measured(91, blocked.id, &pre, &post, 3);
        let bogus_attribution =
            crate::engine::credit_assignment::attribute(&forged, &[forged.clone()]);
        let recent = ledger.recent.back_mut().unwrap();
        recent.envelope.observed_outcome = Some(forged.clone());
        recent.envelope.attributed_outcome = Some(bogus_attribution);
        recent.envelope.empirical_closure = EmpiricalClosure::Measured;
        ledger.learning_acks.push_back(super::LearningAckFinality {
            decision_id: blocked.id,
            observed_outcome: Some(forged),
            empirical_closure: EmpiricalClosure::Measured,
        });
        let restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        let envelope = &restored.recent().back().unwrap().envelope;
        assert_eq!(envelope.lifecycle, DecisionLifecycle::Blocked);
        assert!(envelope.observed_outcome.is_none());
        assert!(envelope.attributed_outcome.is_none());
        assert_eq!(envelope.empirical_closure, EmpiricalClosure::Censored);
        assert!(restored.attributed_outcome(blocked.id).is_none());
        assert!(
            restored
                .learning_acks
                .iter()
                .find(|ack| ack.decision_id == blocked.id)
                .unwrap()
                .observed_outcome
                .is_none(),
            "invalid ACK cannot revive a blocked measurement"
        );
    }

    #[test]
    fn restored_mixed_owner_views_refuse_valid_looking_local_ack_on_invalid_pending_copy() {
        let mut ledger = DecisionLedger::new();
        let actual = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.50);
        let post = context(13, 0.29);
        let outcome = measured(181, actual.id, &pre, &post, 3);
        assert!(ledger.attach_observed_outcome(outcome.clone()));
        ledger.attribute_attached_outcomes();
        assert!(ledger.attributed_outcome(actual.id).is_some());

        // Malformed checkpoint: an archived local Applied receipt and ACK,
        // but an additional same-ID pending copy says Blocked. No copy may
        // borrow the other copy's authority during restart reconciliation.
        let mut forged_pending = actual.envelope.clone();
        forged_pending.lifecycle = DecisionLifecycle::Blocked;
        forged_pending.receipt.as_mut().unwrap().disposition = ExecutionDisposition::Blocked;
        forged_pending.observed_outcome = Some(outcome.clone());
        ledger.pending_order.push_back(actual.id);
        ledger.pending.insert(actual.id, forged_pending);
        ledger.learning_acks.push_back(super::LearningAckFinality {
            decision_id: actual.id,
            observed_outcome: Some(outcome),
            empirical_closure: EmpiricalClosure::Measured,
        });

        let restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        for envelope in restored.pending.values().chain(
            restored
                .recent
                .iter()
                .chain(restored.episodic.iter())
                .map(|episode| &episode.envelope),
        ) {
            if envelope.id == actual.id {
                assert!(envelope.observed_outcome.is_none());
                assert!(envelope.attributed_outcome.is_none());
                assert_eq!(envelope.empirical_closure, EmpiricalClosure::Censored);
            }
        }
        assert!(restored.attributed_outcome(actual.id).is_none());
        assert!(restored
            .learning_acks
            .iter()
            .find(|ack| ack.decision_id == actual.id)
            .unwrap()
            .observed_outcome
            .is_none());
    }

    #[test]
    fn restored_imported_vs_local_or_dropped_blocked_copy_cannot_promote_causal_ack() {
        for imported_recent in [true, false] {
            let mut ledger = DecisionLedger::new();
            let actual = applied_episode(&mut ledger, 10);
            let pre = context(10, 0.48);
            let post = context(13, 0.24);
            let outcome = measured(181, actual.id, &pre, &post, 3);

            // Persist an ObservedLocal outcome in only one of the archived
            // views. The other same-ID view has contradictory authority.
            let recent = ledger.recent.back_mut().unwrap();
            recent.envelope.observed_outcome = Some(outcome.clone());
            recent.envelope.empirical_closure = EmpiricalClosure::Measured;
            if imported_recent {
                recent.envelope.receipt.as_mut().unwrap().attribution =
                    Some(ReceiptAttribution::Imported);
            } else {
                let episodic = ledger.episodic.back_mut().unwrap();
                episodic.envelope.lifecycle = DecisionLifecycle::Blocked;
                episodic.envelope.receipt.as_mut().unwrap().disposition =
                    ExecutionDisposition::Blocked;
                // The invalid episodic copy will be dropped during restore;
                // its disagreement must still veto the surviving local ACK.
            }
            ledger.learning_acks.push_back(super::LearningAckFinality {
                decision_id: actual.id,
                observed_outcome: Some(outcome),
                empirical_closure: EmpiricalClosure::Measured,
            });
            let restored: DecisionLedger =
                serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
            for episode in restored.recent.iter().chain(restored.episodic.iter()) {
                if episode.id == actual.id {
                    assert!(episode.envelope.observed_outcome.is_none());
                    assert!(episode.envelope.attributed_outcome.is_none());
                    assert_eq!(
                        episode.envelope.empirical_closure,
                        EmpiricalClosure::Censored
                    );
                }
            }
            let ack = restored
                .learning_acks
                .iter()
                .find(|ack| ack.decision_id == actual.id)
                .expect("restored finality remains countable");
            assert!(ack.observed_outcome.is_none());
            assert_eq!(ack.empirical_closure, EmpiricalClosure::Censored);
            assert!(restored.attributed_outcome(actual.id).is_none());
        }
    }

    #[test]
    fn restored_same_decision_id_different_target_cannot_steal_local_observation() {
        let mut ledger = DecisionLedger::new();
        let actual = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.53);
        let post = context(13, 0.21);
        let outcome = measured(345, actual.id, &pre, &post, 3);
        assert!(ledger.attach_observed_outcome(outcome.clone()));
        ledger.learning_acks.push_back(super::LearningAckFinality {
            decision_id: actual.id,
            observed_outcome: Some(outcome),
            empirical_closure: EmpiricalClosure::Measured,
        });
        ledger.episodic.back_mut().unwrap().envelope.target = "OtherApplication:pid:999".into();

        let restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert!(restored
            .recent()
            .iter()
            .chain(restored.episodic().iter())
            .filter(|episode| episode.id == actual.id)
            .all(|episode| episode.envelope.observed_outcome.is_none()
                && episode.envelope.attributed_outcome.is_none()
                && episode.envelope.empirical_closure == EmpiricalClosure::Censored));
        assert!(restored.attributed_outcome(actual.id).is_none());
        assert!(restored
            .learning_acks
            .iter()
            .find(|ack| ack.decision_id == actual.id)
            .unwrap()
            .observed_outcome
            .is_none());
    }

    #[test]
    fn restored_same_decision_id_conflicting_emitter_must_censor_local_credit() {
        let mut ledger = DecisionLedger::new();
        let actual = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.53);
        let post = context(13, 0.21);
        let outcome = measured(345, actual.id, &pre, &post, 3);
        assert!(ledger.attach_observed_outcome(outcome.clone()));
        ledger.learning_acks.push_back(super::LearningAckFinality {
            decision_id: actual.id,
            observed_outcome: Some(outcome),
            empirical_closure: EmpiricalClosure::Measured,
        });
        // The same DecisionId and local execution receipt, but two different
        // experimental correlation identities, are NOT the same outcome.
        ledger
            .episodic
            .back_mut()
            .unwrap()
            .envelope
            .ledger_correlation = Some(9_223_372_036_854_775_810);
        let restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert!(restored
            .recent()
            .iter()
            .chain(restored.episodic().iter())
            .filter(|episode| episode.id == actual.id)
            .all(|episode| episode.envelope.empirical_conflict
                && !episode.authority_eligible
                && episode.envelope.observed_outcome.is_none()
                && episode.envelope.attributed_outcome.is_none()));
        assert!(restored.attributed_outcome(actual.id).is_none());
    }

    #[test]
    fn restored_outer_inner_identity_mismatch_cannot_launder_local_measurement() {
        let mut ledger = DecisionLedger::new();
        let actual = applied_episode(&mut ledger, 10);
        let outcome = measured(345, actual.id, &context(10, 0.53), &context(13, 0.21), 3);
        assert!(ledger.attach_observed_outcome(outcome));
        let clean: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert!(clean.attributed_outcome(actual.id).is_some());
        for episode in ledger
            .recent
            .iter_mut()
            .chain(ledger.episodic.iter_mut())
            .chain(ledger.learning_pending.iter_mut())
        {
            if episode.id == actual.id {
                episode.envelope.id = DecisionId(actual.id.0 + 100);
            }
        }
        let restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert!(restored
            .recent()
            .iter()
            .any(|episode| episode.id == actual.id));
        assert!(restored
            .recent()
            .iter()
            .chain(restored.episodic().iter())
            .filter(|episode| episode.id == actual.id)
            .all(|episode| episode.envelope.empirical_conflict
                && !episode.authority_eligible
                && episode.envelope.observed_outcome.is_none()));
        assert!(restored.attributed_outcome(actual.id).is_none());
    }

    #[test]
    fn restored_conflicting_nonlocal_ack_is_censored_with_its_envelopes() {
        let mut ledger = DecisionLedger::new();
        let local = applied_episode(&mut ledger, 10);
        ledger
            .recent
            .back_mut()
            .unwrap()
            .envelope
            .receipt
            .as_mut()
            .unwrap()
            .attribution = Some(ReceiptAttribution::Imported);
        let pre = context(10, 0.54);
        let post = context(13, 0.44);
        let synthetic = ObservedOutcome::measured(
            817,
            local.id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 10,
                    closed_cycle: 13,
                    horizon_cycles: 3,
                },
                0.0,
                0.93,
                EvidenceProvenance::SyntheticCounter,
                EvidenceTier::Bronze,
            ),
        )
        .unwrap();
        ledger.learning_acks.push_back(super::LearningAckFinality {
            decision_id: local.id,
            observed_outcome: Some(synthetic),
            empirical_closure: EmpiricalClosure::Measured,
        });
        let restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert!(restored
            .recent()
            .iter()
            .chain(restored.episodic().iter())
            .all(|episode| episode.envelope.empirical_conflict
                && episode.envelope.observed_outcome.is_none()
                && episode.envelope.empirical_closure == EmpiricalClosure::Censored));
        let ack = restored
            .learning_acks
            .iter()
            .find(|entry| entry.decision_id == local.id)
            .unwrap();
        assert!(ack.observed_outcome.is_none());
        assert_eq!(ack.empirical_closure, EmpiricalClosure::Censored);
    }

    #[test]
    fn restore_conflict_without_ack_remains_censored_after_late_attach_and_second_restart() {
        let mut ledger = DecisionLedger::new();
        let local = applied_episode(&mut ledger, 10);
        // Same DecisionId, both Applied, but one view claims an imported
        // receipt. This malformed checkpoint does not contain an ACK or an
        // observation yet, so an ordinary Censored state is insufficient.
        ledger
            .recent
            .back_mut()
            .unwrap()
            .envelope
            .receipt
            .as_mut()
            .unwrap()
            .attribution = Some(ReceiptAttribution::Imported);
        let mut restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        for episode in restored.recent().iter().chain(restored.episodic().iter()) {
            assert!(episode.envelope.empirical_conflict);
            assert!(!episode.authority_eligible);
            assert_eq!(
                episode.envelope.empirical_closure,
                EmpiricalClosure::Censored
            );
        }
        let pre = context(10, 0.55);
        let post = context(13, 0.31);
        let valid_late = measured(333, local.id, &pre, &post, 3);
        assert!(!restored.attach_observed_outcome(valid_late.clone()));
        restored.attribute_attached_outcomes();
        assert!(restored.attributed_outcome(local.id).is_none());

        let mut second: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&restored).unwrap()).unwrap();
        assert!(!second.attach_observed_outcome(valid_late));
        assert!(second
            .recent()
            .iter()
            .chain(second.episodic().iter())
            .all(|episode| episode.envelope.empirical_conflict
                && !episode.authority_eligible
                && episode.envelope.observed_outcome.is_none()));
    }

    #[test]
    fn restored_conflicted_pending_applied_never_reenters_episodic_on_settle() {
        let mut ledger = DecisionLedger::new();
        let original = applied_episode(&mut ledger, 10);
        let pending = original.envelope.clone();
        assert!(pending.lifecycle.is_terminal());
        ledger.pending.insert(original.id, pending);
        ledger.pending_order.push_back(original.id);
        // Two persisted views claim opposite owners of the same DecisionId.
        ledger
            .recent
            .back_mut()
            .unwrap()
            .envelope
            .receipt
            .as_mut()
            .unwrap()
            .attribution = Some(ReceiptAttribution::Imported);
        let mut restored: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert!(restored.pending[&original.id].empirical_conflict);
        let episodic_before = restored.episodic.len();
        let terminal = restored.settle(original.id, 13).expect("terminal pending");
        assert!(terminal.envelope.empirical_conflict);
        assert!(!terminal.authority_eligible);
        assert_eq!(
            terminal.envelope.empirical_closure,
            EmpiricalClosure::Censored
        );
        assert_eq!(restored.episodic.len(), episodic_before);
        assert!(restored
            .recent()
            .back()
            .is_some_and(|episode| episode.id == original.id && !episode.authority_eligible));
        let second: DecisionLedger =
            serde_json::from_slice(&serde_json::to_vec(&restored).unwrap()).unwrap();
        assert!(second
            .recent()
            .iter()
            .filter(|episode| episode.id == original.id)
            .all(|episode| episode.envelope.empirical_conflict && !episode.authority_eligible));
    }

    #[test]
    fn malformed_late_observation_fails_validation_but_ordinary_censor_can_be_corrected() {
        let mut ledger = DecisionLedger::new();
        let applied = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.55);
        let post = context(13, 0.31);
        let original = measured(333, applied.id, &pre, &post, 3);
        let mut corrupted = serde_json::to_value(&original).unwrap();
        corrupted["timestamp-unix"] = serde_json::json!(0);
        let forged: ObservedOutcome = serde_json::from_value(corrupted).unwrap();
        assert!(forged.validate().is_err());
        assert!(!ledger.attach_observed_outcome(forged));
        assert!(ledger.attributed_outcome(applied.id).is_none());
        assert!(ledger
            .recent()
            .back()
            .unwrap()
            .envelope
            .observed_outcome
            .is_none());

        // Ordinary missing observation is a censor, not a provenance
        // contradiction; it may still be corrected before an ACK.
        assert!(ledger.censor_empirical_outcome(applied.id));
        assert!(ledger.attach_observed_outcome(original));
        ledger.attribute_attached_outcomes();
        assert!(ledger.attributed_outcome(applied.id).is_some());
    }

    #[test]
    fn cancelled_local_reverted_hand_off_does_not_wait_for_forbidden_causal_attribution() {
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "boost:effect_reconcile",
            "pid:123",
            20,
            ActuatorDecisionOutcome::Reverted,
            "effect-ledger-reconcile",
            "TTL undo observed",
        ));
        let mut ledger = DecisionLedger::new();
        let mut restored_recovery = ledger.ingest_cycle_events(&mut events).remove(0);
        restored_recovery.envelope.exploration = Some(Default::default());
        assert!(!restored_recovery.empirical_intervention_eligible());
        assert!(super::learning_episode_ready(&restored_recovery, 22));
        assert!(restored_recovery.envelope.observed_outcome.is_none());
    }

    #[test]
    fn imported_or_unattributed_applied_handoff_never_waits_for_forbidden_attribution() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal {
            action_key: "boost:imported".into(),
            proposed_cycle: 10,
            ..DecisionProposal::default()
        });
        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 92,
                disposition: ExecutionDisposition::Applied,
                attribution: Some(ReceiptAttribution::Imported),
                observed_cycle: 10,
                ..ExecutionReceipt::default()
            }
        ));
        let imported = ledger.settle(id, 10).unwrap();
        assert!(!imported.empirical_intervention_eligible());
        assert!(super::learning_episode_ready(&imported, 12));

        let pre = context(10, 0.60);
        let post = context(13, 0.50);
        assert!(ledger.attach_observed_outcome(measured(92, id, &pre, &post, 3)));
        ledger.attribute_attached_outcomes();
        let archived = ledger.recent.back().unwrap();
        assert_eq!(
            archived.envelope.empirical_closure,
            EmpiricalClosure::Measured
        );
        assert!(archived.envelope.attributed_outcome.is_none());
        assert!(
            super::learning_episode_ready(archived, 13),
            "descriptive imported window cannot deadlock learning finality"
        );
    }

    #[test]
    fn attaching_to_an_episodic_envelope_that_left_recent_moves_the_revision_token() {
        let mut ledger = DecisionLedger::new();
        let first = applied_episode(&mut ledger, 10);
        for cycle in 11..=(10 + MAX_RECENT_DECISIONS as u64) {
            applied_episode(&mut ledger, cycle);
        }
        assert!(
            ledger.recent().iter().all(|episode| episode.id != first.id),
            "the oldest recent slot must have rolled off"
        );
        assert!(
            ledger
                .episodic()
                .iter()
                .any(|episode| episode.id == first.id),
            "episodic still holds the measurement's envelope"
        );
        let before = ledger.revision();
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        assert!(ledger.attach_observed_outcome(measured(9, first.id, &pre, &post, 3)));
        assert_ne!(
            ledger.revision(),
            before,
            "an attach that only reaches episodic must still invalidate a cache"
        );
    }

    /// `attribute_attached_outcomes` unconditionally recomputed every attached
    /// envelope's attribution from `attached_observed_outcomes()` — the
    /// current live cohort — every time it ran. That cohort is bounded
    /// (`recent`/`episodic`, 64/128) and silently evicts. So when a rival
    /// decision's envelope aged out of the cohort, the next recompute raised
    /// the surviving decision's confidence with zero new evidence, purely
    /// because history was forgotten. That contradicts the causal-honesty
    /// discounting this project already applies elsewhere (causal_graph.rs,
    /// Pearl 2009): an attribution must never become more confident because a
    /// rival decision was forgotten.
    #[test]
    fn forgetting_a_rival_must_never_raise_the_survivors_confidence() {
        let mut ledger = DecisionLedger::new();
        // The rival: `imported` so it is never authority-eligible and lives
        // only in `recent` (episodic never gets a copy), which makes it easy
        // to age out on its own without touching `a`'s envelope.
        let mut rival_events = CycleDecisionEvents::default();
        rival_events.push(ActuatorDecisionEvent::imported(
            "boost:Editor",
            "Editor:pid:900",
            10,
            ActuatorDecisionOutcome::Applied,
            "external decision, not Apollo's",
        ));
        let rival = ledger.ingest_cycle_events(&mut rival_events).remove(0);
        let a = applied_episode(&mut ledger, 10);

        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        assert!(ledger.attach_observed_outcome(measured(7, a.id, &pre, &post, 3)));
        assert!(ledger.attach_observed_outcome(measured(8, rival.id, &pre, &post, 3)));

        ledger.attribute_attached_outcomes();
        let discounted = match ledger
            .attributed_outcome(a.id)
            .expect("a was attributed")
            .attribution_confidence()
        {
            AttributionConfidence::Known(value) => value,
            AttributionConfidence::Unknown => panic!("a's window is attributable"),
        };
        assert!(
            discounted < 0.93,
            "an overlapping rival must discount confidence below raw quality"
        );

        // Age the rival out of `recent`. It has no episodic copy, so this
        // removes it from the ledger entirely. Exactly MAX_RECENT_DECISIONS - 1
        // pushes evict only the rival (oldest) and leave `a` (pushed second)
        // in place — one more would evict `a` too.
        for i in 0..(MAX_RECENT_DECISIONS as u64 - 1) {
            applied_episode(&mut ledger, 11 + i);
        }
        assert!(
            ledger.recent().iter().all(|episode| episode.id != rival.id),
            "the rival must have aged out of recent"
        );
        assert!(
            ledger
                .episodic()
                .iter()
                .all(|episode| episode.id != rival.id),
            "an imported decision was never authority-eligible for episodic"
        );
        assert!(
            ledger.recent().iter().any(|episode| episode.id == a.id),
            "a must still be present to make this a fair comparison"
        );

        ledger.attribute_attached_outcomes();
        let after_forgetting = match ledger
            .attributed_outcome(a.id)
            .expect("a is still attributed")
            .attribution_confidence()
        {
            AttributionConfidence::Known(value) => value,
            AttributionConfidence::Unknown => panic!("a's window is still attributable"),
        };
        assert!(
            after_forgetting <= discounted,
            "a's confidence rose from {discounted} to {after_forgetting} purely because \
             the rival aged out of the bounded cohort — no new evidence justified that"
        );

        let persisted = serde_json::to_string(&ledger).expect("serialize frozen attribution");
        assert!(
            persisted.contains("attributed_outcome"),
            "the frozen attribution must reach the persisted ledger"
        );
        let persisted_value: serde_json::Value =
            serde_json::from_str(&persisted).expect("decode persisted ledger");
        let restored_envelope: DecisionEnvelope = serde_json::from_value(
            persisted_value["recent"]
                .as_array()
                .expect("recent decisions persist")
                .iter()
                .find(|episode| episode["id"] == serde_json::json!(a.id))
                .expect("a persists in recent")["envelope"]
                .clone(),
        )
        .expect("decode persisted envelope");
        assert!(
            restored_envelope
                .attributed_outcome
                .as_ref()
                .zip(restored_envelope.observed_outcome.as_ref())
                .is_some_and(|(attributed, observed)| attributed.matches_observed(observed)),
            "the persisted attribution must remain consistent with its observation"
        );
        assert_eq!(
            restored_envelope
                .observed_outcome
                .as_ref()
                .expect("a persists its observation")
                .validate(),
            Ok(()),
            "a JSON-round-tripped observation must validate before restore canonicalizes it"
        );
        assert!(
            restored_envelope.bounded(a.id).attributed_outcome.is_some(),
            "normalizing a consistent persisted envelope must retain attribution"
        );
        let mut restored: DecisionLedger =
            serde_json::from_str(&persisted).expect("restore frozen attribution");
        restored.attribute_attached_outcomes();
        match restored
            .attributed_outcome(a.id)
            .map(|row| row.attribution_confidence())
        {
            Some(AttributionConfidence::Known(after_restart)) => assert!(
                after_restart <= discounted,
                "confidence rose after forgetting a rival"
            ),
            Some(AttributionConfidence::Unknown) | None => {
                // The legacy JSON checkpoint may not preserve all the exact
                // float bits of the original attribution. Keep the original
                // measurement but refuse retrospective causal confidence.
                let retained = restored
                    .recent
                    .iter()
                    .find(|row| row.id == a.id)
                    .expect("raw measurement retained after restart");
                assert!(retained.envelope.observed_outcome.is_some());
                assert_eq!(
                    retained.envelope.empirical_closure,
                    EmpiricalClosure::Censored
                );
            }
        }
    }

    #[test]
    fn a_restored_outcome_without_provenance_is_legacy_unknown_not_local() {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        let outcome = measured(9, DecisionId(11), &pre, &post, 3);
        let mut patched = serde_json::to_value(&outcome).expect("serialise");
        patched
            .as_object_mut()
            .expect("object")
            .remove("provenance");
        patched.as_object_mut().expect("object").remove("tier");
        let restored: ObservedOutcome =
            serde_json::from_value(patched).expect("missing fields still deserialise");
        assert_eq!(
            restored.provenance(),
            EvidenceProvenance::LegacyUnknown,
            "ObservedLocal as the serde default would recreate the Bronze bypass"
        );
        assert_eq!(restored.tier(), EvidenceTier::Bronze);
        assert_eq!(restored.validate(), Ok(()));
    }

    #[test]
    fn dispositions_follow_the_ledger_correlation_not_the_family() {
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        let metadata = crate::engine::exploration_scheduler::ExplorationMetadata {
            correlation: ProbeCorrelation(11),
            family: ActuatorFamily::MarkovPrewarm,
            key: crate::engine::exploration_scheduler::ExplorationKey {
                family: ActuatorFamily::MarkovPrewarm,
                mode: crate::engine::exploration_scheduler::ExplorationMode::Treatment,
                arm: crate::engine::exploration_scheduler::ExplorationArm::MarkovCacheOnly,
                action_class: crate::engine::exploration_scheduler::ActionClass::MarkovPredictedApp,
                context: crate::engine::exploration_scheduler::ExplorationContext::General,
            },
            arm: crate::engine::exploration_scheduler::ExplorationArm::MarkovCacheOnly,
            treatment: true,
            committed: true,
            cancelled: None,
        };
        events.push(
            ActuatorDecisionEvent::local(
                "markov_prewarm:predicted_app",
                "Safari",
                9,
                ActuatorDecisionOutcome::Applied,
                "focus-markov",
                "cache-only",
            )
            .with_exploration(metadata),
        );
        assert_eq!(ledger.ingest_cycle_events(&mut events).len(), 1);
        let dispositions = ledger
            .dispositions_for_ledger_correlation(ProbeCorrelation(11).ledger_correlation_id());
        assert_eq!(dispositions, vec![ExecutionDisposition::Applied]);
        assert!(ledger
            .dispositions_for_ledger_correlation(ProbeCorrelation(12).ledger_correlation_id())
            .is_empty());
    }

    #[test]
    fn proposal_eviction_expires_the_oldest_pending_decision() {
        let mut ledger = DecisionLedger::new();
        let first = ledger.propose(DecisionProposal::default());
        for _ in 1..MAX_PENDING_DECISIONS {
            ledger.propose(DecisionProposal::default());
        }
        ledger.propose(DecisionProposal::default());

        assert!(ledger.pending(first).is_none());
        assert_eq!(ledger.recent().len(), 1);
        assert_eq!(ledger.recent().front().unwrap().envelope.id, first);
        assert_eq!(
            ledger.recent().front().unwrap().envelope.lifecycle,
            DecisionLifecycle::Expired
        );
    }

    #[test]
    fn round_trip_preserves_valid_serialized_fifo_order() {
        let mut ledger = DecisionLedger::new();
        let first = ledger.propose(DecisionProposal {
            action_key: "first".to_string(),
            proposed_cycle: 100,
            ..DecisionProposal::default()
        });
        let second = ledger.propose(DecisionProposal {
            action_key: "second".to_string(),
            proposed_cycle: 0,
            ..DecisionProposal::default()
        });
        for _ in 2..MAX_PENDING_DECISIONS {
            ledger.propose(DecisionProposal::default());
        }
        let serialized = serde_json::to_string(&ledger).unwrap();
        let mut restored: DecisionLedger = serde_json::from_str(&serialized).unwrap();

        restored.propose(DecisionProposal::default());

        assert!(restored.pending(first).is_none());
        assert!(restored.pending(second).is_some());
    }

    #[test]
    fn expiry_closes_only_due_pending_decisions() {
        let mut ledger = DecisionLedger::new();
        let due = ledger.propose(DecisionProposal {
            expires_cycle: 5,
            ..DecisionProposal::default()
        });
        let future = ledger.propose(DecisionProposal {
            expires_cycle: 6,
            ..DecisionProposal::default()
        });

        assert_eq!(ledger.expire(5), 1);
        assert!(ledger.pending(due).is_none());
        assert!(ledger.pending(future).is_some());
        assert_eq!(
            ledger.recent().front().unwrap().envelope.lifecycle,
            DecisionLifecycle::Expired
        );
    }

    #[test]
    fn unattributed_applied_receipts_are_excluded_from_authority_learning() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal::default());

        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 42,
                disposition: ExecutionDisposition::Applied,
                ..ExecutionReceipt::default()
            },
        ));
        let episode = ledger.settle(id, 1).unwrap();

        assert!(!episode.authority_eligible);
        assert_eq!(ledger.unattributed_applied_total(), 1);
        assert_eq!(ledger.recent().len(), 1);
        assert!(ledger.episodic().is_empty());
    }

    #[test]
    fn empty_local_receipt_attribution_is_counted_as_unattributed() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal::default());

        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 43,
                attribution: Some(ReceiptAttribution::local("")),
                ..ExecutionReceipt::default()
            },
        ));

        assert_eq!(ledger.unattributed_applied_total(), 1);
        assert!(ledger.settle(id, 1).is_some());
        assert!(ledger.episodic().is_empty());
    }

    #[test]
    fn reject_veto_and_block_close_decisions_without_execution() {
        let mut ledger = DecisionLedger::new();
        let rejected = ledger.propose(DecisionProposal::default());
        let vetoed = ledger.propose(DecisionProposal::default());
        let blocked = ledger.propose(DecisionProposal::default());

        assert!(ledger.reject(rejected, "policy"));
        assert!(ledger.veto(vetoed, "safety"));
        assert!(ledger.block(blocked, "actuation-broker"));

        assert_eq!(
            ledger.pending(rejected).unwrap().lifecycle,
            DecisionLifecycle::Rejected
        );
        assert_eq!(
            ledger.pending(vetoed).unwrap().lifecycle,
            DecisionLifecycle::Vetoed
        );
        assert_eq!(
            ledger.pending(blocked).unwrap().lifecycle,
            DecisionLifecycle::Blocked
        );
        assert!(ledger.settle(rejected, 1).is_some());
        assert!(ledger.settle(vetoed, 1).is_some());
        assert!(ledger.settle(blocked, 1).is_some());
        assert!(ledger.episodic().is_empty());
    }

    #[test]
    fn concurrent_actions_keep_independent_receipts() {
        let mut ledger = DecisionLedger::new();
        let first = ledger.propose(DecisionProposal {
            action_key: "nice:101".to_string(),
            ..DecisionProposal::default()
        });
        let second = ledger.propose(DecisionProposal {
            action_key: "jetsam:202".to_string(),
            ..DecisionProposal::default()
        });

        assert!(ledger.record_execution(
            first,
            ExecutionReceipt {
                receipt_id: 1,
                disposition: ExecutionDisposition::Applied,
                attribution: Some(ReceiptAttribution::local("actuation-broker")),
                ..ExecutionReceipt::default()
            },
        ));
        assert!(ledger.record_execution(
            second,
            ExecutionReceipt {
                receipt_id: 2,
                disposition: ExecutionDisposition::Failed,
                ..ExecutionReceipt::default()
            },
        ));
        assert!(ledger.settle(first, 3).is_some());
        assert!(ledger.settle(second, 3).is_some());

        assert_eq!(ledger.pending_len(), 0);
        assert_eq!(ledger.recent().len(), 2);
        assert_eq!(ledger.episodic().len(), 1);
        assert_eq!(ledger.recent()[0].envelope.id, first);
        assert_eq!(ledger.recent()[1].envelope.id, second);
    }

    #[test]
    fn serde_defaults_restore_a_bounded_pending_order() {
        let serialized = serde_json::json!({
            "next_id": 7,
            "pending": {
                "7": {
                    "id": 7,
                    "expires_cycle": 1,
                }
            }
        })
        .to_string();

        let mut restored: DecisionLedger = serde_json::from_str(&serialized).unwrap();
        let empty: DecisionLedger = serde_json::from_str("{}").unwrap();

        assert_eq!(restored.pending_len(), 1);
        assert_eq!(restored.expire(1), 1);
        assert_eq!(empty.pending_len(), 0);
        assert!(empty.recent().is_empty());
        assert!(empty.episodic().is_empty());
    }

    #[test]
    fn execution_can_be_marked_before_its_receipt_arrives() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal::default());

        assert!(ledger.begin_execution(id));
        assert_eq!(
            ledger.pending(id).unwrap().lifecycle,
            DecisionLifecycle::Executing
        );
        assert!(ledger.record_execution(id, ExecutionReceipt::default()));
        assert_eq!(
            ledger.pending(id).unwrap().lifecycle,
            DecisionLifecycle::Applied
        );
    }

    #[test]
    fn imported_receipts_remain_descriptive_only() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal::default());

        assert!(ledger.record_execution(
            id,
            ExecutionReceipt {
                receipt_id: 8,
                attribution: Some(ReceiptAttribution::Imported),
                ..ExecutionReceipt::default()
            },
        ));
        let episode = ledger.settle(id, 2).unwrap();

        assert!(!episode.authority_eligible);
        assert_eq!(ledger.unattributed_applied_total(), 0);
        assert!(ledger.episodic().is_empty());
    }

    #[test]
    fn receipt_after_a_gate_closure_is_not_treated_as_a_duplicate() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal::default());
        assert!(ledger.block(id, "safety"));

        assert!(!ledger.record_execution(id, ExecutionReceipt::default()));
        assert_eq!(ledger.duplicate_receipts_total(), 0);
        assert_eq!(
            ledger.pending(id).unwrap().lifecycle,
            DecisionLifecycle::Blocked
        );
    }

    #[test]
    fn proposal_bounds_alternatives_and_adviser_contributions() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal {
            alternatives: (0..=MAX_CANDIDATE_ALTERNATIVES)
                .map(|index| CandidateAlternative {
                    action_key: format!("candidate-{index}"),
                    ..CandidateAlternative::default()
                })
                .collect(),
            adviser_contributions: (0..=MAX_ADVISER_CONTRIBUTIONS)
                .map(|index| AdviserContribution {
                    adviser: format!("adviser-{index}"),
                    ..AdviserContribution::default()
                })
                .collect(),
            predictions: (0..=MAX_PREDICTIONS)
                .map(|index| PredictionRecord {
                    source: format!("source-{index}"),
                    expected_utility: if index == 0 { f64::NAN } else { 0.1 },
                    uncertainty: 0.2,
                    horizon_cycles: 10,
                    positive_probability: Some(if index == 0 { 1.5 } else { 0.6 }),
                    binary_target: Some(BinaryPredictionTarget::Effective),
                })
                .collect(),
            ..DecisionProposal::default()
        });

        let envelope = ledger.pending(id).unwrap();
        assert_eq!(envelope.alternatives.len(), MAX_CANDIDATE_ALTERNATIVES);
        assert_eq!(
            envelope.adviser_contributions.len(),
            MAX_ADVISER_CONTRIBUTIONS
        );
        assert_eq!(envelope.predictions.len(), MAX_PREDICTIONS);
        assert_eq!(envelope.predictions[0].positive_probability, None);
        assert_eq!(envelope.predictions[0].uncertainty, 0.0);
        assert_eq!(
            envelope.predictions[1].binary_target,
            Some(BinaryPredictionTarget::Effective)
        );
    }

    #[test]
    fn expiry_preserves_an_existing_terminal_gate_outcome() {
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal {
            expires_cycle: 2,
            ..DecisionProposal::default()
        });
        assert!(ledger.veto(id, "safety"));

        assert_eq!(ledger.expire(2), 0);
        assert_eq!(
            ledger.pending(id).unwrap().lifecycle,
            DecisionLifecycle::Vetoed
        );
    }

    #[test]
    fn restore_without_order_evicts_the_oldest_proposal_first() {
        let mut pending = serde_json::Map::new();
        for raw_id in 1..=MAX_PENDING_DECISIONS as u64 {
            pending.insert(
                raw_id.to_string(),
                serde_json::json!({
                    "id": raw_id,
                    "proposed_cycle": (raw_id - 1) / 2,
                }),
            );
        }
        let serialized = serde_json::json!({
            "next_id": MAX_PENDING_DECISIONS,
            "pending": pending,
        })
        .to_string();
        let mut restored: DecisionLedger = serde_json::from_str(&serialized).unwrap();

        restored.propose(DecisionProposal::default());

        assert!(restored.pending(DecisionId(1)).is_none());
        assert!(restored.pending(DecisionId(2)).is_some());
    }

    #[test]
    fn oversized_reconstruction_selects_a_bounded_recent_window_before_ordering() {
        let mut pending = std::collections::HashMap::new();
        for raw_id in 1..=(MAX_PENDING_DECISIONS as u64 + 1) {
            pending.insert(
                DecisionId(raw_id),
                DecisionEnvelope {
                    id: DecisionId(raw_id),
                    proposed_cycle: raw_id,
                    ..DecisionEnvelope::default()
                },
            );
        }

        let reconstructed = select_reconstructed_pending(pending);

        assert_eq!(reconstructed.len(), MAX_PENDING_DECISIONS);
        assert_eq!(reconstructed.first().unwrap().0, DecisionId(2));
        assert_eq!(
            reconstructed.last().unwrap().0,
            DecisionId(MAX_PENDING_DECISIONS as u64 + 1)
        );
    }

    #[test]
    fn oversized_restore_retains_only_the_newest_bounded_pending_window() {
        let mut pending = serde_json::Map::new();
        for raw_id in 1..=(MAX_PENDING_DECISIONS as u64 + 1) {
            pending.insert(
                raw_id.to_string(),
                serde_json::json!({
                    "id": raw_id,
                    "proposed_cycle": raw_id,
                }),
            );
        }
        let serialized = serde_json::json!({ "pending": pending }).to_string();

        let restored: DecisionLedger = serde_json::from_str(&serialized).unwrap();

        assert_eq!(restored.pending_len(), MAX_PENDING_DECISIONS);
        assert!(restored.pending(DecisionId(1)).is_none());
        assert!(restored
            .pending(DecisionId(MAX_PENDING_DECISIONS as u64 + 1))
            .is_some());
    }

    #[test]
    fn exhausted_id_high_water_mark_does_not_overwrite_a_live_decision() {
        let max_id = u64::MAX;
        let serialized = serde_json::json!({
            "next_id": max_id,
            "pending": {
                max_id.to_string(): {
                    "id": max_id,
                    "action_key": "existing",
                }
            }
        })
        .to_string();
        let mut restored: DecisionLedger = serde_json::from_str(&serialized).unwrap();

        let new_id = restored.propose(DecisionProposal {
            action_key: "new".to_string(),
            ..DecisionProposal::default()
        });

        assert_ne!(new_id, DecisionId(max_id));
        assert_eq!(
            restored.pending(DecisionId(max_id)).unwrap().action_key,
            "existing"
        );
        assert_eq!(restored.pending(new_id).unwrap().action_key, "new");
    }

    #[test]
    fn wrapped_allocation_skips_recent_episodic_and_learning_outbox_ids() {
        let mut ledger = DecisionLedger::new();
        ledger.next_id = u64::MAX;
        ledger.recent.push_back(ResolvedDecisionEpisode {
            id: DecisionId(1),
            ..ResolvedDecisionEpisode::default()
        });
        ledger.episodic.push_back(ResolvedDecisionEpisode {
            id: DecisionId(2),
            ..ResolvedDecisionEpisode::default()
        });
        ledger.learning_pending.push_back(ResolvedDecisionEpisode {
            id: DecisionId(3),
            ..ResolvedDecisionEpisode::default()
        });

        let new_id = ledger.propose(DecisionProposal::default());

        assert_eq!(new_id, DecisionId(4));
    }

    #[test]
    fn cycle_events_close_every_supported_lifecycle_with_decision_ids() {
        let mut events = CycleDecisionEvents::default();
        for outcome in [
            ActuatorDecisionOutcome::Applied,
            ActuatorDecisionOutcome::Blocked,
            ActuatorDecisionOutcome::Failed,
            ActuatorDecisionOutcome::NoOp,
            ActuatorDecisionOutcome::Reverted,
            ActuatorDecisionOutcome::Rejected,
            ActuatorDecisionOutcome::Vetoed,
            ActuatorDecisionOutcome::Expired,
        ] {
            assert!(events.push(ActuatorDecisionEvent::local(
                format!("test:{outcome:?}"),
                "pid:42",
                7,
                outcome,
                "test-actuator",
                "focused lifecycle test",
            )));
        }
        let mut ledger = DecisionLedger::new();

        let episodes = ledger.ingest_cycle_events(&mut events);

        assert!(events.is_empty());
        assert_eq!(episodes.len(), 8);
        assert!(episodes.iter().all(|episode| episode.id.0 > 0));
        assert_eq!(
            episodes
                .iter()
                .map(|episode| episode.envelope.lifecycle)
                .collect::<Vec<_>>(),
            vec![
                DecisionLifecycle::Applied,
                DecisionLifecycle::Blocked,
                DecisionLifecycle::Failed,
                DecisionLifecycle::NoOp,
                DecisionLifecycle::Reverted,
                DecisionLifecycle::Rejected,
                DecisionLifecycle::Vetoed,
                DecisionLifecycle::Expired,
            ]
        );
        assert!(episodes[0].authority_eligible);
        assert!(episodes[0].envelope.receipt.is_some());
        assert!(episodes[1].envelope.receipt.is_some());
        assert!(episodes[5].envelope.receipt.is_none());
    }

    #[test]
    fn cycle_event_buffer_is_bounded_and_reports_drops() {
        let mut events = CycleDecisionEvents::default();
        for index in 0..MAX_CYCLE_DECISION_EVENTS {
            assert!(events.push(ActuatorDecisionEvent::local(
                format!("bounded:{index}"),
                "host",
                1,
                ActuatorDecisionOutcome::NoOp,
                "test",
                "bounded",
            )));
        }

        assert!(!events.push(ActuatorDecisionEvent::local(
            "bounded:overflow",
            "host",
            1,
            ActuatorDecisionOutcome::NoOp,
            "test",
            "bounded",
        )));
        assert_eq!(events.len(), MAX_CYCLE_DECISION_EVENTS);
        assert_eq!(events.dropped_total(), 1);
    }

    #[test]
    fn cycle_event_mutation_preserves_order_and_drop_accounting() {
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "first:action",
            "first-target",
            7,
            ActuatorDecisionOutcome::Pending,
            "test",
            "first",
        ));
        events.push(ActuatorDecisionEvent::local(
            "second:action",
            "second-target",
            7,
            ActuatorDecisionOutcome::Applied,
            "test",
            "second",
        ));
        events.record_dropped(3);

        let mut visited = 0;
        events.for_each_event_mut(|event| {
            visited += 1;
            event.detail.push_str(":annotated");
        });

        assert_eq!(visited, 2);
        assert_eq!(events.dropped_total(), 3);
        assert_eq!(events.as_slice()[0].proposal.action_key, "first:action");
        assert_eq!(events.as_slice()[1].proposal.action_key, "second:action");
        assert_eq!(events.as_slice()[0].detail, "first:annotated");
        assert_eq!(events.as_slice()[1].detail, "second:annotated");
    }

    #[test]
    fn imported_cycle_event_cannot_gain_local_learning_authority() {
        let mut events = CycleDecisionEvents::default();
        assert!(events.push(ActuatorDecisionEvent::imported(
            "chromium_purge:purgeable_renderer",
            "pid:77",
            4,
            ActuatorDecisionOutcome::Applied,
            "imported receipt",
        )));
        let mut ledger = DecisionLedger::new();

        let episode = ledger.ingest_cycle_events(&mut events).remove(0);

        assert!(!episode.authority_eligible);
        assert!(ledger.episodic().is_empty());
    }

    #[test]
    fn rejected_cycle_event_retains_local_terminal_attribution() {
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "boost:Editor",
            "Editor:pid:42",
            9,
            ActuatorDecisionOutcome::Rejected,
            "dispatch-filter",
            "controlled holdout",
        ));

        let episode = DecisionLedger::new()
            .ingest_cycle_events(&mut events)
            .pop()
            .expect("settled rejection");

        assert_eq!(
            episode.envelope.terminal_attribution,
            Some(ReceiptAttribution::local("dispatch-filter"))
        );
        assert!(!episode.authority_eligible);
    }

    #[test]
    fn coordinated_event_uses_distinct_applied_families_without_quadratic_pairing() {
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "freeze:background",
            "worker:pid:1",
            12,
            ActuatorDecisionOutcome::Applied,
            "broker",
            "applied",
        ));
        events.push(ActuatorDecisionEvent::local(
            "predictive_purge:maintenance",
            "host",
            12,
            ActuatorDecisionOutcome::Applied,
            "maintenance",
            "applied",
        ));
        events.push(ActuatorDecisionEvent::local(
            "freeze:other",
            "worker:pid:2",
            12,
            ActuatorDecisionOutcome::Applied,
            "broker",
            "applied",
        ));

        let event = coordinated_action_event(&events, 12).expect("multi-family cohort");

        assert_eq!(
            event.proposal.action_key,
            "coordinated:freeze+predictive_purge"
        );
        assert_eq!(event.outcome, ActuatorDecisionOutcome::Applied);
        assert_eq!(event.proposal.hierarchy.cohort, 12);
    }

    #[test]
    fn pass21_coordinated_root_must_not_promote_imported_rsi_overlay_or_late_async_as_physical_pair(
    ) {
        // main.rs pushes RSI overlays into this SAME CycleDecisionEvents
        // before invoking coordinated_action_event. An imported RSI canary
        // signal is not a second locally executed XNU treatment.
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "boost:Editor",
            "Editor:pid:321",
            27,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "native readback",
        ));
        events.push(ActuatorDecisionEvent::imported(
            "rsi:zone_alpha@delta",
            "candidate:88",
            27,
            ActuatorDecisionOutcome::Applied,
            "canary treatment overlay",
        ));
        assert!(
            coordinated_action_event(&events, 27).is_none(),
            "imported overlay is observational, never a second native Applied cohort member"
        );

        // A terminal async delivery from an earlier proposal cannot share
        // this tick's strict preaction baseline with a new native write.
        let mut async_late = ActuatorDecisionEvent::local(
            "predictive_purge:maintenance",
            "host",
            26,
            ActuatorDecisionOutcome::Applied,
            "async-worker",
            "completed now",
        );
        async_late.observed_cycle = 27;
        async_late.asynchronous_command = true;
        let mut late_events = CycleDecisionEvents::default();
        late_events.push(ActuatorDecisionEvent::local(
            "boost:Editor",
            "Editor:pid:321",
            27,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "native readback",
        ));
        late_events.push(async_late);
        assert!(
            coordinated_action_event(&late_events, 27).is_none(),
            "a late async completion has no same-cycle physical preaction baseline"
        );

        // Conversely, TWO separately locally executed actions in the same
        // cycle retain a correctly scoped composite observation.
        late_events.push(ActuatorDecisionEvent::local(
            "freeze:other",
            "Worker:pid:999",
            27,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "native ACK",
        ));
        let valid = coordinated_action_event(&late_events, 27)
            .expect("two same-cycle native local applications are a valid aggregate");
        assert_eq!(valid.proposal.action_key, "coordinated:boost+freeze");
        assert_eq!(valid.proposal.hierarchy.cohort, 27);
    }

    #[test]
    fn pass21_coordinated_receipt_must_not_collapse_distinct_pid_treatments_of_same_family() {
        let mut events = CycleDecisionEvents::default();
        for (name, target) in [
            ("boost:Editor", "Editor:pid:100"),
            ("boost:Editor", "Editor:pid:200"),
            ("freeze:Worker", "Worker:pid:300"),
        ] {
            events.push(ActuatorDecisionEvent::local(
                name,
                target,
                42,
                ActuatorDecisionOutcome::Applied,
                "actuation-broker",
                "separately applied native treatment",
            ));
        }
        assert!(coordinated_action_event(&events, 42).is_none(),
            "two separate PID incarnations of the same Boost family cannot disappear into a fabricated two-member coordinated treatment");
        // The owner can still give each real root its own exact receipt.
        // One physical member per family is a legitimate composite.
        let mut single_per_family = CycleDecisionEvents::default();
        for event in events
            .as_slice()
            .iter()
            .take(1)
            .chain(events.as_slice().iter().skip(2))
        {
            single_per_family.push(event.clone());
        }
        let compound = coordinated_action_event(&single_per_family, 42)
            .expect("one exact original local applied receipt per actuator family");
        assert_eq!(compound.proposal.action_key, "coordinated:boost+freeze");
    }

    #[test]
    fn pass21_coordinated_composite_must_not_truncate_member_identity_when_target_is_bounded() {
        let mut events = CycleDecisionEvents::default();
        for (family, byte) in [("boost", 'B'), ("freeze", 'F'), ("throttle", 'T')] {
            events.push(ActuatorDecisionEvent::local(
                format!("{family}:{}", byte.to_string().repeat(120)),
                format!("process:pid:{}", byte as u32),
                77,
                ActuatorDecisionOutcome::Applied,
                "actuation-broker",
                "real isolated local receipt",
            ));
        }
        let total_member_bytes = events
            .as_slice()
            .iter()
            .map(|event| event.proposal.action_key.len())
            .sum::<usize>()
            + events.len()
            - 1;
        assert!(total_member_bytes > super::MAX_TARGET_CHARS);
        assert!(coordinated_action_event(&events, 77).is_none(),
            "a bounded composite cannot credit three real members while silently omitting an unrepresentable action from its identity");

        let mut short = CycleDecisionEvents::default();
        for (family, pid) in [("boost", 100), ("freeze", 200)] {
            short.push(ActuatorDecisionEvent::local(
                format!("{family}:Editor"),
                format!("pid:{pid}"),
                77,
                ActuatorDecisionOutcome::Applied,
                "actuation-broker",
                "native ACK",
            ));
        }
        let valid = coordinated_action_event(&short, 77).expect("bounded exact member set");
        assert_eq!(
            valid.proposal.target,
            format!(
                "{}{}",
                super::coordinated_member_signature("boost:Editor", "pid:100"),
                super::coordinated_member_signature("freeze:Editor", "pid:200"),
            )
        );
    }

    #[test]
    fn pass21_coordinated_physical_membership_must_distinguish_same_action_names_across_pids() {
        let composite = |pid: u32| {
            let mut events = CycleDecisionEvents::default();
            events.push(ActuatorDecisionEvent::local(
                "boost:Editor",
                format!("Editor:pid:{pid}"),
                87,
                ActuatorDecisionOutcome::Applied,
                "actuation-broker",
                "native ACK",
            ));
            events.push(ActuatorDecisionEvent::local(
                "freeze:Worker",
                "Worker:pid:700",
                87,
                ActuatorDecisionOutcome::Applied,
                "actuation-broker",
                "native ACK",
            ));
            coordinated_action_event(&events, 87).expect("valid local two-family cohort")
        };
        let original = composite(101);
        let different_pid = composite(202);
        assert_eq!(
            original.proposal.action_key, different_pid.proposal.action_key,
            "human-readable action families may be identical"
        );
        assert_ne!(original.proposal.target, different_pid.proposal.target,
            "two different physical PID memberships must not be assigned the same composite identity");
        assert_eq!(original.outcome, ActuatorDecisionOutcome::Applied);
    }

    #[test]
    fn pending_without_correlation_is_rejected_without_an_execution_receipt() {
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "markov_prewarm:predicted_app",
            "Terminal",
            4,
            ActuatorDecisionOutcome::Pending,
            "focus-markov",
            "teacher evidence",
        ));

        let episodes = ledger.ingest_cycle_events(&mut events);
        assert_eq!(episodes.len(), 1);
        assert!(episodes[0].envelope.receipt.is_none());
        assert_eq!(episodes[0].envelope.lifecycle, DecisionLifecycle::Rejected);
        assert_eq!(
            episodes[0].envelope.terminal_reason,
            "pending event missing correlation"
        );
        assert!(!episodes[0].authority_eligible);
    }

    #[test]
    fn pending_command_completion_reuses_one_decision_id_across_cycles() {
        let mut ledger = DecisionLedger::new();
        let mut launched = CycleDecisionEvents::default();
        launched.push(
            ActuatorDecisionEvent::local(
                "predictive_purge:maintenance",
                "host",
                7,
                ActuatorDecisionOutcome::Pending,
                "maintenance-purge",
                "queued for asynchronous completion",
            )
            .with_correlation(41),
        );

        assert!(ledger.ingest_cycle_events(&mut launched).is_empty());
        let pending_id = ledger
            .pending_for_correlation(41)
            .expect("queued command must retain one pending decision");

        let mut completed = CycleDecisionEvents::default();
        completed.push(
            ActuatorDecisionEvent::local(
                "predictive_purge:maintenance",
                "host",
                9,
                ActuatorDecisionOutcome::Applied,
                "async-command-completion",
                "exit status 0",
            )
            .with_correlation(41),
        );
        let episodes = ledger.ingest_cycle_events(&mut completed);

        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].id, pending_id);
        assert_eq!(episodes[0].envelope.proposed_cycle, 7);
        assert_eq!(episodes[0].settled_cycle, 9);
        assert!(episodes[0].authority_eligible);
        assert!(ledger.pending_for_correlation(41).is_none());
    }

    #[test]
    fn typed_async_completion_requires_original_pending_after_expiry_restart_and_replay() {
        fn launch(correlation: u64, cycle: u64) -> ActuatorDecisionEvent {
            ActuatorDecisionEvent::local(
                "predictive_purge:test",
                "host",
                cycle,
                ActuatorDecisionOutcome::Pending,
                "test-async-command",
                "queued",
            )
            .with_correlation(correlation)
            .with_async_command()
            .with_expiry(cycle + 2)
        }
        fn complete(correlation: u64, cycle: u64, source: &str) -> ActuatorDecisionEvent {
            ActuatorDecisionEvent::local(
                "predictive_purge:test",
                "host",
                cycle,
                ActuatorDecisionOutcome::Applied,
                source,
                "physical worker exit 0",
            )
            .with_correlation(correlation)
            .with_async_command()
        }
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(launch(111, 7));
        assert!(ledger.ingest_cycle_events(&mut events).is_empty());
        let id = ledger.pending_for_correlation(111).unwrap();
        events.push(complete(111, 8, "test-async-command"));
        let accepted = ledger.ingest_cycle_events(&mut events);
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].id, id);
        assert!(accepted[0].authority_eligible);
        // Same reported physical completion cannot now create a second action.
        events.push(complete(111, 9, "test-async-command"));
        let replay = ledger.ingest_cycle_events(&mut events);
        assert_eq!(replay[0].envelope.lifecycle, DecisionLifecycle::Rejected);
        assert!(replay[0].envelope.receipt.is_none());

        events.push(launch(112, 10));
        ledger.ingest_cycle_events(&mut events);
        assert_eq!(ledger.expire(12), 1);
        events.push(complete(112, 13, "test-async-command"));
        let expired = ledger.ingest_cycle_events(&mut events);
        assert_eq!(expired[0].envelope.lifecycle, DecisionLifecycle::Rejected);
        assert!(!expired[0].authority_eligible);

        events.push(launch(113, 14));
        ledger.ingest_cycle_events(&mut events);
        let persisted = serde_json::to_string(&ledger).unwrap();
        let mut restored: DecisionLedger = serde_json::from_str(&persisted).unwrap();
        assert_eq!(restored.abandon_pending_on_restart(15), 1);
        events.push(complete(113, 16, "test-async-command"));
        let after_restart = restored.ingest_cycle_events(&mut events);
        assert_eq!(
            after_restart[0].envelope.lifecycle,
            DecisionLifecycle::Rejected
        );
        assert!(after_restart[0].envelope.receipt.is_none());
    }

    #[test]
    fn typed_async_poison_can_expire_without_starving_unrelated_pending_jobs() {
        let mut ledger = DecisionLedger::new();
        for n in 1..=super::MAX_PENDING_DECISIONS as u64 {
            let correlation = n + 2_000;
            let mut events = CycleDecisionEvents::default();
            events.push(
                ActuatorDecisionEvent::local(
                    "predictive_purge:test",
                    "host",
                    1,
                    ActuatorDecisionOutcome::Pending,
                    "test-async-command",
                    "queued",
                )
                .with_correlation(correlation)
                .with_async_command()
                .with_expiry(3),
            );
            assert!(ledger.ingest_cycle_events(&mut events).is_empty());
            events.push(
                ActuatorDecisionEvent::local(
                    "predictive_purge:test",
                    "wrong-host",
                    2,
                    ActuatorDecisionOutcome::Applied,
                    "test-async-command",
                    "mismatched target",
                )
                .with_correlation(correlation)
                .with_async_command(),
            );
            let mismatch = ledger.ingest_cycle_events(&mut events);
            assert_eq!(mismatch[0].envelope.lifecycle, DecisionLifecycle::Rejected);
            assert_eq!(ledger.pending_for_correlation(correlation), None);
            assert_eq!(
                ledger.expire(3),
                1,
                "original physical outcome is not proven"
            );
            events.push(
                ActuatorDecisionEvent::local(
                    "predictive_purge:test",
                    "host",
                    4,
                    ActuatorDecisionOutcome::Applied,
                    "test-async-command",
                    "late worker",
                )
                .with_correlation(correlation)
                .with_async_command(),
            );
            let late = ledger.ingest_cycle_events(&mut events);
            assert_eq!(late[0].envelope.lifecycle, DecisionLifecycle::Rejected);
            assert!(!late[0].authority_eligible);
        }
        assert_eq!(ledger.pending_len(), 0);
        assert!(
            ledger.pending_correlations.is_empty(),
            "typed poison index is bounded"
        );
        let mut new_events = CycleDecisionEvents::default();
        new_events.push(
            ActuatorDecisionEvent::local(
                "predictive_purge:test",
                "host",
                5,
                ActuatorDecisionOutcome::Pending,
                "test-async-command",
                "fresh",
            )
            .with_correlation(9_999)
            .with_async_command(),
        );
        assert!(ledger.ingest_cycle_events(&mut new_events).is_empty());
        assert!(ledger.pending_for_correlation(9_999).is_some());
    }

    #[test]
    fn typed_async_exact_emitter_is_mandatory_even_with_matching_key_and_target() {
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "predictive_purge:test",
                "host",
                1,
                ActuatorDecisionOutcome::Pending,
                "test-async-command",
                "queued",
            )
            .with_correlation(999)
            .with_async_command(),
        );
        ledger.ingest_cycle_events(&mut events);
        events.push(
            ActuatorDecisionEvent::local(
                "predictive_purge:test",
                "host",
                2,
                ActuatorDecisionOutcome::Applied,
                "unrelated-local-emitter",
                "forged",
            )
            .with_correlation(999)
            .with_async_command(),
        );
        let rejected = ledger.ingest_cycle_events(&mut events);
        assert_eq!(rejected[0].envelope.lifecycle, DecisionLifecycle::Rejected);
        assert!(rejected[0].envelope.receipt.is_none());
        assert_eq!(ledger.pending_for_correlation(999), None);
    }

    #[test]
    fn old_pending_checkpoint_without_typed_launch_witness_cannot_authenticate_new_completion() {
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "predictive_purge:test",
                "host",
                7,
                ActuatorDecisionOutcome::Pending,
                "test-async-command",
                "queued",
            )
            .with_correlation(123)
            .with_async_command(),
        );
        assert!(ledger.ingest_cycle_events(&mut events).is_empty());
        let serialized = serde_json::to_string(&ledger).unwrap();
        assert!(serialized.contains("\"asynchronous_launch\":true"));
        let legacy = serialized.replace("\"asynchronous_launch\":true,", "");
        let mut restored: DecisionLedger = serde_json::from_str(&legacy).unwrap();
        assert!(restored.pending_for_correlation(123).is_some());
        events.push(
            ActuatorDecisionEvent::local(
                "predictive_purge:test",
                "host",
                8,
                ActuatorDecisionOutcome::Applied,
                "test-async-command",
                "late worker result",
            )
            .with_correlation(123)
            .with_async_command(),
        );
        let result = restored.ingest_cycle_events(&mut events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].envelope.lifecycle, DecisionLifecycle::Rejected);
        assert!(result[0].envelope.receipt.is_none());
        assert!(!result[0].authority_eligible);
        assert_eq!(restored.pending_for_correlation(123), None);
    }

    #[test]
    fn duplicate_pending_correlation_poison_cannot_reassign_an_applied_receipt() {
        let mut ledger = DecisionLedger::new();
        let mut launch = CycleDecisionEvents::default();
        launch.push(
            ActuatorDecisionEvent::local(
                "predictive_purge:maintenance",
                "host",
                7,
                ActuatorDecisionOutcome::Pending,
                "maintenance-purge",
                "queued",
            )
            .with_correlation(41),
        );
        assert!(ledger.ingest_cycle_events(&mut launch).is_empty());
        let original = ledger.pending_for_correlation(41).unwrap();
        launch.push(
            ActuatorDecisionEvent::local(
                "boost:Editor",
                "pid:123",
                8,
                ActuatorDecisionOutcome::Pending,
                "boost",
                "second pending",
            )
            .with_correlation(41),
        );
        let duplicate = ledger.ingest_cycle_events(&mut launch);
        assert_eq!(duplicate.len(), 1);
        assert_eq!(duplicate[0].envelope.lifecycle, DecisionLifecycle::Rejected);
        assert!(!duplicate[0].authority_eligible);
        assert!(duplicate[0].envelope.receipt.is_none());
        assert_eq!(ledger.pending_for_correlation(41), None);
        assert!(ledger.pending(original).unwrap().empirical_conflict);

        // The poison witness survives a checkpoint and cannot be rehabilitated
        // by a terminal that previously might have been bound to the wrong B.
        let encoded = serde_json::to_string(&ledger).unwrap();
        let mut restored: DecisionLedger = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored.pending_for_correlation(41), None);
        let mut completion = CycleDecisionEvents::default();
        completion.push(
            ActuatorDecisionEvent::local(
                "predictive_purge:maintenance",
                "host",
                9,
                ActuatorDecisionOutcome::Applied,
                "async-command-completion",
                "exit status 0",
            )
            .with_correlation(41),
        );
        let rejected = restored.ingest_cycle_events(&mut completion);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].envelope.lifecycle, DecisionLifecycle::Rejected);
        assert!(rejected[0].envelope.receipt.is_none());
        assert!(!rejected[0].authority_eligible);
        assert!(restored.pending(original).unwrap().empirical_conflict);
        assert_eq!(restored.pending_for_correlation(41), None);
        assert_eq!(restored.abandon_pending_on_restart(10), 1);
    }

    #[test]
    fn changed_async_target_issuer_or_imported_terminal_never_claims_pending_owner() {
        use super::HierarchyCoordinates;
        for mismatch in 0..4 {
            let mut ledger = DecisionLedger::new();
            let mut launch = CycleDecisionEvents::default();
            launch.push(
                ActuatorDecisionEvent::local(
                    "predictive_purge:maintenance",
                    "host",
                    7,
                    ActuatorDecisionOutcome::Pending,
                    "maintenance-purge",
                    "queued",
                )
                .with_correlation(71)
                .with_hierarchy(HierarchyCoordinates {
                    cohort: 5,
                    ..HierarchyCoordinates::default()
                }),
            );
            assert!(ledger.ingest_cycle_events(&mut launch).is_empty());
            let original = ledger.pending_for_correlation(71).unwrap();
            let mut completion = ActuatorDecisionEvent::local(
                "predictive_purge:maintenance",
                "host",
                9,
                ActuatorDecisionOutcome::Applied,
                "async-command-completion",
                "complete",
            )
            .with_correlation(71)
            .with_hierarchy(HierarchyCoordinates {
                cohort: 5,
                ..HierarchyCoordinates::default()
            });
            match mismatch {
                0 => completion.proposal.action_key = "boost:Editor".into(),
                1 => completion.proposal.target = "pid:123".into(),
                2 => completion.proposal.hierarchy.parent = Some(DecisionId(999)),
                _ => completion.attribution = ReceiptAttribution::Imported,
            }
            let mut events = CycleDecisionEvents::default();
            events.push(completion);
            let rejected = ledger.ingest_cycle_events(&mut events);
            assert_eq!(rejected.len(), 1, "case {mismatch}");
            assert_eq!(rejected[0].envelope.lifecycle, DecisionLifecycle::Rejected);
            assert!(rejected[0].envelope.receipt.is_none());
            assert!(!rejected[0].authority_eligible);
            assert!(ledger.pending(original).unwrap().empirical_conflict);
            assert_eq!(ledger.pending_for_correlation(71), None);
        }
    }

    #[test]
    fn survival_support_roundtrips_through_a_pending_ledger() {
        let mut ledger = DecisionLedger::new();
        let support = valid_survival_support();
        let id = ledger.propose(DecisionProposal {
            action_key: "interaction_qos:foreground".to_string(),
            proposed_cycle: 37,
            survival_support: Some(support.clone()),
            ..DecisionProposal::default()
        });

        let persisted = serde_json::to_string(&ledger).expect("serialize ledger");
        let restored: DecisionLedger = serde_json::from_str(&persisted).expect("restore ledger");

        assert_eq!(
            restored
                .pending(id)
                .and_then(|envelope| envelope.survival_support.as_ref()),
            Some(&support)
        );
    }

    #[test]
    fn invalid_or_expired_survival_support_is_omitted() {
        let invalid_tags = [
            SurvivalSupportTag {
                installation_id: 0,
                ..valid_survival_support()
            },
            SurvivalSupportTag {
                valid_through_cycle: 36,
                ..valid_survival_support()
            },
            SurvivalSupportTag {
                context_match_q: 10_001,
                ..valid_survival_support()
            },
        ];

        for support in invalid_tags {
            let mut ledger = DecisionLedger::new();
            let id = ledger.propose(DecisionProposal {
                proposed_cycle: 37,
                survival_support: Some(support),
                ..DecisionProposal::default()
            });
            assert!(ledger
                .pending(id)
                .is_some_and(|envelope| envelope.survival_support.is_none()));
        }
    }

    #[test]
    fn pending_reverted_completion_preserves_original_survival_support() {
        let mut ledger = DecisionLedger::new();
        let support = valid_survival_support();
        let mut launched = CycleDecisionEvents::default();
        launched.push(
            ActuatorDecisionEvent::local(
                "interaction_qos:foreground",
                "app-class",
                37,
                ActuatorDecisionOutcome::Pending,
                "qos",
                "lease started",
            )
            .with_correlation(71)
            .with_survival_support(support.clone()),
        );
        assert!(ledger.ingest_cycle_events(&mut launched).is_empty());
        let pending_id = ledger
            .pending_for_correlation(71)
            .expect("pending lease must retain the decision id");

        let mut terminal_support = valid_survival_support();
        terminal_support.strategy_id = 999;
        let mut reverted = CycleDecisionEvents::default();
        reverted.push(
            ActuatorDecisionEvent::local(
                "interaction_qos:foreground",
                "app-class",
                41,
                ActuatorDecisionOutcome::Reverted,
                "qos",
                "lease ended",
            )
            .with_correlation(71)
            .with_survival_support(terminal_support),
        );

        let episodes = ledger.ingest_cycle_events(&mut reverted);
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].id, pending_id);
        assert_eq!(episodes[0].envelope.survival_support, Some(support));
    }

    #[test]
    fn survival_support_does_not_change_authority_eligibility() {
        let event = ActuatorDecisionEvent::local(
            "interaction_qos:foreground",
            "app-class",
            37,
            ActuatorDecisionOutcome::Applied,
            "qos",
            "applied",
        );
        let mut without_support = DecisionLedger::new();
        let mut without_events = CycleDecisionEvents::default();
        without_events.push(event.clone());
        let without = without_support.ingest_cycle_events(&mut without_events);

        let mut with_support = DecisionLedger::new();
        let mut with_events = CycleDecisionEvents::default();
        with_events.push(event.with_survival_support(valid_survival_support()));
        let with = with_support.ingest_cycle_events(&mut with_events);

        assert_eq!(without.len(), 1);
        assert_eq!(with.len(), 1);
        assert_eq!(without[0].authority_eligible, with[0].authority_eligible);
        assert!(with[0].authority_eligible);
    }

    #[test]
    fn restored_high_water_seeds_ids_above_prior_process_run() {
        let mut prior = DecisionLedger::new();
        prior.seed_high_water(8_400);
        let persisted = serde_json::to_string(&prior).expect("serialize ledger high water");
        let restored: DecisionLedger = serde_json::from_str(&persisted).expect("restore ledger");
        let mut restart = DecisionLedger::new();
        restart.seed_high_water(restored.high_water());

        let id = restart.propose(DecisionProposal::default());

        assert_eq!(id, DecisionId(8_401));
    }

    #[test]
    fn nested_drops_propagate_and_seal_one_auditable_overflow_summary() {
        let mut producer = CycleDecisionEvents::default();
        for index in 0..=MAX_CYCLE_DECISION_EVENTS {
            producer.push(ActuatorDecisionEvent::local(
                format!("freeze:producer-{index}"),
                format!("pid:{index}"),
                11,
                ActuatorDecisionOutcome::Blocked,
                "producer",
                "bounded producer",
            ));
        }
        assert_eq!(producer.dropped_total(), 1);

        let mut cycle = CycleDecisionEvents::default();
        cycle.extend_buffer(&producer);
        assert_eq!(cycle.dropped_total(), 1);
        assert!(cycle.seal_overflow_summary(11));
        assert_eq!(cycle.dropped_total(), 2);
        let summary = cycle
            .as_slice()
            .iter()
            .find(|event| event.proposal.action_key == "decision_events:overflow")
            .expect("overflow must retain one bounded audit receipt");
        assert_eq!(summary.outcome, ActuatorDecisionOutcome::Failed);
        assert!(summary.detail.contains("dropped=2"));

        let episodes = DecisionLedger::new().ingest_cycle_events(&mut cycle);
        assert!(episodes
            .iter()
            .any(|episode| episode.envelope.action_key == "decision_events:overflow"));
    }

    #[test]
    fn saga_ledger_checkpoint_is_apcb_and_rejects_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod");
        }
        let key = [7u8; 32];
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal {
            proposed_cycle: 3,
            ..DecisionProposal::default()
        });
        persist_saga_ledger(dir.path(), &ledger, &key).expect("persist apcb");
        let loaded = load_saga_ledger(dir.path(), &key)
            .expect("load")
            .expect("present");
        assert!(loaded.pending(id).is_some());
        std::fs::write(
            dir.path().join(SAGA_LEDGER_FILE),
            br#"{"next_id":1,"pending":{}}"#,
        )
        .expect("write json");
        assert!(load_saga_ledger(dir.path(), &key).is_err());
    }

    #[test]
    fn saga_ledger_roundtrip_after_applied_local_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod");
        }
        let key = [7u8; 32];
        let mut ledger = DecisionLedger::new();
        ledger.seed_high_water(11_579_000);
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "boost:editor",
            "Editor:pid:7",
            3,
            ActuatorDecisionOutcome::Applied,
            "side-bridge",
            "applied",
        ));
        let settled = ledger.ingest_cycle_events(&mut events);
        assert_eq!(settled.len(), 1);
        persist_saga_ledger(dir.path(), &ledger, &key).expect("persist applied ledger");
        let loaded = load_saga_ledger(dir.path(), &key)
            .expect("load")
            .expect("present");
        assert_eq!(loaded.recent().len(), ledger.recent().len());
    }

    #[test]
    fn saga_ledger_roundtrip_after_recent_capacity() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod");
        }
        let key = [7u8; 32];
        let mut ledger = DecisionLedger::new();
        ledger.seed_high_water(11_579_000);
        for cycle in 1..=80_u64 {
            let mut events = CycleDecisionEvents::default();
            events.push(ActuatorDecisionEvent::local(
                "boost:editor",
                "Editor:pid:7",
                cycle,
                ActuatorDecisionOutcome::Applied,
                "side-bridge",
                "applied",
            ));
            ledger.ingest_cycle_events(&mut events);
        }
        persist_saga_ledger(dir.path(), &ledger, &key).expect("persist full recent ledger");
    }

    #[test]
    fn saga_ledger_roundtrip_after_measured_cognitive_outcome() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            admission_id_for, BoundedProbability, BoundedSupportSet, CognitiveDecisionContext,
            CognitiveIdentity, CognitiveProcessTarget, ExpectedOutcome, IntentRationale,
            OutcomeDirection, ProcessIntent, ProposalId, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::world_state::WorldIdentity;

        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod");
        }
        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 4,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        });
        let mut context = CognitiveDecisionContext::try_new_scored_with_proposal(
            identity,
            intent.clone(),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.80).unwrap(),
            Some(ProposalId::new(identity, 1)),
        )
        .unwrap();
        context.stamp_materialization(80, "materialized");
        context.stamp_admission(admission_id_for(80, "admitted"), "admitted");
        let crate::engine::cognitive_contract::UnifiedIntent::ProcessBoost(process) = &intent
        else {
            panic!("boost");
        };
        let action = crate::engine::action_types::RootAction::BoostProcess {
            pid: process.target.pid,
            name: process.target.name.clone(),
            reason: process.rationale.reason.clone(),
            decision_reason: process.rationale.decision_reason.clone(),
            start_sec: process.target.start_sec,
            start_usec: process.target.start_usec,
        };
        let mut event = crate::engine::execute_actions::decision_event_for_root_action(
            &action,
            ActuatorDecisionOutcome::Applied,
            "applied".into(),
        );
        event.set_cycle(10);
        let mut events = CycleDecisionEvents::default();
        events.push(event.with_cognitive_context(context));
        events.stamp_execution_lineage();
        let mut ledger = DecisionLedger::new();
        let settled = ledger.ingest_cycle_events(&mut events).remove(0);
        let pre = context_at(10, 0.20);
        let post = context_at(13, 0.46);
        let outcome = ObservedOutcome::measured(
            100,
            settled.id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 10,
                    closed_cycle: 13,
                    horizon_cycles: 3,
                },
                0.20,
                0.93,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Silver,
            ),
        )
        .expect("measurement");
        assert!(ledger.attach_observed_outcome(outcome));
        ledger.attribute_attached_outcomes();
        let key = [7u8; 32];
        persist_saga_ledger(dir.path(), &ledger, &key).expect("persist measured cognitive ledger");
        let loaded = load_saga_ledger(dir.path(), &key)
            .expect("load")
            .expect("present");
        assert_eq!(loaded.recent().len(), ledger.recent().len());
        assert!(loaded.learning_outcome(settled.id).is_some());
    }

    #[test]
    fn saga_ledger_roundtrip_before_attribution() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod");
        }
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "boost:editor",
            "Editor:pid:7",
            3,
            ActuatorDecisionOutcome::Applied,
            "side-bridge",
            "applied",
        ));
        let settled = ledger.ingest_cycle_events(&mut events).remove(0);
        let pre = context_at(3, 0.20);
        let post = context_at(6, 0.40);
        let outcome = ObservedOutcome::measured(
            9,
            settled.id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 3,
                    closed_cycle: 6,
                    horizon_cycles: 3,
                },
                0.10,
                0.90,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Silver,
            ),
        )
        .expect("measurement");
        assert!(ledger.attach_observed_outcome(outcome));
        let key = [7u8; 32];
        persist_saga_ledger(dir.path(), &ledger, &key).expect("persist unattributed measurement");
        let loaded = load_saga_ledger(dir.path(), &key)
            .expect("load")
            .expect("present");
        assert!(
            loaded.attributed_outcome(settled.id).is_some(),
            "restore normalization must attribute a conserved measurement"
        );
        persist_saga_ledger(dir.path(), &loaded, &key).expect("persist restored fixed point");
    }

    #[test]
    fn saga_ledger_roundtrip_cognitive_measurement_before_attribution() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            admission_id_for, BoundedProbability, BoundedSupportSet, CognitiveDecisionContext,
            CognitiveIdentity, CognitiveProcessTarget, ExpectedOutcome, IntentRationale,
            OutcomeDirection, ProcessIntent, ProposalId, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::world_state::WorldIdentity;

        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod");
        }
        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 4,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        });
        let mut context = CognitiveDecisionContext::try_new_scored_with_proposal(
            identity,
            intent.clone(),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.80).unwrap(),
            Some(ProposalId::new(identity, 1)),
        )
        .unwrap();
        context.stamp_materialization(80, "materialized");
        context.stamp_admission(admission_id_for(80, "admitted"), "admitted");
        let crate::engine::cognitive_contract::UnifiedIntent::ProcessBoost(process) = &intent
        else {
            panic!("boost");
        };
        let action = crate::engine::action_types::RootAction::BoostProcess {
            pid: process.target.pid,
            name: process.target.name.clone(),
            reason: process.rationale.reason.clone(),
            decision_reason: process.rationale.decision_reason.clone(),
            start_sec: process.target.start_sec,
            start_usec: process.target.start_usec,
        };
        let mut event = crate::engine::execute_actions::decision_event_for_root_action(
            &action,
            ActuatorDecisionOutcome::Applied,
            "applied".into(),
        );
        event.set_cycle(10);
        let mut events = CycleDecisionEvents::default();
        events.push(event.with_cognitive_context(context));
        events.stamp_execution_lineage();
        let mut ledger = DecisionLedger::new();
        let settled = ledger.ingest_cycle_events(&mut events).remove(0);
        let pre = context_at(10, 0.20);
        let post = context_at(13, 0.46);
        let outcome = ObservedOutcome::measured(
            100,
            settled.id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 10,
                    closed_cycle: 13,
                    horizon_cycles: 3,
                },
                0.20,
                0.93,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Silver,
            ),
        )
        .expect("measurement");
        assert!(ledger.attach_observed_outcome(outcome));
        assert!(
            ledger.attributed_outcome(settled.id).is_none(),
            "the live ledger still holds an unattributed cognitive measurement"
        );
        let key = [7u8; 32];
        persist_saga_ledger(dir.path(), &ledger, &key)
            .expect("persist unattributed cognitive measurement");
        let loaded = load_saga_ledger(dir.path(), &key)
            .expect("load")
            .expect("present");
        persist_saga_ledger(dir.path(), &loaded, &key).expect("persist cognitive fixed point");
    }

    fn saga_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod");
        }
        dir
    }

    #[test]
    fn unchanged_saga_ledger_reuses_verified_proof_without_rewrite() {
        let dir = saga_tempdir();
        let key = [7u8; 32];
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal {
            proposed_cycle: 3,
            ..DecisionProposal::default()
        });
        persist_saga_ledger(dir.path(), &ledger, &key).expect("first persist");
        let first = last_saga_persist_cost();
        assert!(first.rewrote);
        assert!(!first.reused_proof);
        assert!(first.verify_ns > 0);
        let before = std::fs::read(dir.path().join(SAGA_LEDGER_FILE)).expect("read");
        persist_saga_ledger(dir.path(), &ledger, &key).expect("second persist");
        let second = last_saga_persist_cost();
        assert!(second.reused_proof);
        assert!(!second.rewrote);
        assert_eq!(second.verify_ns, 0);
        let after = std::fs::read(dir.path().join(SAGA_LEDGER_FILE)).expect("read again");
        assert_eq!(before, after);
        let loaded = load_saga_ledger(dir.path(), &key)
            .expect("load")
            .expect("present");
        assert!(loaded.pending(id).is_some());
    }

    #[test]
    fn changed_saga_ledger_takes_full_verification() {
        let dir = saga_tempdir();
        let key = [9u8; 32];
        let mut ledger = DecisionLedger::new();
        ledger.propose(DecisionProposal {
            proposed_cycle: 1,
            ..DecisionProposal::default()
        });
        persist_saga_ledger(dir.path(), &ledger, &key).expect("persist first");
        let second = ledger.propose(DecisionProposal {
            proposed_cycle: 2,
            ..DecisionProposal::default()
        });
        persist_saga_ledger(dir.path(), &ledger, &key).expect("persist changed");
        let cost = last_saga_persist_cost();
        assert!(!cost.reused_proof);
        assert!(cost.rewrote);
        assert!(cost.verify_ns > 0);
        let loaded = load_saga_ledger(dir.path(), &key)
            .expect("load")
            .expect("present");
        assert!(loaded.pending(second).is_some());
    }

    #[test]
    fn corrupted_durable_ledger_cannot_reuse_proof() {
        let dir = saga_tempdir();
        let key = [3u8; 32];
        let mut ledger = DecisionLedger::new();
        let id = ledger.propose(DecisionProposal {
            proposed_cycle: 4,
            ..DecisionProposal::default()
        });
        persist_saga_ledger(dir.path(), &ledger, &key).expect("persist");
        let path = dir.path().join(SAGA_LEDGER_FILE);
        let mut bytes = std::fs::read(&path).expect("read");
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&path, &bytes).expect("corrupt");
        assert!(load_saga_ledger(dir.path(), &key).is_err());
        persist_saga_ledger(dir.path(), &ledger, &key).expect("repair from live ledger");
        let cost = last_saga_persist_cost();
        assert!(!cost.reused_proof);
        assert!(cost.rewrote);
        assert!(cost.verify_ns > 0);
        let loaded = load_saga_ledger(dir.path(), &key)
            .expect("load repaired")
            .expect("present");
        assert!(loaded.pending(id).is_some());
    }

    #[test]
    fn reused_saga_proof_does_not_promote_silver_or_skip_domain_check() {
        let dir = saga_tempdir();
        let key = [5u8; 32];
        let ledger = DecisionLedger::new();
        persist_saga_ledger(dir.path(), &ledger, &key).expect("persist empty");
        persist_saga_ledger(dir.path(), &ledger, &key).expect("reuse");
        assert!(last_saga_persist_cost().reused_proof);
        let loaded = load_saga_ledger(dir.path(), &key)
            .expect("load")
            .expect("present");
        assert!(loaded.recent().is_empty());
    }

    fn lab_markov_control_issue() -> LabArmIssue {
        let origin = ExplorationOrigin {
            installation_id: 43,
            hardware: HardwareIdentity {
                p_core_count: 4,
                e_core_count: 4,
                ram_gib: 8,
            },
        };
        let mut lab = MicroexperimentLab::cold_start(origin);
        lab.force_phase_for_test(LabPhase::Canary);
        lab.propose(
            PairCandidate {
                sequence: 8,
                origin,
                family: ActuatorFamily::MarkovPrewarm,
                action_class: ActionClass::MarkovPredictedApp,
                treatment_arm: ExplorationArm::MarkovCacheOnly,
                context: ExplorationContext::Background,
                action_key: "markov_prewarm:predicted_app".into(),
                stratum_hash: 99,
                horizon_cycles: 120,
                washout_cycles: 3,
                minimum_effect_micros: 500,
            },
            PairGates::healthy_enabled(),
        )
        .unwrap();
        let directive = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .into_iter()
            .next()
            .expect("canary lab issues one Markov arm");
        assert_eq!(directive.arm, ArmKind::Control);
        LabArmIssue::from_directive(&directive, origin, 778, LabPhase::Canary)
            .expect("mutable Markov directive carries a Lab issuer")
    }

    fn ingest_lab_control(
        ledger: &mut DecisionLedger,
        issue: &LabArmIssue,
        attach_issuer: bool,
        target: &str,
    ) -> DecisionId {
        let mut event = ActuatorDecisionEvent::local(
            issue.action_key.clone(),
            target,
            issue.issued_cycle,
            ActuatorDecisionOutcome::Blocked,
            "focus-markov",
            "lab deliberate control: admitted prewarm withheld",
        )
        .with_correlation(issue.correlation.ledger_correlation_id());
        if attach_issuer {
            event = event.with_lab_issuer(Some(issue.clone()), true);
        }
        let mut events = CycleDecisionEvents::default();
        events.push(event);
        ledger.ingest_cycle_events(&mut events).remove(0).id
    }

    #[test]
    fn lab_correlation_resolves_only_one_issuer_bound_decision() {
        let issue = lab_markov_control_issue();
        let correlation = issue.correlation.ledger_correlation_id();
        let mut ledger = DecisionLedger::new();

        assert_eq!(ledger.decision_id_for_lab_correlation(0), None);
        assert_eq!(ledger.decision_id_for_lab_correlation(correlation), None);

        let bare = ingest_lab_control(&mut ledger, &issue, false, "Editor");
        assert_ne!(bare.0, correlation);
        assert_eq!(
            ledger.decision_id_for_lab_correlation(correlation),
            None,
            "a correlation without the Lab issuer is not a measurement key"
        );

        let bound = ingest_lab_control(&mut ledger, &issue, true, "Safari");
        assert_eq!(
            ledger.decision_id_for_lab_correlation(correlation),
            Some(bound)
        );
        assert_eq!(
            ledger.decision_id_for_lab_correlation(correlation.wrapping_add(1)),
            None
        );

        let duplicate = ingest_lab_control(&mut ledger, &issue, true, "Mail");
        assert_ne!(duplicate, bound);
        assert_eq!(
            ledger.decision_id_for_lab_correlation(correlation),
            None,
            "two Lab envelopes claiming one correlation are not a measurement key"
        );
    }

    #[test]
    fn qos_restore_child_does_not_erase_the_lab_measurement_decision() {
        let origin = ExplorationOrigin {
            installation_id: 43,
            hardware: HardwareIdentity {
                p_core_count: 4,
                e_core_count: 4,
                ram_gib: 8,
            },
        };
        let candidate = PairCandidate {
            sequence: 8,
            origin,
            family: ActuatorFamily::InteractionQos,
            action_class: ActionClass::InteractionForeground,
            treatment_arm: ExplorationArm::InteractionQosStandard,
            context: ExplorationContext::Interactive,
            action_key: "interaction_qos:foreground@standard".into(),
            stratum_hash: 99,
            horizon_cycles: 30,
            washout_cycles: 3,
            minimum_effect_micros: 500,
        };
        let gates = PairGates::healthy_enabled();
        let mut lab = MicroexperimentLab::cold_start(origin);
        lab.force_phase_for_test(LabPhase::Canary);
        lab.propose(candidate.clone(), gates).unwrap();
        lab.propose(candidate, gates).unwrap();
        let directive = lab
            .issue_ready_arms(10, gates)
            .into_iter()
            .find(|directive| directive.arm == ArmKind::Treatment)
            .expect("second pair issues treatment first");
        let issue = LabArmIssue::from_directive(&directive, origin, 778, LabPhase::Canary).unwrap();
        let correlation = issue.correlation.ledger_correlation_id();
        let mut ledger = DecisionLedger::new();
        let applied = ActuatorDecisionEvent::local(
            issue.action_key.clone(),
            "pid:7",
            issue.issued_cycle,
            ActuatorDecisionOutcome::Applied,
            "acceleration-lease",
            "lab treatment: acceleration attempted",
        )
        .with_correlation(correlation)
        .with_lab_issuer(Some(issue.clone()), false);
        let mut events = CycleDecisionEvents::default();
        events.push(applied);
        let parent = ledger.ingest_cycle_events(&mut events).remove(0).id;
        assert_eq!(
            ledger.decision_id_for_lab_correlation(correlation),
            Some(parent)
        );

        let restore = ActuatorDecisionEvent::local(
            issue.action_key.clone(),
            "pid:7",
            issue.issued_cycle + 1,
            ActuatorDecisionOutcome::Reverted,
            "acceleration-lease",
            "lab treatment: rollback 1/1 effects; identity_skips=0",
        )
        .with_correlation(correlation)
        .with_lab_restoration(Some(issue), Some(parent));
        let mut restore_events = CycleDecisionEvents::default();
        restore_events.push(restore);
        let child = ledger.ingest_cycle_events(&mut restore_events).remove(0);
        assert_ne!(child.id, parent);
        assert_eq!(child.envelope.hierarchy.parent, Some(parent));
        assert_eq!(
            ledger.decision_id_for_lab_correlation(correlation),
            Some(parent),
            "the restore child shares the correlation and must not hide the arm DecisionId"
        );
    }

    #[test]
    fn lab_control_correlation_is_gone_once_recent_decisions_evict_it() {
        let origin = ExplorationOrigin {
            installation_id: 43,
            hardware: HardwareIdentity {
                p_core_count: 4,
                e_core_count: 4,
                ram_gib: 8,
            },
        };
        let mut lab = MicroexperimentLab::cold_start(origin);
        lab.force_phase_for_test(LabPhase::Canary);
        lab.propose(
            PairCandidate {
                sequence: 8,
                origin,
                family: ActuatorFamily::MarkovPrewarm,
                action_class: ActionClass::MarkovPredictedApp,
                treatment_arm: ExplorationArm::MarkovCacheOnly,
                context: ExplorationContext::Background,
                action_key: "markov_prewarm:predicted_app".into(),
                stratum_hash: 99,
                horizon_cycles: 120,
                washout_cycles: 3,
                minimum_effect_micros: 500,
            },
            PairGates::healthy_enabled(),
        )
        .unwrap();
        let directive = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .remove(0);
        let issue = LabArmIssue::from_directive(&directive, origin, 778, LabPhase::Canary).unwrap();
        let correlation = issue.correlation.ledger_correlation_id();
        let mut ledger = DecisionLedger::new();
        let bound = ingest_lab_control(&mut ledger, &issue, true, "Mail");
        assert_eq!(
            ledger.decision_id_for_lab_correlation(correlation),
            Some(bound)
        );
        for index in 0..MAX_RECENT_DECISIONS {
            let mut events = CycleDecisionEvents::default();
            events.push(ActuatorDecisionEvent::local(
                "boost:nice-only",
                format!("pid:{index}"),
                11 + index as u64,
                ActuatorDecisionOutcome::Applied,
                "boost",
                "unrelated",
            ));
            let _ = ledger.ingest_cycle_events(&mut events);
        }
        assert_eq!(
            ledger.decision_id_for_lab_correlation(correlation),
            None,
            "a Blocked Lab control is not retained for the Markov horizon"
        );
    }

    #[test]
    fn ready_blocked_and_rejected_handoffs_ack_without_leaving_the_outbox() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::{
            admission_id_for, BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity,
            CognitiveProcessTarget, ExpectedOutcome, IntentRationale, OutcomeDirection,
            ProcessIntent, UnifiedIntent,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::world_state::WorldIdentity;

        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        });
        let expected = ExpectedOutcome {
            objective: crate::engine::telemetry_medallion::ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        };
        let mut blocked = CognitiveDecisionContext::try_new(
            identity,
            intent.clone(),
            BoundedSupportSet::new(),
            expected.clone(),
        )
        .unwrap();
        blocked.stamp_materialization(92, "materialized");
        blocked.stamp_admission(admission_id_for(92, "not-a-known-gate"), "not-a-known-gate");
        let mut rejected =
            CognitiveDecisionContext::try_new(identity, intent, BoundedSupportSet::new(), expected)
                .unwrap();
        rejected.stamp_materialization(93, "materialized");
        rejected.stamp_admission(admission_id_for(93, "policy"), "policy");

        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "boost:editor",
                "Editor:pid:7",
                4,
                ActuatorDecisionOutcome::Blocked,
                "admission",
                "not-a-known-gate",
            )
            .with_cognitive_context(blocked),
        );
        events.push(
            ActuatorDecisionEvent::local(
                "boost:editor",
                "Editor:pid:7",
                4,
                ActuatorDecisionOutcome::Rejected,
                "admission",
                "policy",
            )
            .with_cognitive_context(rejected),
        );
        let mut ledger = DecisionLedger::new();
        ledger.ingest_cycle_events(&mut events);

        let ready = ledger.learning_ready(4);
        assert_eq!(ready.len(), 2);
        assert_eq!(ledger.learning_pending_len(), 2);
        assert!(ready.iter().all(|episode| {
            ledger.empirical_closure(episode.decision_id) != Some(EmpiricalClosure::Measured)
        }));

        let ids: Vec<_> = ready.iter().map(|episode| episode.decision_id).collect();
        for id in &ids {
            assert!(ledger.acknowledge_learning(*id));
        }
        assert_eq!(ledger.learning_pending_len(), 0);
        for id in ids {
            assert!(ledger.recent().iter().any(|episode| episode.id == id));
        }
        assert!(ledger.learning_ready(5).is_empty());
    }
}

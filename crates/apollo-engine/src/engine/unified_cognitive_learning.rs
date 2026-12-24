//! Canonical, bounded learning records derived from closed ledger episodes.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::Arc;

use serde::de::{Error as DeError, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::engine::cognitive_contract::{
    ActionNomination, BoundedProbability, BoundedSupportSet, CognitiveIdentity, IntentSemanticKey,
    UnifiedIntent,
};
use crate::engine::credit_assignment::AttributionConfidence;
use crate::engine::decision_ledger::{DecisionLifecycle, ResolvedDecisionEpisode};
use crate::engine::rsi::GenerationId;
use crate::engine::telemetry_medallion::{
    ActuatorObjective, EvidenceProvenance, EvidenceTier, ResolvedActuatorEvidence,
};
use crate::engine::unified_cognitive_heads::apply_floor_probability;

const MAX_PROCESSED_DECISIONS: usize = 4096;
pub const MAX_RLCD_MEMORY_RECORDS: usize = 128;
const RLCD_MIN_OBSERVATIONS: u32 = 8;
const RLCD_MIN_EVIDENCE_MASS: f32 = 6.0;
const RLCD_EVIDENCE_MASS_CAP: f32 = 64.0;
const RLCD_EMA_ALPHA: f32 = 0.10;
const RLCD_ONE_SIDED_Z: f32 = 1.645;
const MAX_GATE_MEMORY_RECORDS: usize = 64;
const PREDICTABLE_BLOCK_STREAK: u16 = 3;
const PREDICTABLE_BLOCK_MAX_REVISION_AGE: u64 = 64;
/// Minimum transferability before historical RLCD knowledge may be consulted.
/// Consultation can only cap a nomination, never raise it, and never below the
/// unchanged apply floor.
const KNOWLEDGE_TRANSFER_MIN: f32 = 0.30;
const PREDICTABLE_BLOCK_PROBABILITY_CEILING: f32 = 0.50;
const DEFAULT_ACTION_AUTHORITY: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct ProcessedDecision {
    generation: GenerationId,
    decision_id: crate::engine::decision_ledger::DecisionId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GateOutcome {
    Admitted,
    Blocked,
    Rejected,
    Vetoed,
    Expired,
    Failed,
    Reverted,
    NoOp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AttributionQuality {
    Local,
    ImportedOrUnknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LearningEpisode {
    pub identity: CognitiveIdentity,
    pub decision_id: crate::engine::decision_ledger::DecisionId,
    pub proposed: UnifiedIntent,
    pub gate: GateOutcome,
    /// Exact terminal cause from the ledger. Used only to recognize a bounded
    /// set of deterministic retry blockers; it never becomes reward.
    pub terminal_reason: String,
    pub evidence: BoundedSupportSet,
    pub tier: EvidenceTier,
    pub attribution: AttributionQuality,
    pub effect: Option<MeasuredEffect>,
    /// Unified Core probability captured before the action crossed governance.
    /// Legacy/mechanical contexts have no calibrated proposal score.
    pub predicted_effectiveness: Option<f32>,
    /// Counterfactual actuator truth is joined by DecisionId from the persisted
    /// TelemetryMedallion evidence immediately before this episode is applied.
    pub rlcd_feedback: Option<RlcdOutcomeFeedback>,
    /// Projection id from the proposal context. Absent for a legacy episode.
    pub materialization_id: Option<u64>,
    /// Admission id from the proposal context. Absent until admission stamped.
    pub admission_id: Option<u64>,
    /// Actuator result id. Distinct from a measured effect.
    pub execution_id: Option<u64>,
    /// `applied`, `failed`, `no-op`, or `reverted`. Empty when execution did not run.
    pub execution_result: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MeasuredEffect {
    pub utility_delta: f32,
    pub confidence: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RlcdOutcomeFeedback {
    pub objective: ActuatorObjective,
    pub horizon_cycles: u64,
    pub pressure_before: f32,
    /// TelemetryMedallion's counterfactual effectiveness label, including the
    /// objective-specific deadband and target-presence check.
    pub effective: bool,
    /// Objective-independent utility after subtracting natural no-action drift.
    pub utility: f32,
    pub quality: f32,
}

impl LearningEpisode {
    /// Closed binary v2 contract. The independent structural decoder rejects
    /// missing/extra bytes, nonfinite IEEE-754 fields and unknown schema tags.
    /// Legacy JSON v1 is intentionally not eligible for new causal advancement.
    pub fn commitment_bytes(&self) -> Result<Vec<u8>, &'static str> {
        let frame = super::canonical_binary::encode(self)?;
        let mut bytes = b"apollo-learning-episode-frame-v2\0".to_vec();
        bytes.extend_from_slice(&frame);
        Ok(bytes)
    }

    /// Independently parses the binary frame and compares every field against
    /// the retained original. An arbitrary rehashed candidate is insufficient.
    pub fn verifies_original_frame(&self, frame: &[u8]) -> bool {
        frame
            .strip_prefix(b"apollo-learning-episode-frame-v2\0")
            .is_some_and(|candidate| {
                super::canonical_binary::verify_original(self, candidate).is_ok()
                    && super::canonical_binary_decode::decode::<LearningEpisode>(candidate)
                        .is_ok_and(|decoded| decoded == *self)
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RlcdActionFamily {
    ProcessBoost,
    ProcessThrottle,
    ProcessFreeze,
    ProcessUnfreeze,
    ThreadQos,
    KernelTuning,
    MemoryPolicy,
    Spotlight,
    Quarantine,
    Prewarm,
    IoPolicy,
    NetworkPolicy,
    EnergyPolicy,
    Coordinated,
}

impl RlcdActionFamily {
    fn from_intent(intent: &UnifiedIntent) -> Self {
        match intent {
            UnifiedIntent::ProcessBoost(_) => Self::ProcessBoost,
            UnifiedIntent::ProcessThrottle(_) => Self::ProcessThrottle,
            UnifiedIntent::ProcessFreeze(_) => Self::ProcessFreeze,
            UnifiedIntent::ProcessUnfreeze(_) => Self::ProcessUnfreeze,
            UnifiedIntent::ThreadQos(_) => Self::ThreadQos,
            UnifiedIntent::KernelTuning(_) => Self::KernelTuning,
            UnifiedIntent::MemoryPolicy(_) => Self::MemoryPolicy,
            UnifiedIntent::Spotlight(_) => Self::Spotlight,
            UnifiedIntent::Quarantine(_) => Self::Quarantine,
            UnifiedIntent::Prewarm(_) => Self::Prewarm,
            UnifiedIntent::IoPolicy(_) => Self::IoPolicy,
            UnifiedIntent::NetworkPolicy(_) => Self::NetworkPolicy,
            UnifiedIntent::EnergyPolicy(_) => Self::EnergyPolicy,
            UnifiedIntent::Coordinated(_) => Self::Coordinated,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RlcdPressureBand {
    Low,
    #[default]
    Moderate,
    High,
    Critical,
    Unknown,
}

impl RlcdPressureBand {
    fn from_fraction(value: Option<f32>) -> Self {
        let Some(value) = value.filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
        else {
            return Self::Unknown;
        };
        if value < 0.35 {
            Self::Low
        } else if value < 0.55 {
            Self::Moderate
        } else if value < 0.75 {
            Self::High
        } else {
            Self::Critical
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RlcdHorizonBand {
    #[default]
    Sec5,
    Sec30,
    Min2,
    Min10,
}

impl RlcdHorizonBand {
    fn from_cycles(cycles: u64) -> Self {
        match cycles {
            0..=10 => Self::Sec5,
            11..=60 => Self::Sec30,
            61..=240 => Self::Min2,
            _ => Self::Min10,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct RlcdMemoryKey {
    family: RlcdActionFamily,
    objective: ActuatorObjective,
    pressure: RlcdPressureBand,
    horizon: RlcdHorizonBand,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RlcdMemoryRecord {
    key: RlcdMemoryKey,
    observations: u32,
    useful_observations: u32,
    harmful_observations: u32,
    effective_mass: f32,
    ineffective_mass: f32,
    utility_ema: f32,
    quality_ema: f32,
    brier_ema: f32,
    brier_count: u32,
    last_sequence: u64,
    /// World that produced the masses. Absent on records restored from before
    /// this stamp existed. They remain descriptive history: neither caps nor
    /// authority can be attributed while their scope and revision are unknown.
    #[serde(default)]
    evidence_identity: Option<CognitiveIdentity>,
    /// Pure coefficients, rebuilt only at learning/restore, never authority.
    #[serde(skip)]
    compiled: RlcdCompiledBounds,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct RlcdCompiledBounds {
    probability_ceiling: f32,
    confidence_ceiling: f32,
}

impl RlcdMemoryRecord {
    fn compile_bounds(&mut self) {
        self.compiled = RlcdCompiledBounds {
            probability_ceiling: effectiveness_ceiling(self),
            confidence_ceiling: if self.brier_count >= RLCD_MIN_OBSERVATIONS {
                (1.0 - self.brier_ema).clamp(0.50, 1.0)
            } else {
                1.0
            },
        };
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct GateMemoryRecord {
    key: String,
    #[serde(skip)]
    compiled_key: Option<Arc<IntentSemanticKey>>,
    identity: CognitiveIdentity,
    streak: u16,
    total: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RlcdMemorySummary {
    pub record_count: usize,
    pub mature_records: usize,
    pub observations: u64,
    pub useful_observations: u64,
    pub harmful_observations: u64,
    pub mean_brier: f32,
    pub mean_utility: f32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RlcdLookupOutcome {
    #[default]
    NoEvidence,
    FamilyMismatch,
    ObjectiveMismatch,
    PressureMismatch,
    HorizonMismatch,
    Legacy,
    ScopeMismatch,
    Stale,
    Immature,
    Ready,
}

impl RlcdLookupOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::NoEvidence => "no-evidence",
            Self::FamilyMismatch => "family",
            Self::ObjectiveMismatch => "objective",
            Self::PressureMismatch => "pressure",
            Self::HorizonMismatch => "horizon",
            Self::Legacy => "legacy",
            Self::ScopeMismatch => "scope",
            Self::Stale => "age",
            Self::Immature => "immature",
            Self::Ready => "ready",
        }
    }
}

/// Diagnostic differences only; never a substitute for the authority checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LearningScopeMismatch {
    pub generation: bool,
    pub daemon_epoch: bool,
    pub workload: bool,
    pub capabilities: bool,
    pub thermal: bool,
    pub processes: bool,
    pub session: bool,
    pub kill_switch: bool,
    pub sleeping: bool,
    pub future_revision: bool,
}

impl LearningScopeMismatch {
    pub fn between(evidence: CognitiveIdentity, current: CognitiveIdentity) -> Self {
        Self {
            generation: evidence.generation != current.generation,
            daemon_epoch: evidence.world.daemon_epoch != current.world.daemon_epoch,
            workload: evidence.world.workload_id != current.world.workload_id,
            capabilities: evidence.world.capability_revision != current.world.capability_revision,
            thermal: evidence.world.thermal_revision != current.world.thermal_revision,
            processes: evidence.world.process_revision != current.world.process_revision,
            session: evidence.world.session_revision != current.world.session_revision,
            kill_switch: evidence.world.kill_switch != current.world.kill_switch,
            sleeping: evidence.world.sleeping != current.world.sleeping,
            future_revision: evidence.world.revision > current.world.revision,
        }
    }

    pub fn is_empty(self) -> bool {
        self == Self::default()
    }

    /// Primary boundary for compact views; all concurrent differences are kept.
    pub fn label(self) -> &'static str {
        [
            (self.daemon_epoch, "boot"),
            (self.generation, "generation"),
            (self.capabilities, "capabilities"),
            (self.session, "session"),
            (self.kill_switch, "pause"),
            (self.sleeping, "sleep"),
            (self.workload, "workload"),
            (self.processes, "processes"),
            (self.thermal, "thermal"),
            (self.future_revision, "future-revision"),
        ]
        .into_iter()
        .find_map(|(changed, label)| changed.then_some(label))
        .unwrap_or("unknown")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LearningScopeStatus {
    pub schema_version: u8,
    pub total: u64,
    pub generation: u64,
    pub daemon_epoch: u64,
    pub workload: u64,
    pub capabilities: u64,
    pub thermal: u64,
    pub processes: u64,
    pub session: u64,
    pub kill_switch: u64,
    pub sleeping: u64,
    pub future_revision: u64,
    pub unknown: u64,
    pub last: LearningScopeMismatch,
}

impl LearningScopeStatus {
    pub fn record(&mut self, mismatch: LearningScopeMismatch) {
        self.schema_version = 1;
        self.total = self.total.saturating_add(1);
        self.last = mismatch;
        for (counter, changed) in [
            (&mut self.generation, mismatch.generation),
            (&mut self.daemon_epoch, mismatch.daemon_epoch),
            (&mut self.workload, mismatch.workload),
            (&mut self.capabilities, mismatch.capabilities),
            (&mut self.thermal, mismatch.thermal),
            (&mut self.processes, mismatch.processes),
            (&mut self.session, mismatch.session),
            (&mut self.kill_switch, mismatch.kill_switch),
            (&mut self.sleeping, mismatch.sleeping),
            (&mut self.future_revision, mismatch.future_revision),
            (&mut self.unknown, mismatch.is_empty()),
        ] {
            *counter = counter.saturating_add(u64::from(changed));
        }
    }
}

/// Session-local nomination lookups, not retained observations or new authority.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RlcdLookupStatus {
    pub schema_version: u8,
    pub evaluated: u64,
    pub no_evidence: u64,
    pub family_mismatch: u64,
    pub objective_mismatch: u64,
    pub pressure_mismatch: u64,
    pub horizon_mismatch: u64,
    pub legacy: u64,
    pub scope_mismatch: u64,
    pub stale: u64,
    pub immature: u64,
    pub ready: u64,
    pub last: RlcdLookupOutcome,
    pub scope: LearningScopeStatus,
}

impl RlcdLookupStatus {
    pub fn record(&mut self, outcome: RlcdLookupOutcome) {
        self.record_with_scope(outcome, LearningScopeMismatch::default());
    }

    pub fn record_with_scope(&mut self, outcome: RlcdLookupOutcome, scope: LearningScopeMismatch) {
        self.schema_version = 2;
        self.evaluated = self.evaluated.saturating_add(1);
        self.last = outcome;
        let counter = match outcome {
            RlcdLookupOutcome::NoEvidence => &mut self.no_evidence,
            RlcdLookupOutcome::FamilyMismatch => &mut self.family_mismatch,
            RlcdLookupOutcome::ObjectiveMismatch => &mut self.objective_mismatch,
            RlcdLookupOutcome::PressureMismatch => &mut self.pressure_mismatch,
            RlcdLookupOutcome::HorizonMismatch => &mut self.horizon_mismatch,
            RlcdLookupOutcome::Legacy => &mut self.legacy,
            RlcdLookupOutcome::ScopeMismatch => &mut self.scope_mismatch,
            RlcdLookupOutcome::Stale => &mut self.stale,
            RlcdLookupOutcome::Immature => &mut self.immature,
            RlcdLookupOutcome::Ready => &mut self.ready,
        };
        *counter = counter.saturating_add(1);
        if outcome == RlcdLookupOutcome::ScopeMismatch {
            self.scope.record(scope);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NominationCalibrationAudit {
    pub gate_memory_capped: bool,
    pub rlcd_record_matched: bool,
    pub rlcd_record_mature: bool,
    /// Reads of coefficients already compiled from measured evidence.
    pub rlcd_compiled_bounds_used: bool,
    /// Historical records without provenance are visible, never a live veto.
    pub rlcd_legacy_ignored: bool,
    pub rlcd_probability_capped: bool,
    pub rlcd_confidence_capped: bool,
    pub rlcd_lookup: RlcdLookupOutcome,
    pub rlcd_scope_mismatch: LearningScopeMismatch,
}

impl NominationCalibrationAudit {
    pub fn rlcd_changed(self) -> bool {
        self.rlcd_probability_capped || self.rlcd_confidence_capped
    }

    pub fn changed(self) -> bool {
        self.gate_memory_capped || self.rlcd_changed()
    }
}

impl LearningEpisode {
    pub fn from_resolved(
        identity: CognitiveIdentity,
        proposed: UnifiedIntent,
        evidence: BoundedSupportSet,
        resolved: &ResolvedDecisionEpisode,
    ) -> Result<Self, &'static str> {
        if resolved.id.0 == 0 {
            return Err("resolved decision needs an identity");
        }
        // An archived Applied/Reverted can contain an old positive authority
        // bit even when its receipt, settlement clock or outer DecisionId no
        // longer agrees with the terminal envelope. Such a record is a failed
        // handoff, never an admitted actuator observation or Gold candidate.
        let positive_or_recovery_claim =
            matches!(
                resolved.envelope.lifecycle,
                DecisionLifecycle::Applied | DecisionLifecycle::Reverted
            ) || resolved.envelope.receipt.as_ref().is_some_and(|receipt| {
                matches!(
                    receipt.disposition,
                    crate::engine::decision_ledger::ExecutionDisposition::Applied
                        | crate::engine::decision_ledger::ExecutionDisposition::Reverted
                )
            });
        let invalid_intervention =
            positive_or_recovery_claim && !resolved.coherent_terminal_receipt();
        let gate = if invalid_intervention {
            GateOutcome::Failed
        } else {
            match resolved.envelope.lifecycle {
                DecisionLifecycle::Blocked => GateOutcome::Blocked,
                DecisionLifecycle::Rejected => GateOutcome::Rejected,
                DecisionLifecycle::Vetoed => GateOutcome::Vetoed,
                DecisionLifecycle::Expired => GateOutcome::Expired,
                DecisionLifecycle::Failed => GateOutcome::Failed,
                DecisionLifecycle::Reverted => GateOutcome::Reverted,
                DecisionLifecycle::NoOp => GateOutcome::NoOp,
                _ => GateOutcome::Admitted,
            }
        };
        // A successful syscall is not an empirical effect. Preserve the local
        // measured/attributed effect here, but do not grant Gold yet: final
        // evidence authority belongs to TelemetryMedallion after distillation.
        let measured_local = resolved.empirical_intervention_eligible()
            && resolved
                .envelope
                .observed_outcome
                .as_ref()
                .is_some_and(|outcome| outcome.provenance() == EvidenceProvenance::ObservedLocal)
            && resolved
                .envelope
                .attributed_outcome
                .as_ref()
                .is_some_and(|outcome| {
                    matches!(
                        outcome.attribution_confidence(),
                        AttributionConfidence::Known(confidence) if confidence >= 0.70
                    )
                });
        let predicted_effectiveness = resolved
            .envelope
            .cognitive_context
            .as_ref()
            .and_then(|context| context.proposal_probability())
            .map(BoundedProbability::get);
        Ok(Self {
            identity,
            decision_id: resolved.id,
            proposed,
            gate,
            terminal_reason: resolved.envelope.terminal_reason.clone(),
            evidence,
            tier: EvidenceTier::Bronze,
            attribution: if measured_local {
                AttributionQuality::Local
            } else {
                AttributionQuality::ImportedOrUnknown
            },
            effect: measured_local.then(|| {
                let outcome = resolved
                    .envelope
                    .observed_outcome
                    .as_ref()
                    .expect("local outcome");
                let confidence = match resolved
                    .envelope
                    .attributed_outcome
                    .as_ref()
                    .expect("local attribution")
                    .attribution_confidence()
                {
                    AttributionConfidence::Known(value) => value as f32,
                    AttributionConfidence::Unknown => 0.0,
                };
                MeasuredEffect {
                    utility_delta: outcome.observed_metrics().utility_delta as f32,
                    confidence,
                }
            }),
            predicted_effectiveness,
            rlcd_feedback: None,
            materialization_id: resolved
                .envelope
                .cognitive_context
                .as_ref()
                .and_then(|context| context.materialization_id()),
            admission_id: resolved
                .envelope
                .cognitive_context
                .as_ref()
                .and_then(|context| context.admission_id()),
            execution_id: resolved
                .envelope
                .cognitive_context
                .as_ref()
                .and_then(|context| context.execution_id()),
            execution_result: resolved
                .envelope
                .cognitive_context
                .as_ref()
                .map(|context| context.execution_result().to_string())
                .unwrap_or_default(),
        })
    }

    /// Join the durable ledger measurement with the medallion's terminal
    /// curation result. Proposed Gold is never enough: Gold authority is only
    /// granted when the post-distill evidence is explicitly authoritative.
    pub fn finalize_with_actuator_evidence(
        &mut self,
        evidence: &ResolvedActuatorEvidence,
        authoritative_gold: bool,
    ) -> Result<(), &'static str> {
        if !matches!(self.gate, GateOutcome::Admitted | GateOutcome::Reverted) {
            return Err("actuator evidence requires a measured intervention");
        }
        if evidence.decision_id != Some(self.decision_id) {
            return Err("actuator evidence decision mismatch");
        }
        if !evidence.quality.is_finite()
            || !(0.0..=1.0).contains(&evidence.quality)
            || !evidence.raw_utility_delta.is_finite()
            || !(-1.0..=1.0).contains(&evidence.raw_utility_delta)
        {
            return Err("actuator evidence is invalid");
        }
        // A rollback window is not the original action. The only reverted
        // measurement that may stay Gold is the original window, already
        // proven harmful. A positive label must not become a reward.
        let reverted_original_harm = self.gate == GateOutcome::Reverted
            && evidence.objective != ActuatorObjective::Recovery
            && evidence.utility.apollo_utility < 0.0;
        let eligible_gate = self.gate == GateOutcome::Admitted || reverted_original_harm;
        if authoritative_gold
            && (!eligible_gate
                || evidence.tier != EvidenceTier::Gold
                || evidence.provenance != EvidenceProvenance::ObservedLocal)
        {
            return Err("authoritative learning requires observed local Gold");
        }
        self.tier = curated_actuator_tier(evidence.tier, authoritative_gold, self.gate);
        if self.tier != EvidenceTier::Gold {
            self.rlcd_feedback = None;
        }
        Ok(())
    }

    pub fn attach_rlcd_feedback(
        &mut self,
        feedback: RlcdOutcomeFeedback,
    ) -> Result<(), &'static str> {
        let reverted_original_harm = self.gate == GateOutcome::Reverted
            && feedback.objective != ActuatorObjective::Recovery
            && feedback.utility < 0.0;
        if !(self.gate == GateOutcome::Admitted || reverted_original_harm)
            || self.tier != EvidenceTier::Gold
            || self.attribution != AttributionQuality::Local
        {
            return Err("rlcd feedback requires local admitted Gold");
        }
        validate_rlcd_feedback(feedback)?;
        self.rlcd_feedback = Some(feedback);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeadUpdate {
    pub gate_context: Option<GateOutcome>,
    pub actuator_effect: Option<MeasuredEffect>,
    pub authority_delta: f32,
}

/// Small persisted-ready parameters shared by all heads. The full generation
/// store owns versioning later; this value makes a failed update atomic now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedLearningState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resource_responses:
        Option<super::model_calibration::expert_memory::resources::DurableResponses>,
    action_authority: f32,
    representation_observations: u64,
    #[serde(default, deserialize_with = "deserialize_processed_decisions")]
    processed_decisions: VecDeque<ProcessedDecision>,
    #[serde(default)]
    rlcd_sequence: u64,
    #[serde(default, deserialize_with = "deserialize_rlcd_memory")]
    rlcd_memory: VecDeque<RlcdMemoryRecord>,
    #[serde(default, deserialize_with = "deserialize_gate_memory")]
    gate_memory: VecDeque<GateMemoryRecord>,
    /// At most one entry per closed action-family enum variant. Only fresh
    /// local harms without counterfactual calibration use this fail-safe.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    uncalibrated_harm: BTreeMap<RlcdActionFamily, CognitiveIdentity>,
}

fn deserialize_processed_decisions<'de, D>(
    deserializer: D,
) -> Result<VecDeque<ProcessedDecision>, D::Error>
where
    D: Deserializer<'de>,
{
    struct ProcessedDecisionVisitor;

    impl<'de> Visitor<'de> for ProcessedDecisionVisitor {
        type Value = VecDeque<ProcessedDecision>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MAX_PROCESSED_DECISIONS} processed cognitive decisions"
            )
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut decisions = VecDeque::with_capacity(
                MAX_PROCESSED_DECISIONS.min(sequence.size_hint().unwrap_or(0)),
            );
            while let Some(decision) = sequence.next_element()? {
                if decisions.len() == MAX_PROCESSED_DECISIONS {
                    return Err(A::Error::invalid_length(MAX_PROCESSED_DECISIONS + 1, &self));
                }
                decisions.push_back(decision);
            }
            Ok(decisions)
        }
    }

    deserializer.deserialize_seq(ProcessedDecisionVisitor)
}

fn deserialize_rlcd_memory<'de, D>(deserializer: D) -> Result<VecDeque<RlcdMemoryRecord>, D::Error>
where
    D: Deserializer<'de>,
{
    struct RlcdMemoryVisitor;

    impl<'de> Visitor<'de> for RlcdMemoryVisitor {
        type Value = VecDeque<RlcdMemoryRecord>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MAX_RLCD_MEMORY_RECORDS} calibrated decision memory records"
            )
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut records = VecDeque::with_capacity(
                MAX_RLCD_MEMORY_RECORDS.min(sequence.size_hint().unwrap_or(0)),
            );
            while let Some(mut record) = sequence.next_element::<RlcdMemoryRecord>()? {
                if records.len() == MAX_RLCD_MEMORY_RECORDS {
                    return Err(A::Error::invalid_length(MAX_RLCD_MEMORY_RECORDS + 1, &self));
                }
                record.compile_bounds();
                records.push_back(record);
            }
            Ok(records)
        }
    }

    deserializer.deserialize_seq(RlcdMemoryVisitor)
}

fn deserialize_gate_memory<'de, D>(deserializer: D) -> Result<VecDeque<GateMemoryRecord>, D::Error>
where
    D: Deserializer<'de>,
{
    struct GateMemoryVisitor;

    impl<'de> Visitor<'de> for GateMemoryVisitor {
        type Value = VecDeque<GateMemoryRecord>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MAX_GATE_MEMORY_RECORDS} gate memory records"
            )
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut records = VecDeque::with_capacity(
                MAX_GATE_MEMORY_RECORDS.min(sequence.size_hint().unwrap_or(0)),
            );
            while let Some(mut record) = sequence.next_element::<GateMemoryRecord>()? {
                if records.len() == MAX_GATE_MEMORY_RECORDS {
                    return Err(A::Error::invalid_length(MAX_GATE_MEMORY_RECORDS + 1, &self));
                }
                record.compiled_key = compile_gate_key(&record.key);
                records.push_back(record);
            }
            Ok(records)
        }
    }

    deserializer.deserialize_seq(GateMemoryVisitor)
}

impl Default for UnifiedLearningState {
    fn default() -> Self {
        Self {
            resource_responses: None,
            action_authority: DEFAULT_ACTION_AUTHORITY,
            representation_observations: 0,
            processed_decisions: VecDeque::with_capacity(MAX_PROCESSED_DECISIONS),
            rlcd_sequence: 0,
            rlcd_memory: VecDeque::with_capacity(MAX_RLCD_MEMORY_RECORDS),
            gate_memory: VecDeque::with_capacity(MAX_GATE_MEMORY_RECORDS),
            uncalibrated_harm: BTreeMap::new(),
        }
    }
}

impl UnifiedLearningState {
    pub fn action_authority(&self) -> f32 {
        self.action_authority
    }

    /// Authority weight for one nomination.
    ///
    /// The global authority only falls, but its unscoped historical penalties
    /// cannot govern reversible families without matching current evidence.
    /// Those start from the existing prior; the generation cap still applies.
    /// A family whose own
    /// measured effectiveness already clears the unchanged apply floor is
    /// weighted at the prior `0.5` for the uncertainty penalty. That does not
    /// write a higher global authority, and a negative utility does not
    /// receive that prior.
    pub fn authority_for_nomination(
        &self,
        nomination: &ActionNomination,
        pressure: Option<f32>,
    ) -> f32 {
        let record = self.current_record(
            nomination,
            pressure,
            &mut NominationCalibrationAudit::default(),
        );
        self.authority_from_record(nomination, record)
    }

    fn authority_from_record(
        &self,
        nomination: &ActionNomination,
        current: Option<&RlcdMemoryRecord>,
    ) -> f32 {
        let global = self.action_authority;
        let family = RlcdActionFamily::from_intent(&nomination.intent);
        if self.uncalibrated_harm.get(&family).is_some_and(|identity| {
            identity.generation == nomination.identity.generation
                && identity.world.accepts_recent_result_for(
                    nomination.identity.world,
                    PREDICTABLE_BLOCK_MAX_REVISION_AGE,
                )
        }) {
            return global;
        }
        let unscoped_fallback = match &nomination.intent {
            UnifiedIntent::ProcessBoost(_)
            | UnifiedIntent::ThreadQos(_)
            | UnifiedIntent::Prewarm(_) => DEFAULT_ACTION_AUTHORITY,
            _ => global,
        };
        let Some(record) = current else {
            return unscoped_fallback;
        };
        // Transferred knowledge may cap a nomination. It must not revive the
        // global harm penalty, and it must not become execution authority.
        if !matches!(
            evidence_applicability(record, nomination, self.rlcd_sequence),
            EvidenceApplicability::Current
        ) {
            return unscoped_fallback;
        }
        let evidence_mass = record.effective_mass + record.ineffective_mass;
        if record.utility_ema < 0.0 {
            return global;
        }
        if record.observations < RLCD_MIN_OBSERVATIONS || evidence_mass < RLCD_MIN_EVIDENCE_MASS {
            return unscoped_fallback;
        }
        let apply_floor = apply_floor_probability(&nomination.intent);
        if record.compiled.probability_ceiling + f32::EPSILON < apply_floor {
            return global;
        }
        global.max(0.5)
    }

    pub fn representation_observations(&self) -> u64 {
        self.representation_observations
    }

    pub fn rlcd_summary(&self) -> RlcdMemorySummary {
        let mut summary = RlcdMemorySummary {
            record_count: self.rlcd_memory.len(),
            ..RlcdMemorySummary::default()
        };
        let mut brier_weight = 0_u64;
        let mut utility_weight = 0_u64;
        for record in &self.rlcd_memory {
            let evidence_mass = record.effective_mass + record.ineffective_mass;
            if record.observations >= RLCD_MIN_OBSERVATIONS
                && evidence_mass >= RLCD_MIN_EVIDENCE_MASS
            {
                summary.mature_records = summary.mature_records.saturating_add(1);
            }
            summary.observations = summary
                .observations
                .saturating_add(record.observations as u64);
            summary.useful_observations = summary
                .useful_observations
                .saturating_add(record.useful_observations as u64);
            summary.harmful_observations = summary
                .harmful_observations
                .saturating_add(record.harmful_observations as u64);
            if record.brier_count > 0 {
                summary.mean_brier += record.brier_ema * record.brier_count as f32;
                brier_weight = brier_weight.saturating_add(record.brier_count as u64);
            }
            if record.observations > 0 {
                summary.mean_utility += record.utility_ema * record.observations as f32;
                utility_weight = utility_weight.saturating_add(record.observations as u64);
            }
        }
        if brier_weight > 0 {
            summary.mean_brier /= brier_weight as f32;
        }
        if utility_weight > 0 {
            summary.mean_utility /= utility_weight as f32;
        }
        summary
    }

    /// Applies only a conservative calibration ceiling. Local memory can make
    /// an overconfident nomination more cautious; it can never manufacture a
    /// probability or confidence above the producer's current proposal.
    pub fn calibrate_nomination(
        &self,
        nomination: &mut ActionNomination,
        pressure: Option<f32>,
    ) -> bool {
        self.calibrate_nomination_with_audit(nomination, pressure)
            .changed()
    }

    pub fn calibrate_nomination_with_audit(
        &self,
        nomination: &mut ActionNomination,
        pressure: Option<f32>,
    ) -> NominationCalibrationAudit {
        self.calibrate_from_memory(nomination, pressure).0
    }

    /// One scoped lookup, even on a miss. Generation and machine uncertainty
    /// still cap this learned weight in the runtime.
    pub fn calibrate_and_authorize(
        &self,
        nomination: &mut ActionNomination,
        pressure: Option<f32>,
    ) -> (NominationCalibrationAudit, f32) {
        let (audit, record) = self.calibrate_from_memory(nomination, pressure);
        (audit, self.authority_from_record(nomination, record))
    }

    fn current_record(
        &self,
        nomination: &ActionNomination,
        pressure: Option<f32>,
        audit: &mut NominationCalibrationAudit,
    ) -> Option<&RlcdMemoryRecord> {
        let key = RlcdMemoryKey {
            family: RlcdActionFamily::from_intent(&nomination.intent),
            objective: nomination.expected.objective,
            pressure: RlcdPressureBand::from_fraction(pressure),
            horizon: RlcdHorizonBand::from_cycles(nomination.expected.horizon_cycles as u64),
        };
        let record = match self.lookup_rlcd_record(key, nomination) {
            Ok(record) => record,
            Err(outcome) => {
                audit.rlcd_lookup = outcome;
                return None;
            }
        };
        match evidence_applicability(record, nomination, self.rlcd_sequence) {
            EvidenceApplicability::Current | EvidenceApplicability::Transferred(_) => {}
            EvidenceApplicability::Legacy => {
                audit.rlcd_legacy_ignored = true;
                audit.rlcd_lookup = RlcdLookupOutcome::Legacy;
                return None;
            }
            EvidenceApplicability::Foreign(scope) => {
                audit.rlcd_lookup = RlcdLookupOutcome::ScopeMismatch;
                audit.rlcd_scope_mismatch = scope;
                return None;
            }
            EvidenceApplicability::Stale => {
                audit.rlcd_lookup = RlcdLookupOutcome::Stale;
                return None;
            }
        }
        Some(record)
    }

    fn calibrate_from_memory(
        &self,
        nomination: &mut ActionNomination,
        pressure: Option<f32>,
    ) -> (NominationCalibrationAudit, Option<&RlcdMemoryRecord>) {
        let mut audit = NominationCalibrationAudit {
            gate_memory_capped: self.apply_predictable_block_feedback(nomination),
            ..NominationCalibrationAudit::default()
        };
        let Some(record) = self.current_record(nomination, pressure, &mut audit) else {
            return (audit, None);
        };
        audit.rlcd_record_matched = true;
        let evidence_mass = record.effective_mass + record.ineffective_mass;
        audit.rlcd_record_mature =
            record.observations >= RLCD_MIN_OBSERVATIONS && evidence_mass >= RLCD_MIN_EVIDENCE_MASS;
        if !audit.rlcd_record_mature {
            audit.rlcd_lookup = RlcdLookupOutcome::Immature;
            return (audit, Some(record));
        }
        audit.rlcd_lookup = RlcdLookupOutcome::Ready;

        // Beta(1,1) posterior with a one-sided 95% bound. We cap against the
        // upper credible effectiveness rate so sparse failures cannot make one
        // surprising episode permanently suppress an action.
        let mut probability_ceiling = record.compiled.probability_ceiling;
        let mut confidence_ceiling = record.compiled.confidence_ceiling;
        if let EvidenceApplicability::Transferred(score) =
            evidence_applicability(record, nomination, self.rlcd_sequence)
        {
            // Historical knowledge is advisory. Degrade the cap toward no-op
            // and never let a transferred penalty push Apply below its floor.
            probability_ceiling = 1.0 - score * (1.0 - probability_ceiling);
            confidence_ceiling = 1.0 - score * (1.0 - confidence_ceiling);
            let apply_floor = apply_floor_probability(&nomination.intent);
            probability_ceiling = probability_ceiling.max(apply_floor);
            confidence_ceiling = confidence_ceiling.max(apply_floor);
        }
        audit.rlcd_compiled_bounds_used = true;

        let original_probability = nomination.probability.get();
        let original_confidence = nomination.confidence.get();
        let calibrated_probability = original_probability.min(probability_ceiling);
        // Brier is prediction error, not effectiveness. Its ceiling can sit
        // under the apply floor even when the measured effectiveness bound
        // has already cleared that same floor. Do not let that second scale
        // make Apply unreachable. The floor itself is not moved, and
        // confidence is never raised above the producer's proposal.
        let apply_floor = apply_floor_probability(&nomination.intent);
        if probability_ceiling + f32::EPSILON >= apply_floor {
            confidence_ceiling = confidence_ceiling.max(apply_floor);
        }
        let calibrated_confidence = original_confidence.min(confidence_ceiling);

        audit.rlcd_probability_capped =
            calibrated_probability + f32::EPSILON < original_probability;
        audit.rlcd_confidence_capped = calibrated_confidence + f32::EPSILON < original_confidence;
        if audit.rlcd_changed() {
            nomination.probability = BoundedProbability::try_new(calibrated_probability)
                .expect("RLCD probability ceiling is finite and bounded");
            nomination.confidence = BoundedProbability::try_new(calibrated_confidence)
                .expect("RLCD confidence ceiling is finite and bounded");
        }
        (audit, Some(record))
    }

    fn lookup_rlcd_record(
        &self,
        key: RlcdMemoryKey,
        nomination: &ActionNomination,
    ) -> Result<&RlcdMemoryRecord, RlcdLookupOutcome> {
        let mut depth = 0;
        let mut current = None;
        let mut transferred: Option<(&RlcdMemoryRecord, f32)> = None;
        let mut fallback = None;
        for record in &self.rlcd_memory {
            if record.key.family != key.family {
                continue;
            }
            depth = depth.max(1);
            if record.key.objective != key.objective {
                continue;
            }
            depth = depth.max(2);
            if record.key.pressure != key.pressure {
                continue;
            }
            depth = depth.max(3);
            if record.key.horizon != key.horizon {
                continue;
            }
            match evidence_applicability(record, nomination, self.rlcd_sequence) {
                EvidenceApplicability::Current => {
                    current = Some(record);
                    break;
                }
                EvidenceApplicability::Transferred(score)
                    if transferred.is_none_or(|(_, best)| score > best) =>
                {
                    transferred = Some((record, score));
                }
                _ if fallback.is_none() => fallback = Some(record),
                _ => {}
            }
        }
        if let Some(record) = current {
            return Ok(record);
        }
        if let Some((record, _)) = transferred {
            return Ok(record);
        }
        if let Some(record) = fallback {
            return Ok(record);
        }
        Err(match depth {
            0 if self.rlcd_memory.is_empty() => RlcdLookupOutcome::NoEvidence,
            0 => RlcdLookupOutcome::FamilyMismatch,
            1 => RlcdLookupOutcome::ObjectiveMismatch,
            2 => RlcdLookupOutcome::PressureMismatch,
            _ => RlcdLookupOutcome::HorizonMismatch,
        })
    }

    fn apply_predictable_block_feedback(&self, nomination: &mut ActionNomination) -> bool {
        if self.gate_memory.is_empty() {
            return false;
        }
        let key = nomination.intent.semantic_key();
        let Some(record) = self
            .gate_memory
            .iter()
            .find(|record| record.compiled_key.as_deref() == Some(&key))
        else {
            return false;
        };
        if record.streak < PREDICTABLE_BLOCK_STREAK
            || !record
                .identity
                .world
                .shares_authority_with(nomination.identity.world)
            || nomination.identity.generation != record.identity.generation
            || nomination.identity.world.revision < record.identity.world.revision
            || nomination
                .identity
                .world
                .revision
                .saturating_sub(record.identity.world.revision)
                > PREDICTABLE_BLOCK_MAX_REVISION_AGE
        {
            return false;
        }
        let original = nomination.probability.get();
        let calibrated = original.min(PREDICTABLE_BLOCK_PROBABILITY_CEILING);
        if calibrated + f32::EPSILON >= original {
            return false;
        }
        nomination.probability = BoundedProbability::try_new(calibrated)
            .expect("predictable block ceiling is finite and bounded");
        true
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.resource_responses.as_ref().is_some_and(|r| !r.valid()) {
            return Err("invalid durable resource responses");
        }
        if !self.action_authority.is_finite()
            || !(0.0..=1.0).contains(&self.action_authority)
            || self.processed_decisions.len() > MAX_PROCESSED_DECISIONS
            || self.rlcd_memory.len() > MAX_RLCD_MEMORY_RECORDS
            || self.gate_memory.len() > MAX_GATE_MEMORY_RECORDS
            || self.uncalibrated_harm.values().any(|identity| {
                CognitiveIdentity::try_new(identity.world, identity.generation).is_err()
            })
            || self
                .processed_decisions
                .iter()
                .any(|entry| entry.decision_id.0 == 0)
        {
            return Err("invalid unified learning state");
        }
        let mut seen = std::collections::HashSet::with_capacity(self.processed_decisions.len());
        if self.processed_decisions.iter().any(|id| !seen.insert(*id)) {
            return Err("duplicate processed decision");
        }
        let mut rlcd_keys = std::collections::HashSet::with_capacity(self.rlcd_memory.len());
        for record in &self.rlcd_memory {
            if !rlcd_keys.insert(record.key) {
                return Err("duplicate rlcd memory key");
            }
            let evidence_mass = record.effective_mass + record.ineffective_mass;
            if record.observations == 0
                || record.useful_observations > record.observations
                || record.harmful_observations > record.observations
                || !record.effective_mass.is_finite()
                || !record.ineffective_mass.is_finite()
                || record.effective_mass < 0.0
                || record.ineffective_mass < 0.0
                || !evidence_mass.is_finite()
                || evidence_mass > RLCD_EVIDENCE_MASS_CAP + 0.001
                || !record.utility_ema.is_finite()
                || !(-1.0..=1.0).contains(&record.utility_ema)
                || !record.quality_ema.is_finite()
                || !(0.0..=1.0).contains(&record.quality_ema)
                || !record.brier_ema.is_finite()
                || !(0.0..=1.0).contains(&record.brier_ema)
                || record.brier_count > record.observations
                || record.last_sequence == 0
                || record.last_sequence > self.rlcd_sequence
            {
                return Err("invalid rlcd memory record");
            }
        }
        let mut gate_keys = std::collections::HashSet::with_capacity(self.gate_memory.len());
        for record in &self.gate_memory {
            if record.key.is_empty()
                || record.key.len() > 4096
                || record.streak == 0
                || record.total == 0
                || u32::from(record.streak) > record.total
                || !gate_keys.insert(record.key.as_str())
            {
                return Err("invalid gate memory record");
            }
        }
        Ok(())
    }

    pub fn has_processed(
        &self,
        generation: GenerationId,
        id: crate::engine::decision_ledger::DecisionId,
    ) -> bool {
        self.processed_decisions
            .iter()
            .any(|entry| entry.generation == generation && entry.decision_id == id)
    }

    pub fn mark_processed(
        &mut self,
        generation: GenerationId,
        id: crate::engine::decision_ledger::DecisionId,
    ) {
        if self.has_processed(generation, id) {
            return;
        }
        if self.processed_decisions.len() >= MAX_PROCESSED_DECISIONS {
            self.processed_decisions.pop_front();
        }
        self.processed_decisions.push_back(ProcessedDecision {
            generation,
            decision_id: id,
        });
    }

    fn observe_rlcd(
        &mut self,
        intent: &UnifiedIntent,
        predicted_effectiveness: Option<f32>,
        feedback: RlcdOutcomeFeedback,
        identity: CognitiveIdentity,
    ) -> Result<(), &'static str> {
        validate_rlcd_feedback(feedback)?;
        if let Some(probability) = predicted_effectiveness {
            if !probability.is_finite() || !(0.0..=1.0).contains(&probability) {
                return Err("rlcd prediction is invalid");
            }
        }
        let key = RlcdMemoryKey {
            family: RlcdActionFamily::from_intent(intent),
            objective: feedback.objective,
            pressure: RlcdPressureBand::from_fraction(Some(feedback.pressure_before)),
            horizon: RlcdHorizonBand::from_cycles(feedback.horizon_cycles),
        };
        let existing = self
            .rlcd_memory
            .iter()
            .position(|record| record.key == key)
            .and_then(|position| self.rlcd_memory.remove(position))
            .filter(|record| {
                // A fresh local sample cannot certify an unscoped legacy
                // aggregate. Delayed feedback may arrive in either revision
                // order; authority boundaries still have to match.
                record.evidence_identity.is_some_and(|stored| {
                    stored.generation == identity.generation
                        && (stored.world.shares_authority_with(identity.world)
                            || identity.world.shares_authority_with(stored.world))
                })
            });
        let newest_identity = existing
            .as_ref()
            .and_then(|record| record.evidence_identity)
            .filter(|stored| stored.world.revision > identity.world.revision)
            .unwrap_or(identity);
        if existing.is_none() && self.rlcd_memory.len() >= MAX_RLCD_MEMORY_RECORDS {
            self.rlcd_memory.pop_front();
        }
        self.rlcd_sequence = self.rlcd_sequence.saturating_add(1).max(1);
        let mut record = existing.unwrap_or(RlcdMemoryRecord {
            key,
            observations: 0,
            useful_observations: 0,
            harmful_observations: 0,
            effective_mass: 0.0,
            ineffective_mass: 0.0,
            utility_ema: feedback.utility,
            quality_ema: feedback.quality,
            brier_ema: 0.0,
            brier_count: 0,
            last_sequence: self.rlcd_sequence,
            evidence_identity: None,
            compiled: RlcdCompiledBounds::default(),
        });
        let before = record.clone();
        let first_observation = record.observations == 0;
        record.observations = record.observations.saturating_add(1);
        // The calibrated binary target is host usefulness. The narrow actuator
        // objective is retained separately in the feedback, but RLCD answers
        // the harder question: did this decision actually help the machine and
        // interface after counterfactual drift was removed?
        let useful = feedback.utility > 0.0;
        record.useful_observations = record.useful_observations.saturating_add(u32::from(useful));
        record.harmful_observations = record
            .harmful_observations
            .saturating_add(if feedback.utility < 0.0 { 1 } else { 0 });
        let weight = feedback.quality.clamp(0.0, 1.0);
        if useful {
            record.effective_mass += weight;
        } else {
            record.ineffective_mass += weight;
        }
        let evidence_mass = record.effective_mass + record.ineffective_mass;
        if evidence_mass > RLCD_EVIDENCE_MASS_CAP {
            let scale = RLCD_EVIDENCE_MASS_CAP / evidence_mass;
            record.effective_mass *= scale;
            record.ineffective_mass *= scale;
        }
        let alpha = (RLCD_EMA_ALPHA * weight).clamp(0.01, RLCD_EMA_ALPHA);
        if first_observation {
            record.utility_ema = feedback.utility;
            record.quality_ema = feedback.quality;
        } else {
            record.utility_ema = alpha * feedback.utility + (1.0 - alpha) * record.utility_ema;
            record.quality_ema = alpha * feedback.quality + (1.0 - alpha) * record.quality_ema;
        }
        if let Some(probability) = predicted_effectiveness {
            let observed = if useful { 1.0 } else { 0.0 };
            let brier = (probability - observed).powi(2).clamp(0.0, 1.0);
            record.brier_ema = if record.brier_count == 0 {
                brier
            } else {
                RLCD_EMA_ALPHA * brier + (1.0 - RLCD_EMA_ALPHA) * record.brier_ema
            };
            record.brier_count = record.brier_count.saturating_add(1);
        }
        record.last_sequence = self.rlcd_sequence;
        record.evidence_identity = Some(newest_identity);
        record.compile_bounds();
        if !verifies_rlcd_numeric_transition(&before, &record, feedback, predicted_effectiveness) {
            return Err("independent rlcd mathematical verification failed");
        }
        self.rlcd_memory.push_back(record);
        Ok(())
    }

    fn observe_gate_outcome(&mut self, episode: &LearningEpisode) {
        let Some(key) = intent_gate_key(&episode.proposed) else {
            return;
        };
        if episode.gate == GateOutcome::Admitted {
            self.gate_memory.retain(|record| record.key != key);
            return;
        }
        let repeatable = match episode.gate {
            GateOutcome::Blocked => predictable_block_reason(&episode.terminal_reason),
            // A world-model utility veto is a repeated dispatch decision, not a
            // measured effect. The same streak and ceiling as a predictable
            // block keep the next nomination from being selected again.
            GateOutcome::Vetoed => episode
                .terminal_reason
                .to_ascii_lowercase()
                .contains("world-model-utility-veto"),
            _ => false,
        };
        if !repeatable {
            return;
        }
        if let Some(index) = self.gate_memory.iter().position(|record| record.key == key) {
            let mut record = self
                .gate_memory
                .remove(index)
                .expect("gate memory index came from this deque");
            let same_authority = record
                .identity
                .world
                .shares_authority_with(episode.identity.world)
                && record.identity.generation == episode.identity.generation
                && episode.identity.world.revision >= record.identity.world.revision
                && episode
                    .identity
                    .world
                    .revision
                    .saturating_sub(record.identity.world.revision)
                    <= PREDICTABLE_BLOCK_MAX_REVISION_AGE;
            record.streak = if same_authority {
                record.streak.saturating_add(1)
            } else {
                1
            };
            record.total = record.total.saturating_add(1);
            // Keep the suppression window anchored to its first block. Refreshing
            // this identity on every repeated denial made the 64-revision expiry
            // self-renew forever, even after the underlying gate condition changed.
            if !same_authority {
                record.identity = episode.identity;
            }
            self.gate_memory.push_back(record);
            return;
        }
        if self.gate_memory.len() >= MAX_GATE_MEMORY_RECORDS {
            self.gate_memory.pop_front();
        }
        self.gate_memory.push_back(GateMemoryRecord {
            key,
            compiled_key: Some(Arc::new(episode.proposed.semantic_key())),
            identity: episode.identity,
            streak: 1,
            total: 1,
        });
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

fn intent_gate_key(intent: &UnifiedIntent) -> Option<String> {
    let bytes = crate::engine::canonical_binary::encode(&intent.semantic_key()).ok()?;
    let key = hex_encode(&bytes);
    (key.len() <= 4096).then_some(key)
}

fn compile_gate_key(key: &str) -> Option<Arc<IntentSemanticKey>> {
    if key.len() > 4096 {
        return None;
    }
    // Historical JSON gate keys are not recertified as current binary evidence.
    let bytes = hex_decode(key)?;
    let mut compiled: IntentSemanticKey =
        crate::engine::canonical_binary_decode::decode(&bytes).ok()?;
    restore_gate_discriminants(&mut compiled);
    (crate::engine::canonical_binary::encode(&compiled).ok()? == bytes).then(|| Arc::new(compiled))
}

fn restore_gate_discriminants(key: &mut IntentSemanticKey) {
    match key {
        IntentSemanticKey::Process {
            kind: crate::engine::cognitive_contract::ProcessSemanticKind::ThreadQos,
            affinity_tag,
            ..
        } if affinity_tag.is_none() => {
            // JSON null cannot distinguish None from Some(None). The process
            // kind supplies the missing discriminant used by semantic_key().
            *affinity_tag = Some(None);
        }
        IntentSemanticKey::Coordinated(steps) => {
            for step in steps {
                restore_gate_discriminants(step);
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum EvidenceApplicability {
    /// Stamped evidence still describes this nomination's world.
    Current,
    /// Restored without identity. Descriptive only: neither a grant nor a
    /// permanent veto can be attributed to this machine/context.
    Legacy,
    /// Different machine, generation, configuration or context boundary.
    Foreign(LearningScopeMismatch),
    /// Same authority, but outside the existing revision-age window.
    Stale,
    /// Historical knowledge compatible enough to consult. The score is
    /// transferability, not an execution permit.
    Transferred(f32),
}

fn evidence_applicability(
    record: &RlcdMemoryRecord,
    nomination: &ActionNomination,
    current_sequence: u64,
) -> EvidenceApplicability {
    let Some(evidence) = record.evidence_identity else {
        return EvidenceApplicability::Legacy;
    };
    let mut same_revision = nomination.identity.world;
    same_revision.revision = evidence.world.revision;
    if evidence.generation != nomination.identity.generation {
        return EvidenceApplicability::Foreign(LearningScopeMismatch::between(
            evidence,
            CognitiveIdentity {
                world: same_revision,
                generation: nomination.identity.generation,
            },
        ));
    }
    if evidence.world.shares_authority_with(same_revision) {
        if !evidence.world.accepts_recent_result_for(
            nomination.identity.world,
            PREDICTABLE_BLOCK_MAX_REVISION_AGE,
        ) {
            return EvidenceApplicability::Stale;
        }
        return EvidenceApplicability::Current;
    }
    let score = knowledge_transfer_score(record, evidence, nomination, current_sequence);
    if score + f32::EPSILON >= KNOWLEDGE_TRANSFER_MIN {
        EvidenceApplicability::Transferred(score)
    } else {
        EvidenceApplicability::Foreign(LearningScopeMismatch::between(
            evidence,
            CognitiveIdentity {
                world: same_revision,
                generation: nomination.identity.generation,
            },
        ))
    }
}

fn knowledge_transfer_score(
    record: &RlcdMemoryRecord,
    evidence: CognitiveIdentity,
    nomination: &ActionNomination,
    current_sequence: u64,
) -> f32 {
    let validity = if record.brier_count > 0 {
        (1.0 - record.brier_ema).clamp(0.0, 1.0)
    } else {
        record.quality_ema.clamp(0.0, 1.0)
    };
    let similarity = evidence
        .world
        .knowledge_context_similarity(nomination.identity.world);
    let age = current_sequence.saturating_sub(record.last_sequence) as f32;
    let freshness = (-age / 2048.0).exp();
    // The record has no wall-clock stamp. Sequence age is the available
    // antiquity signal, including across a restored checkpoint. Nomination
    // lookup has no drift sample, so drift is not invented here.
    (validity * similarity * freshness).clamp(0.0, 1.0)
}

fn effectiveness_ceiling(record: &RlcdMemoryRecord) -> f32 {
    let alpha = record.effective_mass + 1.0;
    let beta = record.ineffective_mass + 1.0;
    let total = alpha + beta;
    let mean = alpha / total;
    let variance = (alpha * beta) / (total * total * (total + 1.0));
    (mean + RLCD_ONE_SIDED_Z * variance.sqrt()).clamp(0.0, 1.0)
}

fn predictable_block_reason(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    [
        "resource-gate",
        "cooldown",
        "duplicate",
        "equivalent",
        "unsupported-actuator",
        "already-satisfied",
        "budget:",
        "stale",
        "pid-recycled",
        "identity",
        "materializ",
    ]
    .iter()
    .any(|needle| reason.contains(needle))
}

/// Gold the unified learner may consume. A recovery window and a positive
/// rollback stay out. Imported attribution, a confounder, or an invalid
/// opening context stay out. The caller supplies whether the medallion still
/// treats the evidence as trainable Gold.
pub fn authoritative_actuator_gold(
    gate: GateOutcome,
    attribution: AttributionQuality,
    evidence_trains: bool,
    objective: ActuatorObjective,
    apollo_utility: f64,
    confounder_count: u8,
    context_valid: bool,
) -> bool {
    let reverted_original_harm = gate == GateOutcome::Reverted
        && objective != ActuatorObjective::Recovery
        && apollo_utility < 0.0;
    (gate == GateOutcome::Admitted || reverted_original_harm)
        && evidence_trains
        && attribution == AttributionQuality::Local
        && confounder_count == 0
        && context_valid
}

/// Gold stays Gold only for an admitted measurement, or for a reverted
/// measurement the caller has already restricted to original harm.
/// `authoritative_gold` is that restriction: a recovery window or a positive
/// rollback label must pass `false` and remain Silver.
pub(crate) fn curated_actuator_tier(
    evidence_tier: EvidenceTier,
    authoritative_gold: bool,
    gate: GateOutcome,
) -> EvidenceTier {
    match (evidence_tier, authoritative_gold, gate) {
        (EvidenceTier::Gold, true, GateOutcome::Admitted | GateOutcome::Reverted) => {
            EvidenceTier::Gold
        }
        (EvidenceTier::Gold, _, _) => EvidenceTier::Silver,
        (tier, _, _) => tier,
    }
}

fn validate_rlcd_feedback(feedback: RlcdOutcomeFeedback) -> Result<(), &'static str> {
    if feedback.horizon_cycles == 0
        || !feedback.pressure_before.is_finite()
        || !(0.0..=1.0).contains(&feedback.pressure_before)
        || !feedback.utility.is_finite()
        || !(-1.0..=1.0).contains(&feedback.utility)
        || !feedback.quality.is_finite()
        || !(0.0..=1.0).contains(&feedback.quality)
    {
        return Err("rlcd feedback is invalid");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct UnifiedLearner;

/// Reverse-check the staged sufficient statistics independently of the
/// mutating RLCD observer. Preserve the specified IEEE operation order.
fn verifies_rlcd_numeric_transition(
    before: &RlcdMemoryRecord,
    after: &RlcdMemoryRecord,
    feedback: RlcdOutcomeFeedback,
    prediction: Option<f32>,
) -> bool {
    if validate_rlcd_feedback(feedback).is_err()
        || prediction.is_some_and(|p| !p.is_finite() || !(0.0..=1.0).contains(&p))
    {
        return false;
    }
    let useful = feedback.utility > 0.0;
    let weight = feedback.quality.clamp(0.0, 1.0);
    let (mut positive, mut negative) = if useful {
        (before.effective_mass + weight, before.ineffective_mass)
    } else {
        (before.effective_mass, before.ineffective_mass + weight)
    };
    let total = positive + negative;
    if total > RLCD_EVIDENCE_MASS_CAP {
        let factor = RLCD_EVIDENCE_MASS_CAP / total;
        positive *= factor;
        negative *= factor;
    }
    let alpha = (RLCD_EMA_ALPHA * weight).clamp(0.01, RLCD_EMA_ALPHA);
    let ema = |previous: f32, sample: f32| {
        if before.observations == 0 {
            sample
        } else {
            alpha * sample + (1.0 - alpha) * previous
        }
    };
    let (brier, count) = match prediction {
        None => (before.brier_ema, before.brier_count),
        Some(p) => {
            let error = (p - if useful { 1.0 } else { 0.0 }).powi(2).clamp(0.0, 1.0);
            let average = if before.brier_count == 0 {
                error
            } else {
                RLCD_EMA_ALPHA * error + (1.0 - RLCD_EMA_ALPHA) * before.brier_ema
            };
            (average, before.brier_count.saturating_add(1))
        }
    };
    let equal = |a: f32, b: f32| a.is_finite() && b.is_finite() && a.to_bits() == b.to_bits();
    let a = positive + 1.0;
    let b = negative + 1.0;
    let n = a + b;
    let probability =
        (a / n + RLCD_ONE_SIDED_Z * ((a * b) / (n * n * (n + 1.0))).sqrt()).clamp(0.0, 1.0);
    let confidence = if count >= RLCD_MIN_OBSERVATIONS {
        (1.0 - brier).clamp(0.50, 1.0)
    } else {
        1.0
    };
    after.observations == before.observations.saturating_add(1)
        && after.useful_observations == before.useful_observations.saturating_add(u32::from(useful))
        && after.harmful_observations
            == before
                .harmful_observations
                .saturating_add(u32::from(feedback.utility < 0.0))
        && equal(after.effective_mass, positive)
        && equal(after.ineffective_mass, negative)
        && equal(after.utility_ema, ema(before.utility_ema, feedback.utility))
        && equal(after.quality_ema, ema(before.quality_ema, feedback.quality))
        && equal(after.brier_ema, brier)
        && after.brier_count == count
        && equal(after.compiled.probability_ceiling, probability)
        && equal(after.compiled.confidence_ceiling, confidence)
}

/// Independently check the numerical authority transition before publishing
/// the staged learning state. Compare IEEE representations, not tolerances.
fn verifies_authority_transition(
    before: f32,
    after: f32,
    delta: f32,
    effect: Option<MeasuredEffect>,
    feedback: Option<RlcdOutcomeFeedback>,
) -> bool {
    let expected_delta = match effect {
        None => 0.0,
        Some(effect) => {
            let lesson = feedback.map_or(effect.utility_delta, |value| value.utility);
            if !lesson.is_finite()
                || !effect.confidence.is_finite()
                || !(0.0..=1.0).contains(&effect.confidence)
            {
                return false;
            }
            (lesson.min(0.0) * effect.confidence * 0.05).clamp(-0.05, 0.0)
        }
    };
    let expected_after = if effect.is_some() {
        (before + expected_delta).clamp(0.0, 1.0)
    } else {
        before
    };
    before.is_finite()
        && (0.0..=1.0).contains(&before)
        && delta.to_bits() == expected_delta.to_bits()
        && after.to_bits() == expected_after.to_bits()
        && after <= before
}

impl UnifiedLearner {
    pub fn close(&self, episode: LearningEpisode) -> Result<HeadUpdate, &'static str> {
        let gate_context = match episode.gate {
            GateOutcome::Admitted => None,
            other => Some(other),
        };
        // The raw window can move opposite the Apollo lesson. Reverted harm is
        // the lesson RLCD already accepted, not the sign of that window.
        let reverted_original_harm = episode.gate == GateOutcome::Reverted
            && episode.effect.is_some()
            && episode.rlcd_feedback.is_some_and(|feedback| {
                feedback.objective != ActuatorObjective::Recovery && feedback.utility < 0.0
            });
        Ok(HeadUpdate {
            gate_context,
            actuator_effect: (episode.tier == EvidenceTier::Gold
                && episode.attribution == AttributionQuality::Local
                && (episode.gate == GateOutcome::Admitted || reverted_original_harm))
                .then_some(episode.effect)
                .flatten(),
            authority_delta: 0.0,
        })
    }

    pub fn apply(
        &self,
        state: &mut UnifiedLearningState,
        episode: LearningEpisode,
    ) -> Result<HeadUpdate, &'static str> {
        let mut update = self.close(episode.clone())?;
        if let Some(effect) = update.actuator_effect {
            if !effect.utility_delta.is_finite()
                || !(-1.0..=1.0).contains(&effect.utility_delta)
                || !effect.confidence.is_finite()
                || !(0.0..=1.0).contains(&effect.confidence)
            {
                return Err("measured effect is invalid");
            }
            // RLCD is a contextual probability/confidence ceiling, never an
            // authority escalator. The one-way ratchet follows the Apollo
            // lesson when the medallion attached one. The raw window delta
            // stays on the effect and is only the fail-safe when that lesson
            // is absent. A positive raw delta cannot hide an Apollo harm, and
            // a negative raw delta cannot punish an Apollo gain or a tie.
            let lesson = episode
                .rlcd_feedback
                .map(|feedback| feedback.utility)
                .unwrap_or(effect.utility_delta);
            update.authority_delta = (lesson.min(0.0) * effect.confidence * 0.05).clamp(-0.05, 0.0);
        }
        if episode.rlcd_feedback.is_some() && update.actuator_effect.is_none() {
            return Err("rlcd feedback cannot train an ineligible actuator effect");
        }
        if (update.actuator_effect.is_some() || episode.rlcd_feedback.is_some())
            && matches!(episode.gate, GateOutcome::Admitted | GateOutcome::Reverted)
            && (episode.materialization_id.is_none()
                || episode.admission_id.is_none()
                || episode.execution_id.is_none())
        {
            return Err(
                "actuator learning requires materialization, admission, and execution lineage",
            );
        }
        // Commit only after all validation above: partial head updates are forbidden.
        let mut next = state.clone();
        next.observe_gate_outcome(&episode);
        if update.actuator_effect.is_some() {
            next.action_authority =
                (next.action_authority + update.authority_delta).clamp(0.0, 1.0);
            if update.authority_delta < 0.0 && episode.rlcd_feedback.is_none() {
                next.uncalibrated_harm.insert(
                    RlcdActionFamily::from_intent(&episode.proposed),
                    episode.identity,
                );
            }
        } else if episode.gate != GateOutcome::Expired {
            // A decided non-effect still records that this state was seen.
            // Expired is a lost wait, not a transition: restart drops it
            // without teaching the representation model.
            next.representation_observations = next.representation_observations.saturating_add(1);
        }
        if let Some(feedback) = episode.rlcd_feedback {
            next.observe_rlcd(
                &episode.proposed,
                episode.predicted_effectiveness,
                feedback,
                episode.identity,
            )?;
        }
        next.validate()?;
        if !verifies_authority_transition(
            state.action_authority,
            next.action_authority,
            update.authority_delta,
            update.actuator_effect,
            episode.rlcd_feedback,
        ) {
            return Err("independent learning authority verification failed");
        }
        *state = next;
        Ok(update)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn independent_rlcd_verifier_rejects_mutated_statistics() {
        use super::*;
        let feedback = RlcdOutcomeFeedback {
            objective: ActuatorObjective::Responsiveness,
            horizon_cycles: 10,
            pressure_before: 0.5,
            effective: true,
            utility: 0.5,
            quality: 0.5,
        };
        let before = RlcdMemoryRecord {
            key: RlcdMemoryKey {
                family: RlcdActionFamily::ProcessBoost,
                objective: feedback.objective,
                pressure: RlcdPressureBand::Moderate,
                horizon: RlcdHorizonBand::Sec5,
            },
            observations: 0,
            useful_observations: 0,
            harmful_observations: 0,
            effective_mass: 0.0,
            ineffective_mass: 0.0,
            utility_ema: 0.0,
            quality_ema: 0.0,
            brier_ema: 0.0,
            brier_count: 0,
            last_sequence: 1,
            evidence_identity: None,
            compiled: RlcdCompiledBounds::default(),
        };
        let mut after = before.clone();
        after.observations = 1;
        after.useful_observations = 1;
        after.effective_mass = 0.5;
        after.utility_ema = 0.5;
        after.quality_ema = 0.5;
        after.brier_ema = 0.25;
        after.brier_count = 1;
        after.compile_bounds();
        assert!(verifies_rlcd_numeric_transition(
            &before,
            &after,
            feedback,
            Some(0.5)
        ));
        let mut forged = after.clone();
        forged.effective_mass = f32::from_bits(0.5f32.to_bits() + 1);
        assert!(!verifies_rlcd_numeric_transition(
            &before,
            &forged,
            feedback,
            Some(0.5)
        ));
        forged = after.clone();
        forged.brier_ema = 0.0;
        assert!(!verifies_rlcd_numeric_transition(
            &before,
            &forged,
            feedback,
            Some(0.5)
        ));
        forged = after.clone();
        forged.compiled.confidence_ceiling = 0.9;
        assert!(!verifies_rlcd_numeric_transition(
            &before,
            &forged,
            feedback,
            Some(0.5)
        ));
        forged = after;
        forged.harmful_observations = 1;
        assert!(!verifies_rlcd_numeric_transition(
            &before,
            &forged,
            feedback,
            Some(0.5)
        ));
    }
    #[test]
    fn independent_authority_verifier_rejects_forged_transition() {
        use super::verifies_authority_transition;
        assert!(verifies_authority_transition(0.5, 0.5, 0.0, None, None));
        assert!(!verifies_authority_transition(0.5, 0.6, 0.0, None, None));
        assert!(!verifies_authority_transition(0.5, 0.5, -0.01, None, None));
        assert!(!verifies_authority_transition(
            0.5,
            f32::from_bits(0.5f32.to_bits() - 1),
            0.0,
            None,
            None
        ));
    }
    use super::{
        authoritative_actuator_gold, curated_actuator_tier, AttributionQuality, GateOutcome,
        LearningEpisode, MeasuredEffect, RlcdOutcomeFeedback, UnifiedLearner, UnifiedLearningState,
    };
    use crate::engine::audit_types::DecisionReason;
    use crate::engine::cognitive_contract::{
        BoundedSupportSet, CognitiveIdentity, CognitiveProcessTarget, IntentRationale,
        ProcessIntent, UnifiedIntent,
    };
    use crate::engine::decision_ledger::DecisionId;
    use crate::engine::rsi::GenerationId;
    use crate::engine::telemetry_medallion::ActuatorObjective;
    use crate::engine::telemetry_medallion::EvidenceTier;
    use crate::engine::unified_cognitive_heads::{
        DISRUPTIVE_APPLY_PROBABILITY_FLOOR, SOFT_APPLY_PROBABILITY_FLOOR,
    };
    use crate::engine::world_state::WorldIdentity;

    #[test]
    fn gold_trains_only_a_local_unconfounded_measurement() {
        let admitted = authoritative_actuator_gold(
            GateOutcome::Admitted,
            AttributionQuality::Local,
            true,
            ActuatorObjective::Responsiveness,
            0.20,
            0,
            true,
        );
        assert!(admitted);
        assert!(!authoritative_actuator_gold(
            GateOutcome::Admitted,
            AttributionQuality::ImportedOrUnknown,
            true,
            ActuatorObjective::Responsiveness,
            0.20,
            0,
            true,
        ));
        assert!(!authoritative_actuator_gold(
            GateOutcome::Admitted,
            AttributionQuality::Local,
            true,
            ActuatorObjective::Responsiveness,
            0.20,
            1,
            true,
        ));
        assert!(!authoritative_actuator_gold(
            GateOutcome::Admitted,
            AttributionQuality::Local,
            false,
            ActuatorObjective::Responsiveness,
            0.20,
            0,
            true,
        ));
        assert!(!authoritative_actuator_gold(
            GateOutcome::Reverted,
            AttributionQuality::Local,
            true,
            ActuatorObjective::Recovery,
            -0.25,
            0,
            true,
        ));
        assert!(!authoritative_actuator_gold(
            GateOutcome::Reverted,
            AttributionQuality::Local,
            true,
            ActuatorObjective::Responsiveness,
            0.20,
            0,
            true,
        ));
        assert!(authoritative_actuator_gold(
            GateOutcome::Reverted,
            AttributionQuality::Local,
            true,
            ActuatorObjective::Responsiveness,
            -0.02,
            0,
            true,
        ));
        assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
    }

    fn waiting_episode(gate: GateOutcome) -> LearningEpisode {
        LearningEpisode {
            identity: CognitiveIdentity::try_new(
                WorldIdentity {
                    daemon_epoch: 1,
                    revision: 1,
                    capability_revision: 1,
                    ..WorldIdentity::default()
                },
                GenerationId(1),
            )
            .unwrap(),
            decision_id: DecisionId(1),
            proposed: UnifiedIntent::ProcessBoost(ProcessIntent {
                target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
                rationale: IntentRationale {
                    reason: "queued".into(),
                    decision_reason: DecisionReason::InteractiveFocus,
                },
            }),
            gate,
            terminal_reason: "restart interrupted pending execution".into(),
            evidence: BoundedSupportSet::new(),
            tier: EvidenceTier::Bronze,
            attribution: AttributionQuality::ImportedOrUnknown,
            effect: None,
            predicted_effectiveness: None,
            rlcd_feedback: None,
            materialization_id: None,
            admission_id: None,
            execution_id: None,
            execution_result: String::new(),
        }
    }

    #[test]
    fn episode_commitment_preserves_float_bits_and_rejects_nonfinite() {
        let mut e = waiting_episode(GateOutcome::Expired);
        e.predicted_effectiveness = Some(0.0);
        let original = e.commitment_bytes().unwrap();
        assert_eq!(original, e.clone().commitment_bytes().unwrap());
        e.predicted_effectiveness = Some(-0.0);
        assert_ne!(original, e.commitment_bytes().unwrap());
        e.predicted_effectiveness = Some(f32::NAN);
        assert!(e.commitment_bytes().is_err());
    }

    #[test]
    fn episode_binary_commits_nested_fields_and_denies_legacy_frames() {
        let episode = waiting_episode(GateOutcome::Expired);
        let frame = episode.commitment_bytes().unwrap();
        assert!(episode.verifies_original_frame(&frame));
        assert!(!episode.verifies_original_frame(b"apollo-learning-episode-frame-v1\0{}"));
        let mut altered = episode.clone();
        altered.identity.world.revision += 1;
        assert!(!episode.verifies_original_frame(&altered.commitment_bytes().unwrap()));
        altered = episode.clone();
        altered.decision_id = DecisionId(19);
        assert!(!episode.verifies_original_frame(&altered.commitment_bytes().unwrap()));
        altered = episode.clone();
        if let UnifiedIntent::ProcessBoost(ref mut intent) = altered.proposed {
            intent.target.name.push('x');
        }
        assert!(!episode.verifies_original_frame(&altered.commitment_bytes().unwrap()));
        altered = episode.clone();
        altered.terminal_reason.push('x');
        assert!(!episode.verifies_original_frame(&altered.commitment_bytes().unwrap()));
        altered = episode.clone();
        altered.gate = GateOutcome::Failed;
        assert!(!episode.verifies_original_frame(&altered.commitment_bytes().unwrap()));
        altered = episode.clone();
        altered.materialization_id = Some(1);
        assert!(!episode.verifies_original_frame(&altered.commitment_bytes().unwrap()));
        altered = episode.clone();
        altered.effect = Some(MeasuredEffect {
            utility_delta: -0.0,
            confidence: 0.75,
        });
        assert!(!episode.verifies_original_frame(&altered.commitment_bytes().unwrap()));
        altered = episode.clone();
        altered.rlcd_feedback = Some(RlcdOutcomeFeedback {
            objective: ActuatorObjective::Responsiveness,
            horizon_cycles: 2,
            pressure_before: 0.1,
            effective: true,
            utility: -0.0,
            quality: 0.75,
        });
        assert!(!episode.verifies_original_frame(&altered.commitment_bytes().unwrap()));
        altered.rlcd_feedback.as_mut().unwrap().quality = f32::INFINITY;
        assert!(altered.commitment_bytes().is_err());
    }

    #[test]
    fn nested_learning_contracts_are_canonical_binary_and_reject_forgeries() {
        let episode = waiting_episode(GateOutcome::Expired);
        let frame = episode.commitment_bytes().unwrap();
        assert!(frame.starts_with(b"apollo-learning-episode-frame-v2\0APCB\0\x01"));
        assert_eq!(frame, episode.clone().commitment_bytes().unwrap());

        for contract in [
            crate::engine::canonical_binary::encode(&GateOutcome::Admitted).unwrap(),
            crate::engine::canonical_binary::encode(&AttributionQuality::Local).unwrap(),
            crate::engine::canonical_binary::encode(&MeasuredEffect {
                utility_delta: -0.0,
                confidence: 0.75,
            })
            .unwrap(),
            crate::engine::canonical_binary::encode(&RlcdOutcomeFeedback {
                objective: ActuatorObjective::Responsiveness,
                horizon_cycles: 2,
                pressure_before: 0.1,
                effective: true,
                utility: -0.0,
                quality: 0.75,
            })
            .unwrap(),
        ] {
            crate::engine::canonical_binary::verify(&contract).unwrap();
        }

        let mut truncated = frame.clone();
        truncated.pop();
        assert!(!episode.verifies_original_frame(&truncated));
        let mut extended = frame.clone();
        extended.push(0);
        assert!(!episode.verifies_original_frame(&extended));
        assert!(!episode.verifies_original_frame(b"apollo-learning-episode-frame-v1\0{}"));

        let mut altered = episode.clone();
        altered.tier = EvidenceTier::Gold;
        altered.attribution = AttributionQuality::Local;
        altered.execution_result = "applied".into();
        altered.admission_id = Some(2);
        altered.execution_id = Some(3);
        let forged = altered.commitment_bytes().unwrap();
        let _recomputed = crate::engine::proof_chain::sha256(&forged);
        assert!(!episode.verifies_original_frame(&forged));
        assert!(episode.verifies_original_frame(&frame));
    }

    #[test]
    fn expired_wait_does_not_become_a_representation_or_an_authority_change() {
        let mut state = UnifiedLearningState::default();
        let before = state.action_authority();
        UnifiedLearner
            .apply(&mut state, waiting_episode(GateOutcome::Expired))
            .unwrap();
        assert_eq!(state.representation_observations(), 0);
        assert_eq!(state.action_authority(), before);
        UnifiedLearner
            .apply(&mut state, waiting_episode(GateOutcome::Blocked))
            .unwrap();
        assert_eq!(state.representation_observations(), 1);
        assert_eq!(state.action_authority(), before);
    }

    #[test]
    fn reverted_gold_stays_gold_only_when_the_caller_proved_original_harm() {
        assert_eq!(
            curated_actuator_tier(EvidenceTier::Gold, false, GateOutcome::Reverted),
            EvidenceTier::Silver
        );
        assert_eq!(
            curated_actuator_tier(EvidenceTier::Gold, true, GateOutcome::Reverted),
            EvidenceTier::Gold
        );
        assert_eq!(
            curated_actuator_tier(EvidenceTier::Gold, false, GateOutcome::Admitted),
            EvidenceTier::Silver
        );
        assert_eq!(
            curated_actuator_tier(EvidenceTier::Gold, true, GateOutcome::Admitted),
            EvidenceTier::Gold
        );
        assert_eq!(
            curated_actuator_tier(EvidenceTier::Bronze, true, GateOutcome::Reverted),
            EvidenceTier::Bronze
        );
    }

    fn harmful_reverted_episode(decision: u64) -> LearningEpisode {
        let mut episode = waiting_episode(GateOutcome::Reverted);
        episode.decision_id = crate::engine::decision_ledger::DecisionId(decision);
        episode.tier = EvidenceTier::Gold;
        episode.attribution = AttributionQuality::Local;
        episode.effect = Some(MeasuredEffect {
            utility_delta: -0.25,
            confidence: 0.90,
        });
        episode.materialization_id = Some(1);
        episode.admission_id = Some(2);
        episode.execution_id = Some(3);
        episode.execution_result = "reverted".into();
        episode
    }

    #[test]
    fn reverted_original_harm_updates_rlcd_and_recovery_does_not() {
        assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
        assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);
        let mut harm = harmful_reverted_episode(1);
        harm.attach_rlcd_feedback(RlcdOutcomeFeedback {
            objective: ActuatorObjective::Responsiveness,
            horizon_cycles: 3,
            pressure_before: 0.30,
            effective: false,
            utility: -0.25,
            quality: 0.90,
        })
        .expect("original harm is a local Gold lesson");
        let mut state = UnifiedLearningState::default();
        let before = state.action_authority();
        UnifiedLearner
            .apply(&mut state, harm)
            .expect("reverted original harm trains");
        assert!(state.action_authority() < before);
        assert!(state.action_authority() <= 0.5);
        let summary = state.rlcd_summary();
        assert_eq!(summary.harmful_observations, 1);
        assert_eq!(summary.useful_observations, 0);

        let mut recovery = harmful_reverted_episode(2);
        assert!(recovery
            .attach_rlcd_feedback(RlcdOutcomeFeedback {
                objective: ActuatorObjective::Recovery,
                horizon_cycles: 3,
                pressure_before: 0.30,
                effective: true,
                utility: 0.40,
                quality: 0.90,
            })
            .is_err());
        let mut positive = harmful_reverted_episode(3);
        positive.effect = Some(MeasuredEffect {
            utility_delta: 0.20,
            confidence: 0.90,
        });
        assert!(positive
            .attach_rlcd_feedback(RlcdOutcomeFeedback {
                objective: ActuatorObjective::Responsiveness,
                horizon_cycles: 3,
                pressure_before: 0.30,
                effective: true,
                utility: 0.20,
                quality: 0.90,
            })
            .is_err());
        assert_eq!(state.rlcd_summary().harmful_observations, 1);
        assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
        assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);
    }

    fn admitted_with_window(decision: u64, raw_delta: f32) -> LearningEpisode {
        let mut episode = harmful_reverted_episode(decision);
        episode.gate = GateOutcome::Admitted;
        episode.effect = Some(MeasuredEffect {
            utility_delta: raw_delta,
            confidence: 0.90,
        });
        episode.execution_result = "applied".into();
        episode
    }

    fn apollo_feedback(utility: f32) -> RlcdOutcomeFeedback {
        RlcdOutcomeFeedback {
            objective: ActuatorObjective::Responsiveness,
            horizon_cycles: 3,
            pressure_before: 0.30,
            effective: utility > 0.0,
            utility,
            quality: 0.90,
        }
    }

    #[test]
    fn authority_follows_apollo_utility_when_the_raw_window_disagrees() {
        assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
        assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);

        let mut hidden_harm = admitted_with_window(11, 0.20);
        hidden_harm
            .attach_rlcd_feedback(apollo_feedback(-0.25))
            .expect("apollo harm attaches on an admitted gold window");
        let mut harmed = UnifiedLearningState::default();
        let before = harmed.action_authority();
        let update = UnifiedLearner
            .apply(&mut harmed, hidden_harm)
            .expect("apollo harm trains");
        let expected = (-0.25_f32 * 0.90 * 0.05).clamp(-0.05, 0.0);
        assert!((update.authority_delta - expected).abs() < f32::EPSILON);
        assert!((harmed.action_authority() - (before + expected)).abs() < 1e-6);
        assert!(harmed.action_authority() < before);
        assert!(harmed.action_authority() <= 0.5);
        assert_eq!(harmed.rlcd_summary().harmful_observations, 1);
        assert_eq!(harmed.rlcd_summary().useful_observations, 0);

        let mut raw_loss = admitted_with_window(12, -0.25);
        raw_loss
            .attach_rlcd_feedback(apollo_feedback(0.20))
            .expect("apollo gain attaches");
        let mut gained = UnifiedLearningState::default();
        let gained_before = gained.action_authority();
        let gain_update = UnifiedLearner
            .apply(&mut gained, raw_loss)
            .expect("apollo gain trains the ceiling only");
        assert_eq!(gain_update.authority_delta, 0.0);
        assert_eq!(gained.action_authority(), gained_before);
        assert_eq!(gained.rlcd_summary().useful_observations, 1);
        assert_eq!(gained.rlcd_summary().harmful_observations, 0);

        let mut tie = admitted_with_window(13, -0.25);
        tie.attach_rlcd_feedback(apollo_feedback(0.0))
            .expect("a zero apollo lesson still attaches");
        let mut tied = UnifiedLearningState::default();
        let tied_before = tied.action_authority();
        UnifiedLearner
            .apply(&mut tied, tie)
            .expect("a tie trains ineffective mass without authority");
        assert_eq!(tied.action_authority(), tied_before);
        assert_eq!(tied.rlcd_summary().observations, 1);
        assert_eq!(tied.rlcd_summary().useful_observations, 0);
        assert_eq!(tied.rlcd_summary().harmful_observations, 0);

        let mut reverted = harmful_reverted_episode(14);
        reverted.effect = Some(MeasuredEffect {
            utility_delta: 0.20,
            confidence: 0.90,
        });
        reverted
            .attach_rlcd_feedback(apollo_feedback(-0.25))
            .expect("reverted apollo harm does not depend on the raw sign");
        let mut reverted_state = UnifiedLearningState::default();
        let reverted_before = reverted_state.action_authority();
        UnifiedLearner
            .apply(&mut reverted_state, reverted)
            .expect("reverted apollo harm trains");
        assert!(reverted_state.action_authority() < reverted_before);
        assert_eq!(reverted_state.rlcd_summary().harmful_observations, 1);
        assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
        assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);
    }
}

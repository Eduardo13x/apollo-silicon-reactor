//! Canonical, bounded learning records derived from closed ledger episodes.

use std::collections::VecDeque;
use std::fmt;

use serde::de::{Error as DeError, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::engine::cognitive_contract::{
    ActionNomination, BoundedProbability, BoundedSupportSet, CognitiveIdentity, UnifiedIntent,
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
const PREDICTABLE_BLOCK_PROBABILITY_CEILING: f32 = 0.50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct ProcessedDecision {
    generation: GenerationId,
    decision_id: crate::engine::decision_ledger::DecisionId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributionQuality {
    Local,
    ImportedOrUnknown,
}

#[derive(Debug, Clone, PartialEq)]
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasuredEffect {
    pub utility_delta: f32,
    pub confidence: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    /// this stamp existed. Those records may still cap a nomination. They
    /// cannot grant authority, because their scope and revision are unknown.
    #[serde(default)]
    evidence_identity: Option<CognitiveIdentity>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct GateMemoryRecord {
    key: String,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NominationCalibrationAudit {
    pub gate_memory_capped: bool,
    pub rlcd_record_matched: bool,
    pub rlcd_record_mature: bool,
    pub rlcd_probability_capped: bool,
    pub rlcd_confidence_capped: bool,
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
        let gate = match resolved.envelope.lifecycle {
            DecisionLifecycle::Blocked => GateOutcome::Blocked,
            DecisionLifecycle::Rejected => GateOutcome::Rejected,
            DecisionLifecycle::Vetoed => GateOutcome::Vetoed,
            DecisionLifecycle::Expired => GateOutcome::Expired,
            DecisionLifecycle::Failed => GateOutcome::Failed,
            DecisionLifecycle::Reverted => GateOutcome::Reverted,
            DecisionLifecycle::NoOp => GateOutcome::NoOp,
            _ => GateOutcome::Admitted,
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
        if authoritative_gold
            && (self.gate != GateOutcome::Admitted
                || evidence.tier != EvidenceTier::Gold
                || evidence.provenance != EvidenceProvenance::ObservedLocal)
        {
            return Err("authoritative learning requires observed local Gold");
        }
        // Recovery after a rollback stays observable, but it is not Gold for
        // the original proposal. Gold requires an admitted gate and an
        // authoritative local measurement. A revert cannot clear that bar by
        // carrying a Gold label forward.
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
        if self.gate != GateOutcome::Admitted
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
            while let Some(record) = sequence.next_element()? {
                if records.len() == MAX_RLCD_MEMORY_RECORDS {
                    return Err(A::Error::invalid_length(MAX_RLCD_MEMORY_RECORDS + 1, &self));
                }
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
            while let Some(record) = sequence.next_element()? {
                if records.len() == MAX_GATE_MEMORY_RECORDS {
                    return Err(A::Error::invalid_length(MAX_GATE_MEMORY_RECORDS + 1, &self));
                }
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
            action_authority: 0.5,
            representation_observations: 0,
            processed_decisions: VecDeque::with_capacity(MAX_PROCESSED_DECISIONS),
            rlcd_sequence: 0,
            rlcd_memory: VecDeque::with_capacity(MAX_RLCD_MEMORY_RECORDS),
            gate_memory: VecDeque::with_capacity(MAX_GATE_MEMORY_RECORDS),
        }
    }
}

impl UnifiedLearningState {
    pub fn action_authority(&self) -> f32 {
        self.action_authority
    }

    /// Authority weight for one nomination.
    ///
    /// The stored global authority only falls, and it stays the answer when
    /// this family has no mature non-negative evidence. A family whose own
    /// measured effectiveness already clears the unchanged apply floor is
    /// weighted at the prior `0.5` for the uncertainty penalty. That does not
    /// write a higher global authority, and a negative utility does not
    /// receive that prior.
    pub fn authority_for_nomination(
        &self,
        nomination: &ActionNomination,
        pressure: Option<f32>,
    ) -> f32 {
        let global = self.action_authority;
        let key = RlcdMemoryKey {
            family: RlcdActionFamily::from_intent(&nomination.intent),
            objective: nomination.expected.objective,
            pressure: RlcdPressureBand::from_fraction(pressure),
            horizon: RlcdHorizonBand::from_cycles(nomination.expected.horizon_cycles as u64),
        };
        let Some(record) = self.rlcd_memory.iter().find(|record| record.key == key) else {
            return global;
        };
        if evidence_applicability(record, nomination) != EvidenceApplicability::Current {
            return global;
        }
        let evidence_mass = record.effective_mass + record.ineffective_mass;
        if record.observations < RLCD_MIN_OBSERVATIONS
            || evidence_mass < RLCD_MIN_EVIDENCE_MASS
            || record.utility_ema < 0.0
        {
            return global;
        }
        let apply_floor = apply_floor_probability(&nomination.intent);
        if effectiveness_ceiling(record) + f32::EPSILON < apply_floor {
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
        let mut audit = NominationCalibrationAudit {
            gate_memory_capped: self.apply_predictable_block_feedback(nomination),
            ..NominationCalibrationAudit::default()
        };
        let key = RlcdMemoryKey {
            family: RlcdActionFamily::from_intent(&nomination.intent),
            objective: nomination.expected.objective,
            pressure: RlcdPressureBand::from_fraction(pressure),
            horizon: RlcdHorizonBand::from_cycles(nomination.expected.horizon_cycles as u64),
        };
        let Some(record) = self.rlcd_memory.iter().find(|record| record.key == key) else {
            return audit;
        };
        if evidence_applicability(record, nomination) == EvidenceApplicability::Foreign {
            return audit;
        }
        audit.rlcd_record_matched = true;
        let evidence_mass = record.effective_mass + record.ineffective_mass;
        audit.rlcd_record_mature =
            record.observations >= RLCD_MIN_OBSERVATIONS && evidence_mass >= RLCD_MIN_EVIDENCE_MASS;
        if !audit.rlcd_record_mature {
            return audit;
        }

        // Beta(1,1) posterior with a one-sided 95% bound. We cap against the
        // upper credible effectiveness rate so sparse failures cannot make one
        // surprising episode permanently suppress an action.
        let probability_ceiling = effectiveness_ceiling(record);

        let original_probability = nomination.probability.get();
        let original_confidence = nomination.confidence.get();
        let calibrated_probability = original_probability.min(probability_ceiling);
        let mut confidence_ceiling = if record.brier_count >= RLCD_MIN_OBSERVATIONS {
            (1.0 - record.brier_ema).clamp(0.50, 1.0)
        } else {
            1.0
        };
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
        audit
    }

    fn apply_predictable_block_feedback(&self, nomination: &mut ActionNomination) -> bool {
        let Some(key) = intent_gate_key(&nomination.intent) else {
            return false;
        };
        let Some(record) = self.gate_memory.iter().find(|record| record.key == key) else {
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
        if !self.action_authority.is_finite()
            || !(0.0..=1.0).contains(&self.action_authority)
            || self.processed_decisions.len() > MAX_PROCESSED_DECISIONS
            || self.rlcd_memory.len() > MAX_RLCD_MEMORY_RECORDS
            || self.gate_memory.len() > MAX_GATE_MEMORY_RECORDS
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
                || record.key.len() > 2048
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
                record.evidence_identity.is_none_or(|stored| {
                    stored.generation == identity.generation
                        && stored.world.shares_authority_with(identity.world)
                })
            });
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
        });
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
        record.evidence_identity = Some(identity);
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
        if episode.gate != GateOutcome::Blocked
            || !predictable_block_reason(&episode.terminal_reason)
        {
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
            identity: episode.identity,
            streak: 1,
            total: 1,
        });
    }
}

fn intent_gate_key(intent: &UnifiedIntent) -> Option<String> {
    let key = serde_json::to_string(&intent.semantic_key()).ok()?;
    (key.len() <= 2048).then_some(key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceApplicability {
    /// Stamped evidence still describes this nomination's world.
    Current,
    /// Restored before evidence carried an identity. A cap is still safe.
    /// A grant is not, because the scope and revision cannot be checked.
    Legacy,
    /// Different machine, generation, or a revision older than the gate window.
    Foreign,
}

fn evidence_applicability(
    record: &RlcdMemoryRecord,
    nomination: &ActionNomination,
) -> EvidenceApplicability {
    let Some(evidence) = record.evidence_identity else {
        return EvidenceApplicability::Legacy;
    };
    if evidence.generation == nomination.identity.generation
        && evidence.world.accepts_recent_result_for(
            nomination.identity.world,
            PREDICTABLE_BLOCK_MAX_REVISION_AGE,
        )
    {
        EvidenceApplicability::Current
    } else {
        EvidenceApplicability::Foreign
    }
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

/// Gold is only the admitted, authoritative measurement. Every other Gold
/// label, including a revert, is kept as Silver so rollback cannot mint a
/// positive actuator outcome.
pub(crate) fn curated_actuator_tier(
    evidence_tier: EvidenceTier,
    authoritative_gold: bool,
    gate: GateOutcome,
) -> EvidenceTier {
    match (evidence_tier, authoritative_gold, gate) {
        (EvidenceTier::Gold, true, GateOutcome::Admitted) => EvidenceTier::Gold,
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
impl UnifiedLearner {
    pub fn close(&self, episode: LearningEpisode) -> Result<HeadUpdate, &'static str> {
        let gate_context = match episode.gate {
            GateOutcome::Admitted => None,
            other => Some(other),
        };
        Ok(HeadUpdate {
            gate_context,
            actuator_effect: (episode.tier == EvidenceTier::Gold
                && episode.attribution == AttributionQuality::Local
                && episode.gate == GateOutcome::Admitted)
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
            // authority escalator. Preserve the older fail-safe behavior where
            // a genuinely negative local measured effect may reduce global
            // action authority, but positive evidence cannot raise it.
            update.authority_delta =
                (effect.utility_delta.min(0.0) * effect.confidence * 0.05).clamp(-0.05, 0.0);
        }
        if episode.rlcd_feedback.is_some() && update.actuator_effect.is_none() {
            return Err("rlcd feedback cannot train an ineligible actuator effect");
        }
        // Commit only after all validation above: partial head updates are forbidden.
        let mut next = state.clone();
        next.observe_gate_outcome(&episode);
        if update.actuator_effect.is_some() {
            next.action_authority =
                (next.action_authority + update.authority_delta).clamp(0.0, 1.0);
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
        *state = next;
        Ok(update)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        curated_actuator_tier, AttributionQuality, GateOutcome, LearningEpisode, UnifiedLearner,
        UnifiedLearningState,
    };
    use crate::engine::audit_types::DecisionReason;
    use crate::engine::cognitive_contract::{
        BoundedSupportSet, CognitiveIdentity, CognitiveProcessTarget, IntentRationale,
        ProcessIntent, UnifiedIntent,
    };
    use crate::engine::decision_ledger::DecisionId;
    use crate::engine::rsi::GenerationId;
    use crate::engine::telemetry_medallion::EvidenceTier;
    use crate::engine::world_state::WorldIdentity;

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
    fn reverted_gold_label_does_not_stay_gold() {
        assert_eq!(
            curated_actuator_tier(EvidenceTier::Gold, true, GateOutcome::Reverted),
            EvidenceTier::Silver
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
}

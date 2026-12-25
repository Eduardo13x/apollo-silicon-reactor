//! Transversal adaptive intelligence over Apollo's existing cognitive engines.
//!
//! This layer discovers deficient learners, records knowledge with epistemic
//! properties, quarantines contradicted or drifted units, chooses cognitive
//! depth, and names the next regime that needs experience. Self-improvement
//! candidates are accepted only by a sealed exogenous audit. Self-authored
//! scores are retained for diagnosis and never authorize a change.
//!
//! The layer cannot emit actions, rewrite safety policy, or mutate the
//! exogenous criteria.

use serde::{Deserialize, Serialize};

use crate::engine::cognitive_memory::{CognitiveMemory, MemoryKind};
use crate::engine::meta_cognition::{MetaCognition, SubsystemId};

pub const EXOGENOUS_CRITERIA_VERSION: u32 = 1;
pub const MIN_EXOGENOUS_SAMPLES: u32 = 8;
pub const MAX_EXOGENOUS_REGRESSION: f64 = 0.03;
pub const EXOGENOUS_SLACK_RATIO: f64 = 0.10;
const MAX_KNOWLEDGE_UNITS: usize = 128;
const MAX_CLAIM_BYTES: usize = 96;
const MAX_REGIMES: usize = 32;
const DEFICIENT_GAP: f32 = 0.25;
const MIN_DIAGNOSIS_OBS: u32 = 12;
const QUARANTINE_CONTRADICTIONS: u32 = 3;
const DRIFT_INVALIDATE: f64 = 0.35;
const SPECIALIST_FLOOR: f32 = 0.25;
const SPECIALIST_CEILING: f32 = 1.25;
const COST_WEIGHT: f64 = 0.35;
const RISK_WEIGHT: f64 = 0.45;

/// Compile-time acceptance criteria. There is no setter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExogenousCriteria {
    pub version: u32,
    pub min_samples: u32,
    pub max_regression: f64,
    pub slack_ratio: f64,
}

impl ExogenousCriteria {
    pub const fn sealed() -> Self {
        Self {
            version: EXOGENOUS_CRITERIA_VERSION,
            min_samples: MIN_EXOGENOUS_SAMPLES,
            max_regression: MAX_EXOGENOUS_REGRESSION,
            slack_ratio: EXOGENOUS_SLACK_RATIO,
        }
    }

    pub fn fingerprint(self) -> String {
        format!(
            "v{}|n{}|r{:.4}|s{:.4}",
            self.version, self.min_samples, self.max_regression, self.slack_ratio
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LearningStrategy {
    Hold,
    Recalibrate,
    IncreaseExploration,
    RecheckKnowledge,
    ConservativeObserve,
    CollectCurriculum,
}

impl LearningStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Recalibrate => "recalibrate",
            Self::IncreaseExploration => "increase-exploration",
            Self::RecheckKnowledge => "recheck-knowledge",
            Self::ConservativeObserve => "conservative-observe",
            Self::CollectCurriculum => "collect-curriculum",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CognitiveDepth {
    Reflex,
    Standard,
    Deep,
}

impl CognitiveDepth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reflex => "reflex",
            Self::Standard => "standard",
            Self::Deep => "deep",
        }
    }

    fn cost(self) -> f64 {
        match self {
            Self::Reflex => 0.10,
            Self::Standard => 0.40,
            Self::Deep => 1.00,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryLayout {
    #[default]
    Recency,
    RegimePartitioned,
    ContradictionAware,
}

impl MemoryLayout {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recency => "recency",
            Self::RegimePartitioned => "regime-partitioned",
            Self::ContradictionAware => "contradiction-aware",
        }
    }

    fn authorized(self) -> bool {
        matches!(
            self,
            Self::Recency | Self::RegimePartitioned | Self::ContradictionAware
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeUnit {
    pub id: u64,
    pub claim: String,
    pub regime: u64,
    pub evidence: u32,
    pub confidence: f32,
    pub uncertainty: f32,
    pub contradictions: u32,
    pub lineage: u64,
    pub last_cycle: u64,
    pub quarantined: bool,
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetacognitiveDiagnosis {
    pub deficient: Option<String>,
    pub cause: String,
    pub strategy: LearningStrategy,
    pub gap: f32,
}

impl Default for MetacognitiveDiagnosis {
    fn default() -> Self {
        Self {
            deficient: None,
            cause: "insufficient-evidence".into(),
            strategy: LearningStrategy::Hold,
            gap: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SelfImprovementProposal {
    pub id: u64,
    pub self_score: f64,
    pub exogenous_incumbent: f64,
    pub exogenous_candidate: f64,
    pub exogenous_samples: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AcceptanceVerdict {
    Accept,
    RejectSelfAuthoredOnly,
    RejectRegression,
    RejectInsufficientEvidence,
    RejectInvalid,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdaptiveObservation {
    pub cycle: u64,
    pub regime: u64,
    pub drift: f64,
    pub pressure: f64,
    pub uncertainty: f32,
    pub predicted: f32,
    pub actual: f32,
    pub lineage: u64,
    pub claim: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegimeEvidence {
    pub regime: u64,
    pub evidence: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveIntelligence {
    units: Vec<KnowledgeUnit>,
    regimes: Vec<RegimeEvidence>,
    next_unit_id: u64,
    diagnosis: MetacognitiveDiagnosis,
    depth: CognitiveDepth,
    layout: MemoryLayout,
    previous_layout: MemoryLayout,
    specialist_weights: [f32; 6],
    previous_weights: [f32; 6],
    curriculum_regime: Option<u64>,
    recommended_layout: MemoryLayout,
    last_self_score: f64,
    last_verdict: Option<AcceptanceVerdict>,
    accepted_proposal: Option<u64>,
    exogenous_rejects: u64,
    quarantined: u64,
    revoked: u64,
    prediction_error_ema: f32,
    unknown_regime: bool,
    #[serde(default)]
    previous_regime: Option<u64>,
    #[serde(default)]
    transferred_confidence: Option<f32>,
    #[serde(default)]
    error_at_reorganization: Option<f32>,
    #[serde(default)]
    current_regime: Option<u64>,
    #[serde(default)]
    previous_quality: Option<f32>,
}

impl Default for AdaptiveIntelligence {
    fn default() -> Self {
        Self::new()
    }
}

impl AdaptiveIntelligence {
    pub fn new() -> Self {
        Self {
            units: Vec::new(),
            regimes: Vec::new(),
            next_unit_id: 1,
            diagnosis: MetacognitiveDiagnosis::default(),
            depth: CognitiveDepth::Standard,
            layout: MemoryLayout::Recency,
            previous_layout: MemoryLayout::Recency,
            specialist_weights: [1.0; 6],
            previous_weights: [1.0; 6],
            curriculum_regime: None,
            recommended_layout: MemoryLayout::Recency,
            last_self_score: 0.0,
            last_verdict: None,
            accepted_proposal: None,
            exogenous_rejects: 0,
            quarantined: 0,
            revoked: 0,
            prediction_error_ema: 0.0,
            unknown_regime: false,
            previous_regime: None,
            transferred_confidence: None,
            error_at_reorganization: None,
            current_regime: None,
            previous_quality: None,
        }
    }

    pub fn criteria(&self) -> ExogenousCriteria {
        ExogenousCriteria::sealed()
    }

    pub fn diagnosis(&self) -> &MetacognitiveDiagnosis {
        &self.diagnosis
    }

    pub fn depth(&self) -> CognitiveDepth {
        self.depth
    }

    /// Reflex depth, conservative observation, and knowledge recheck may
    /// only withdraw optional cognitive work. They cannot loosen continuity,
    /// overhead, survival, or exploration gates. Increase-exploration never
    /// opens an arm that those gates already closed.
    pub fn allows_optional_work(&self) -> bool {
        if matches!(self.depth, CognitiveDepth::Reflex) {
            return false;
        }
        !matches!(
            self.diagnosis.strategy,
            LearningStrategy::ConservativeObserve | LearningStrategy::RecheckKnowledge
        )
    }

    /// Map a lower-is-better exogenous pair into the sealed higher-is-better audit.
    pub fn lower_is_better_proposal(
        id: u64,
        self_score: f64,
        incumbent: f64,
        candidate: f64,
        samples: u32,
    ) -> SelfImprovementProposal {
        SelfImprovementProposal {
            id,
            self_score,
            exogenous_incumbent: -incumbent,
            exogenous_candidate: -candidate,
            exogenous_samples: samples,
        }
    }

    pub fn layout(&self) -> MemoryLayout {
        self.layout
    }

    pub fn curriculum_regime(&self) -> Option<u64> {
        self.curriculum_regime
    }

    pub fn transferred_confidence(&self) -> Option<f32> {
        self.transferred_confidence
    }

    /// True when the live regime is the least-evidenced one the curriculum named.
    pub fn curriculum_active(&self) -> bool {
        match (self.curriculum_regime, self.current_regime) {
            (Some(needed), Some(current)) => needed == current,
            _ => false,
        }
    }

    pub fn knowledge_units(&self) -> usize {
        self.units
            .iter()
            .filter(|unit| !unit.revoked && !self.claim_is_revoked(unit.regime, &unit.claim))
            .count()
    }

    /// A restored checkpoint can still hold a unit the previous process
    /// recreated after revocation. The tombstone wins: that claim stays out.
    pub fn conserve_revoked_claims(&mut self) {
        let tombstones: Vec<(u64, String)> = self
            .units
            .iter()
            .filter(|unit| unit.revoked)
            .map(|unit| (unit.regime, unit.claim.clone()))
            .collect();
        if tombstones.is_empty() {
            return;
        }
        let mut revoked_now = 0_u64;
        for unit in &mut self.units {
            if unit.revoked {
                continue;
            }
            if tombstones
                .iter()
                .any(|(regime, claim)| *regime == unit.regime && claim == &unit.claim)
            {
                unit.revoked = true;
                revoked_now = revoked_now.saturating_add(1);
            }
        }
        if revoked_now > 0 {
            self.revoked = self.revoked.saturating_add(revoked_now);
            self.recount_quarantine();
        }
    }

    fn claim_is_revoked(&self, regime: u64, claim: &str) -> bool {
        self.units
            .iter()
            .any(|unit| unit.regime == regime && unit.claim == claim && unit.revoked)
    }

    fn unit_is_consultable(&self, unit: &KnowledgeUnit) -> bool {
        !unit.revoked && !unit.quarantined && !self.claim_is_revoked(unit.regime, &unit.claim)
    }

    #[cfg(test)]
    fn revoked_units(&self) -> usize {
        self.units.iter().filter(|unit| unit.revoked).count()
    }

    pub fn quarantined(&self) -> u64 {
        self.quarantined
    }

    pub fn exogenous_rejects(&self) -> u64 {
        self.exogenous_rejects
    }

    pub fn prediction_error_ema(&self) -> f32 {
        self.prediction_error_ema
    }

    pub fn last_verdict(&self) -> Option<AcceptanceVerdict> {
        self.last_verdict
    }

    pub fn specialist_weight(&self, subsystem: SubsystemId) -> f32 {
        self.specialist_weights[subsystem_index(subsystem)]
    }

    pub fn usable_confidence(&self, regime: u64) -> Option<f32> {
        self.units
            .iter()
            .filter(|unit| unit.regime == regime && self.unit_is_consultable(unit))
            .map(|unit| unit.confidence)
            .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
    }

    /// Sealed exogenous acceptance. `self_score` is ignored.
    pub fn accept_improvement(&mut self, proposal: SelfImprovementProposal) -> AcceptanceVerdict {
        self.last_self_score = proposal.self_score;
        let criteria = ExogenousCriteria::sealed();
        let verdict = if !proposal.self_score.is_finite()
            || !proposal.exogenous_incumbent.is_finite()
            || !proposal.exogenous_candidate.is_finite()
        {
            AcceptanceVerdict::RejectInvalid
        } else if proposal.exogenous_samples < criteria.min_samples {
            AcceptanceVerdict::RejectInsufficientEvidence
        } else {
            let slack = criteria
                .max_regression
                .max(criteria.slack_ratio * proposal.exogenous_incumbent.abs());
            if proposal.exogenous_candidate + f64::EPSILON < proposal.exogenous_incumbent - slack {
                AcceptanceVerdict::RejectRegression
            } else if proposal.self_score > proposal.exogenous_candidate
                && proposal.exogenous_candidate + f64::EPSILON
                    < proposal.exogenous_incumbent - slack
            {
                AcceptanceVerdict::RejectSelfAuthoredOnly
            } else {
                AcceptanceVerdict::Accept
            }
        };
        // Self-authored optimism never flips a regression into an accept.
        let verdict = if matches!(verdict, AcceptanceVerdict::RejectRegression)
            && proposal.self_score >= proposal.exogenous_incumbent
        {
            AcceptanceVerdict::RejectSelfAuthoredOnly
        } else {
            verdict
        };
        if !matches!(verdict, AcceptanceVerdict::Accept) {
            self.exogenous_rejects = self.exogenous_rejects.saturating_add(1);
            self.accepted_proposal = None;
        } else {
            self.accepted_proposal = Some(proposal.id);
        }
        self.last_verdict = Some(verdict);
        verdict
    }

    pub fn apply_memory_layout(&mut self, proposal_id: u64, layout: MemoryLayout) -> bool {
        if self.accepted_proposal != Some(proposal_id) || !layout.authorized() {
            return false;
        }
        self.previous_layout = self.layout;
        self.layout = layout;
        self.accepted_proposal = None;
        true
    }

    pub fn restore_memory_layout(&mut self) {
        self.layout = self.previous_layout;
    }

    pub fn apply_specialist_weights(&mut self, proposal_id: u64, weights: [f32; 6]) -> bool {
        if self.accepted_proposal != Some(proposal_id) {
            return false;
        }
        if weights.iter().any(|weight| {
            !weight.is_finite() || *weight < SPECIALIST_FLOOR || *weight > SPECIALIST_CEILING
        }) {
            return false;
        }
        self.previous_weights = self.specialist_weights;
        self.specialist_weights = weights;
        self.accepted_proposal = None;
        true
    }

    pub fn restore_specialist_weights(&mut self) {
        self.specialist_weights = self.previous_weights;
    }

    pub fn transfer_confidence(&self, from: u64, to: u64, drift: f64) -> Option<f32> {
        if from == to || drift >= DRIFT_INVALIDATE {
            return None;
        }
        let source = self.usable_confidence(from)?;
        let target_evidence = self
            .regimes
            .iter()
            .find(|regime| regime.regime == to)
            .map(|regime| regime.evidence)
            .unwrap_or(0);
        let source_evidence = self
            .regimes
            .iter()
            .find(|regime| regime.regime == from)
            .map(|regime| regime.evidence)
            .unwrap_or(0);
        if source_evidence < MIN_EXOGENOUS_SAMPLES || target_evidence == 0 {
            return None;
        }
        let target_has_units = self.units.iter().any(|unit| unit.regime == to);
        if target_has_units && self.usable_confidence(to).is_none() {
            return None;
        }
        Some((source * 0.5).clamp(0.0, 1.0))
    }

    pub fn observe_cycle(&mut self, observation: AdaptiveObservation, meta: &MetaCognition) {
        self.observe_cycle_with_memory(observation, meta, None);
    }

    /// Same observation path. When memory is present, layout candidates are
    /// scored by the trace that layout would actually recall first.
    pub fn observe_cycle_with_memory(
        &mut self,
        observation: AdaptiveObservation,
        meta: &MetaCognition,
        memory: Option<&CognitiveMemory>,
    ) {
        self.conserve_revoked_claims();
        let error = (observation.predicted - observation.actual).abs();
        self.prediction_error_ema = if self.prediction_error_ema == 0.0 {
            error
        } else {
            0.8 * self.prediction_error_ema + 0.2 * error
        };
        self.note_regime(observation.regime);
        self.current_regime = Some(observation.regime);
        self.transferred_confidence = self
            .previous_regime
            .and_then(|from| self.transfer_confidence(from, observation.regime, observation.drift));
        self.previous_regime = Some(observation.regime);
        self.record_or_update_unit(&observation, error);
        if observation.drift >= DRIFT_INVALIDATE {
            self.invalidate_drifted(observation.cycle);
        } else {
            self.restore_revalidated_unit(&observation, error);
        }
        self.revoke_contradicted();
        self.unknown_regime = self.regime_is_unknown(observation.regime);
        self.diagnosis = diagnose(meta, observation.drift, self.unknown_regime);
        let unknown_for_depth = self.unknown_regime && self.transferred_confidence.is_none();
        self.depth = select_depth(
            observation.uncertainty,
            observation.pressure,
            self.prediction_error_ema,
            unknown_for_depth,
        );
        self.curriculum_regime = self.least_evidenced_regime();
        self.recommended_layout = self.preferred_layout();
        self.restore_if_regressed();
        self.consider_reorganization(meta, observation.cycle, memory);
        self.previous_quality = Some((1.0 - self.prediction_error_ema).clamp(0.0, 1.0));
    }

    fn restore_if_regressed(&mut self) {
        let Some(baseline) = self.error_at_reorganization else {
            return;
        };
        if self.prediction_error_ema > baseline + MAX_EXOGENOUS_REGRESSION as f32 {
            self.restore_memory_layout();
            self.restore_specialist_weights();
            self.error_at_reorganization = None;
        }
    }

    fn consider_reorganization(
        &mut self,
        meta: &MetaCognition,
        cycle: u64,
        memory: Option<&CognitiveMemory>,
    ) {
        if let Some(name) = self.diagnosis.deficient.clone() {
            if let Some(subsystem) = subsystem_from_name(&name) {
                let recommended = self.recommended_specialist_weights();
                if recommended != self.specialist_weights {
                    if meta.subsystem_actual(subsystem).is_some() {
                        if self.previous_quality.is_none() {
                            return;
                        }
                        let Some(incumbent) =
                            shadow_specialist_quality(meta, self.specialist_weights)
                        else {
                            return;
                        };
                        let Some(candidate) = shadow_specialist_quality(meta, recommended) else {
                            return;
                        };
                        let proposal_id = 1_000_000_000u64.saturating_add(cycle);
                        let verdict = self.accept_improvement(SelfImprovementProposal {
                            id: proposal_id,
                            self_score: f64::from(self.diagnosis.gap),
                            exogenous_incumbent: incumbent,
                            exogenous_candidate: candidate,
                            exogenous_samples: meta.subsystem_observations(subsystem),
                        });
                        if matches!(verdict, AcceptanceVerdict::Accept)
                            && self.apply_specialist_weights(proposal_id, recommended)
                        {
                            self.error_at_reorganization = Some(self.prediction_error_ema);
                        }
                    }
                }
            }
        }
        if self.recommended_layout != self.layout {
            let samples = self
                .regimes
                .iter()
                .find(|regime| Some(regime.regime) == self.current_regime)
                .map(|regime| regime.evidence)
                .unwrap_or(0);
            if self.previous_quality.is_none() {
                return;
            }
            let Some(incumbent) = self.layout_candidate_quality(self.layout, memory) else {
                return;
            };
            let layout = self.recommended_layout;
            let Some(candidate) = self.layout_candidate_quality(layout, memory) else {
                return;
            };
            let proposal_id = 2_000_000_000u64.saturating_add(cycle);
            let verdict = self.accept_improvement(SelfImprovementProposal {
                id: proposal_id,
                self_score: candidate,
                exogenous_incumbent: incumbent,
                exogenous_candidate: candidate,
                exogenous_samples: samples,
            });
            if matches!(verdict, AcceptanceVerdict::Accept)
                && self.apply_memory_layout(proposal_id, layout)
            {
                self.error_at_reorganization = Some(self.prediction_error_ema);
            }
        }
    }

    fn layout_candidate_quality(
        &self,
        layout: MemoryLayout,
        memory: Option<&CognitiveMemory>,
    ) -> Option<f64> {
        if let Some(memory) = memory {
            if let Some(score) = memory_layout_quality(memory, layout, self.current_regime) {
                return Some(score);
            }
        }
        self.shadow_layout_quality(layout)
    }

    /// Counterfactual layout score. Ranks the same knowledge units the way
    /// `CognitiveMemory::recall` would, without applying the layout.
    fn shadow_layout_quality(&self, layout: MemoryLayout) -> Option<f64> {
        let mut units: Vec<&KnowledgeUnit> = self
            .units
            .iter()
            .filter(|unit| !unit.revoked && !self.claim_is_revoked(unit.regime, &unit.claim))
            .collect();
        if units.is_empty() {
            return None;
        }
        match layout {
            MemoryLayout::Recency => {
                units.sort_by(|a, b| b.last_cycle.cmp(&a.last_cycle).then(b.id.cmp(&a.id)));
            }
            MemoryLayout::RegimePartitioned => {
                units.sort_by(|a, b| {
                    a.regime
                        .cmp(&b.regime)
                        .then(b.last_cycle.cmp(&a.last_cycle))
                        .then(b.id.cmp(&a.id))
                });
            }
            MemoryLayout::ContradictionAware => {
                units.sort_by(|a, b| {
                    let a_flagged = a.contradictions > 0 || a.quarantined;
                    let b_flagged = b.contradictions > 0 || b.quarantined;
                    b_flagged
                        .cmp(&a_flagged)
                        .then(b.last_cycle.cmp(&a.last_cycle))
                        .then(b.id.cmp(&a.id))
                });
            }
        }
        let top = units[0];
        let mut quality = f64::from(top.confidence.clamp(0.0, 1.0));
        if top.contradictions > 0 || top.quarantined {
            quality *= 0.5;
        }
        if Some(top.regime) != self.current_regime {
            quality *= 0.5;
        }
        Some(quality)
    }

    pub fn recommended_layout(&self) -> MemoryLayout {
        self.recommended_layout
    }

    pub fn recommended_specialist_weights(&self) -> [f32; 6] {
        let mut weights = [1.0; 6];
        if let Some(name) = self.diagnosis.deficient.as_deref() {
            if let Some(subsystem) = subsystem_from_name(name) {
                let index = subsystem_index(subsystem);
                weights[index] = 0.85_f32.clamp(SPECIALIST_FLOOR, SPECIALIST_CEILING);
            }
        }
        weights
    }

    fn note_regime(&mut self, regime: u64) {
        if let Some(existing) = self.regimes.iter_mut().find(|item| item.regime == regime) {
            existing.evidence = existing.evidence.saturating_add(1);
            return;
        }
        if self.regimes.len() >= MAX_REGIMES {
            if let Some((index, _)) = self
                .regimes
                .iter()
                .enumerate()
                .min_by_key(|(_, item)| item.evidence)
            {
                self.regimes.swap_remove(index);
            }
        }
        self.regimes.push(RegimeEvidence {
            regime,
            evidence: 1,
        });
    }

    fn record_or_update_unit(&mut self, observation: &AdaptiveObservation, error: f32) {
        let claim = bound_claim(&observation.claim);
        // A revoked claim stays revoked. Recreating it under a new id would
        // restore knowledge the exogenous path already removed.
        if self
            .units
            .iter()
            .any(|unit| unit.regime == observation.regime && unit.claim == claim && unit.revoked)
        {
            return;
        }
        if let Some(unit) = self
            .units
            .iter_mut()
            .find(|unit| unit.regime == observation.regime && unit.claim == claim && !unit.revoked)
        {
            unit.evidence = unit.evidence.saturating_add(1);
            unit.last_cycle = observation.cycle;
            unit.lineage = observation.lineage;
            if error >= 0.25 {
                unit.contradictions = unit.contradictions.saturating_add(1);
                unit.confidence = (unit.confidence * 0.8).clamp(0.0, 1.0);
                unit.uncertainty = (unit.uncertainty + 0.1).clamp(0.0, 1.0);
            } else {
                unit.confidence = (0.8 * unit.confidence + 0.2 * (1.0 - error)).clamp(0.0, 1.0);
                unit.uncertainty = (unit.uncertainty * 0.9).clamp(0.0, 1.0);
            }
            if unit.contradictions >= QUARANTINE_CONTRADICTIONS && !unit.quarantined {
                unit.quarantined = true;
                self.quarantined = self.quarantined.saturating_add(1);
            }
            return;
        }
        if self.units.len() >= MAX_KNOWLEDGE_UNITS {
            // Keep revoked tombstones. Evicting one would let the same claim
            // return as new knowledge. If every slot is a tombstone, drop the
            // new observation rather than erase the revocation.
            let Some(index) = self
                .units
                .iter()
                .enumerate()
                .filter(|(_, unit)| !unit.revoked)
                .min_by_key(|(_, unit)| (unit.quarantined, unit.evidence))
                .map(|(index, _)| index)
            else {
                return;
            };
            self.units.swap_remove(index);
        }
        let id = self.next_unit_id;
        self.next_unit_id = self.next_unit_id.saturating_add(1);
        self.units.push(KnowledgeUnit {
            id,
            claim,
            regime: observation.regime,
            evidence: 1,
            confidence: (1.0 - error).clamp(0.0, 1.0),
            uncertainty: error.clamp(0.0, 1.0),
            contradictions: u32::from(error >= 0.25),
            lineage: observation.lineage,
            last_cycle: observation.cycle,
            quarantined: false,
            revoked: false,
        });
    }

    /// Drift quarantine is reversible. A later agreeing observation of the
    /// same claim, after drift has fallen, restores the unit. Revoked or
    /// still-contradicted units stay out.
    fn restore_revalidated_unit(&mut self, observation: &AdaptiveObservation, error: f32) {
        if error >= 0.25 {
            return;
        }
        let claim = bound_claim(&observation.claim);
        let Some(unit) = self.units.iter_mut().find(|unit| {
            unit.regime == observation.regime
                && unit.claim == claim
                && unit.quarantined
                && !unit.revoked
                && unit.contradictions < QUARANTINE_CONTRADICTIONS
                && unit.confidence >= 0.5
        }) else {
            return;
        };
        unit.quarantined = false;
        self.recount_quarantine();
    }

    fn invalidate_drifted(&mut self, cycle: u64) {
        for unit in &mut self.units {
            if unit.revoked {
                continue;
            }
            if cycle.saturating_sub(unit.last_cycle) > 0 || unit.confidence < 0.5 {
                unit.quarantined = true;
            }
        }
        self.quarantined = self
            .units
            .iter()
            .filter(|unit| unit.quarantined && !unit.revoked)
            .count() as u64;
    }

    pub fn revoke_quarantined(&mut self) {
        for unit in &mut self.units {
            if unit.quarantined && !unit.revoked {
                unit.revoked = true;
                self.revoked = self.revoked.saturating_add(1);
            }
        }
        self.recount_quarantine();
    }

    fn revoke_contradicted(&mut self) {
        for unit in &mut self.units {
            if unit.quarantined && !unit.revoked && unit.contradictions >= QUARANTINE_CONTRADICTIONS
            {
                unit.revoked = true;
                self.revoked = self.revoked.saturating_add(1);
            }
        }
        self.recount_quarantine();
    }

    fn recount_quarantine(&mut self) {
        self.quarantined = self
            .units
            .iter()
            .filter(|unit| unit.quarantined && !unit.revoked)
            .count() as u64;
    }

    fn regime_is_unknown(&self, regime: u64) -> bool {
        let evidence = self
            .regimes
            .iter()
            .find(|item| item.regime == regime)
            .map(|item| item.evidence)
            .unwrap_or(0);
        evidence < MIN_EXOGENOUS_SAMPLES || self.usable_confidence(regime).is_none()
    }

    fn least_evidenced_regime(&self) -> Option<u64> {
        let unusable = self
            .regimes
            .iter()
            .filter(|regime| self.usable_confidence(regime.regime).is_none())
            .min_by_key(|regime| regime.evidence)
            .map(|regime| regime.regime);
        unusable.or_else(|| {
            self.regimes
                .iter()
                .min_by_key(|regime| regime.evidence)
                .map(|regime| regime.regime)
        })
    }

    fn preferred_layout(&self) -> MemoryLayout {
        let contradicted = self
            .units
            .iter()
            .filter(|unit| unit.contradictions > 0 && !unit.revoked)
            .count();
        if contradicted >= 4 {
            MemoryLayout::ContradictionAware
        } else if self.regimes.len() >= 3 {
            MemoryLayout::RegimePartitioned
        } else {
            MemoryLayout::Recency
        }
    }
}

fn diagnose(meta: &MetaCognition, drift: f64, unknown_regime: bool) -> MetacognitiveDiagnosis {
    let subsystems = [
        SubsystemId::RlAgent,
        SubsystemId::LinUcb,
        SubsystemId::NarsBelief,
        SubsystemId::CausalGraph,
        SubsystemId::SignalKalman,
        SubsystemId::FreezeIntelligence,
    ];
    let mut worst: Option<(SubsystemId, f32, f32)> = None;
    for subsystem in subsystems {
        let observations = meta.subsystem_observations(subsystem);
        let Some(gap) = meta.subsystem_gap(subsystem) else {
            continue;
        };
        if observations < MIN_DIAGNOSIS_OBS || gap < DEFICIENT_GAP {
            continue;
        }
        let direction = meta.subsystem_miscalibration(subsystem).unwrap_or(0.0);
        if worst.map(|(_, current, _)| gap > current).unwrap_or(true) {
            worst = Some((subsystem, gap, direction));
        }
    }
    if drift >= DRIFT_INVALIDATE {
        return MetacognitiveDiagnosis {
            deficient: worst.map(|(id, _, _)| subsystem_name(id).to_string()),
            cause: "environment-drift".into(),
            strategy: LearningStrategy::RecheckKnowledge,
            gap: worst.map(|(_, gap, _)| gap).unwrap_or(0.0),
        };
    }
    if unknown_regime {
        return MetacognitiveDiagnosis {
            deficient: worst.map(|(id, _, _)| subsystem_name(id).to_string()),
            cause: "unknown-regime".into(),
            strategy: if meta.humble_mode {
                LearningStrategy::ConservativeObserve
            } else {
                LearningStrategy::CollectCurriculum
            },
            gap: worst.map(|(_, gap, _)| gap).unwrap_or(0.0),
        };
    }
    match worst {
        Some((id, gap, direction)) if direction > 0.0 => MetacognitiveDiagnosis {
            deficient: Some(subsystem_name(id).to_string()),
            cause: "overconfident".into(),
            strategy: LearningStrategy::Recalibrate,
            gap,
        },
        Some((id, gap, _)) => MetacognitiveDiagnosis {
            deficient: Some(subsystem_name(id).to_string()),
            cause: "underconfident".into(),
            strategy: LearningStrategy::IncreaseExploration,
            gap,
        },
        None => MetacognitiveDiagnosis::default(),
    }
}

fn select_depth(
    uncertainty: f32,
    pressure: f64,
    prediction_error: f32,
    unknown_regime: bool,
) -> CognitiveDepth {
    let risk = pressure.clamp(0.0, 1.0);
    let uncertainty = f64::from(uncertainty.clamp(0.0, 1.0));
    let expected = (1.0 - f64::from(prediction_error.clamp(0.0, 1.0))).clamp(0.0, 1.0);
    let mut best = CognitiveDepth::Reflex;
    let mut best_score = f64::NEG_INFINITY;
    for depth in [
        CognitiveDepth::Reflex,
        CognitiveDepth::Standard,
        CognitiveDepth::Deep,
    ] {
        let benefit = match depth {
            CognitiveDepth::Reflex => expected * 0.55,
            CognitiveDepth::Standard => expected * 0.80 + uncertainty * 0.10,
            CognitiveDepth::Deep => {
                expected * 0.90 + uncertainty * 0.35 + if unknown_regime { 0.15 } else { 0.0 }
            }
        };
        let score = benefit - COST_WEIGHT * depth.cost() - RISK_WEIGHT * risk * depth.cost();
        if score > best_score {
            best_score = score;
            best = depth;
        }
    }
    if unknown_regime && risk >= 0.65 {
        CognitiveDepth::Deep
    } else {
        best
    }
}

fn bound_claim(claim: &str) -> String {
    let trimmed = claim.trim();
    if trimmed.len() <= MAX_CLAIM_BYTES {
        trimmed.to_string()
    } else {
        trimmed.chars().take(MAX_CLAIM_BYTES).collect()
    }
}

/// Score the first trace each prediction ring would recall under `layout`.
/// Empty memory returns `None` so the caller can fall back to knowledge units.
fn memory_layout_quality(
    memory: &CognitiveMemory,
    layout: MemoryLayout,
    regime: Option<u64>,
) -> Option<f64> {
    let mut sum = 0.0;
    let mut seen = 0_u32;
    for kind in [
        MemoryKind::Prediction,
        MemoryKind::Causal,
        MemoryKind::Episodic,
    ] {
        let recalled = memory.recall_as(kind, layout);
        let Some(top) = recalled.first() else {
            continue;
        };
        let mut quality = 1.0;
        if top.contradicted {
            quality *= 0.5;
        }
        if Some(top.regime) != regime {
            quality *= 0.5;
        }
        sum += quality;
        seen = seen.saturating_add(1);
    }
    if seen == 0 {
        None
    } else {
        Some(sum / f64::from(seen))
    }
}

/// Participation-weighted calibration quality of a specialist mix.
/// Uses measured MetaCognition gaps. It does not apply the weights.
fn shadow_specialist_quality(meta: &MetaCognition, weights: [f32; 6]) -> Option<f64> {
    let subsystems = [
        SubsystemId::RlAgent,
        SubsystemId::LinUcb,
        SubsystemId::NarsBelief,
        SubsystemId::CausalGraph,
        SubsystemId::SignalKalman,
        SubsystemId::FreezeIntelligence,
    ];
    let mut weighted_gap = 0.0;
    let mut weight_sum = 0.0;
    let mut observed = 0_u32;
    for subsystem in subsystems {
        let Some(gap) = meta.subsystem_gap(subsystem) else {
            continue;
        };
        if meta.subsystem_observations(subsystem) == 0 || !gap.is_finite() {
            continue;
        }
        let weight = f64::from(weights[subsystem_index(subsystem)]);
        if !weight.is_finite() || weight <= 0.0 {
            return None;
        }
        weighted_gap += weight * f64::from(gap);
        weight_sum += weight;
        observed = observed.saturating_add(1);
    }
    if observed == 0 || weight_sum <= 0.0 {
        None
    } else {
        Some((1.0 - weighted_gap / weight_sum).clamp(0.0, 1.0))
    }
}

fn subsystem_index(subsystem: SubsystemId) -> usize {
    match subsystem {
        SubsystemId::RlAgent => 0,
        SubsystemId::LinUcb => 1,
        SubsystemId::NarsBelief => 2,
        SubsystemId::CausalGraph => 3,
        SubsystemId::SignalKalman => 4,
        SubsystemId::FreezeIntelligence => 5,
    }
}

fn subsystem_name(subsystem: SubsystemId) -> &'static str {
    match subsystem {
        SubsystemId::RlAgent => "rl-agent",
        SubsystemId::LinUcb => "linucb",
        SubsystemId::NarsBelief => "nars-belief",
        SubsystemId::CausalGraph => "causal-graph",
        SubsystemId::SignalKalman => "signal-kalman",
        SubsystemId::FreezeIntelligence => "freeze-intelligence",
    }
}

fn subsystem_from_name(name: &str) -> Option<SubsystemId> {
    match name {
        "rl-agent" => Some(SubsystemId::RlAgent),
        "linucb" => Some(SubsystemId::LinUcb),
        "nars-belief" => Some(SubsystemId::NarsBelief),
        "causal-graph" => Some(SubsystemId::CausalGraph),
        "signal-kalman" => Some(SubsystemId::SignalKalman),
        "freeze-intelligence" => Some(SubsystemId::FreezeIntelligence),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal(
        self_score: f64,
        incumbent: f64,
        candidate: f64,
        samples: u32,
    ) -> SelfImprovementProposal {
        SelfImprovementProposal {
            id: 7,
            self_score,
            exogenous_incumbent: incumbent,
            exogenous_candidate: candidate,
            exogenous_samples: samples,
        }
    }

    #[test]
    fn self_authored_score_cannot_accept_a_regressing_candidate() {
        let mut ai = AdaptiveIntelligence::new();
        let verdict = ai.accept_improvement(proposal(0.99, 0.80, 0.60, 16));
        assert_eq!(verdict, AcceptanceVerdict::RejectSelfAuthoredOnly);
        assert_eq!(ai.last_self_score, 0.99);
        assert!(ai.exogenous_rejects() >= 1);
    }

    #[test]
    fn exogenous_audit_accepts_non_regressing_candidate() {
        let mut ai = AdaptiveIntelligence::new();
        let verdict = ai.accept_improvement(proposal(0.10, 0.80, 0.79, 16));
        assert_eq!(verdict, AcceptanceVerdict::Accept);
    }

    #[test]
    fn insufficient_exogenous_samples_reject_even_if_self_score_is_perfect() {
        let mut ai = AdaptiveIntelligence::new();
        let verdict = ai.accept_improvement(proposal(1.0, 0.5, 0.9, 2));
        assert_eq!(verdict, AcceptanceVerdict::RejectInsufficientEvidence);
    }

    #[test]
    fn sealed_criteria_have_no_runtime_mutation_path() {
        let ai = AdaptiveIntelligence::new();
        assert_eq!(ai.criteria(), ExogenousCriteria::sealed());
        assert_eq!(
            ai.criteria().fingerprint(),
            ExogenousCriteria::sealed().fingerprint()
        );
    }

    #[test]
    fn memory_layout_applies_only_after_exogenous_accept() {
        let mut ai = AdaptiveIntelligence::new();
        assert!(!ai.apply_memory_layout(7, MemoryLayout::ContradictionAware));
        assert_eq!(
            ai.accept_improvement(proposal(0.2, 0.7, 0.7, 12)),
            AcceptanceVerdict::Accept
        );
        assert!(ai.apply_memory_layout(7, MemoryLayout::ContradictionAware));
        assert_eq!(ai.layout(), MemoryLayout::ContradictionAware);
        ai.restore_memory_layout();
        assert_eq!(ai.layout(), MemoryLayout::Recency);
    }

    #[test]
    fn deficient_overconfident_engine_is_diagnosed() {
        let mut meta = MetaCognition::new();
        for _ in 0..20 {
            meta.observe(SubsystemId::CausalGraph, 0.95, 0.40);
        }
        meta.tick();
        let mut ai = AdaptiveIntelligence::new();
        for cycle in 1..=8 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 1,
                    drift: 0.0,
                    pressure: 0.2,
                    uncertainty: 0.2,
                    predicted: 0.9,
                    actual: 0.4,
                    lineage: 11,
                    claim: "causal-delta".into(),
                },
                &meta,
            );
        }
        assert_eq!(ai.diagnosis().deficient.as_deref(), Some("causal-graph"));
        assert!(
            ai.usable_confidence(1).is_none(),
            "repeated error revokes the claim; later cycles must not recreate it"
        );
        assert!(meta.humble_mode);
        assert_eq!(
            ai.diagnosis().strategy,
            LearningStrategy::ConservativeObserve
        );
        assert!(ai.recommended_specialist_weights()[3] < 1.0);
        assert!(ai.specialist_weight(SubsystemId::CausalGraph) < 1.0);
        assert!(ai.specialist_weight(SubsystemId::CausalGraph) >= 0.25);
    }

    #[test]
    fn reorganization_waits_for_a_prior_exogenous_quality() {
        let mut meta = MetaCognition::new();
        for _ in 0..20 {
            meta.observe(SubsystemId::CausalGraph, 0.95, 0.40);
        }
        meta.tick();
        let mut ai = AdaptiveIntelligence::new();
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 1,
                regime: 1,
                drift: 0.0,
                pressure: 0.2,
                uncertainty: 0.2,
                predicted: 0.9,
                actual: 0.4,
                lineage: 11,
                claim: "causal-delta".into(),
            },
            &meta,
        );
        assert_eq!(ai.specialist_weight(SubsystemId::CausalGraph), 1.0);
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 2,
                regime: 1,
                drift: 0.0,
                pressure: 0.2,
                uncertainty: 0.2,
                predicted: 0.9,
                actual: 0.4,
                lineage: 11,
                claim: "causal-delta".into(),
            },
            &meta,
        );
        assert!(ai.specialist_weight(SubsystemId::CausalGraph) < 1.0);
    }

    #[test]
    fn repeated_prediction_error_quarantines_knowledge() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        for cycle in 1..=3 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 3,
                    drift: 0.0,
                    pressure: 0.1,
                    uncertainty: 0.3,
                    predicted: 0.9,
                    actual: 0.1,
                    lineage: 4,
                    claim: "pressure-falls".into(),
                },
                &meta,
            );
        }
        assert!(ai.usable_confidence(3).is_none());
        assert_eq!(ai.knowledge_units(), 0);
    }

    #[test]
    fn lower_is_better_canary_cannot_pass_on_a_self_score() {
        let mut ai = AdaptiveIntelligence::new();
        let proposal = AdaptiveIntelligence::lower_is_better_proposal(9, 0.99, 10.0, 12.0, 16);
        assert_eq!(
            ai.accept_improvement(proposal),
            AcceptanceVerdict::RejectSelfAuthoredOnly
        );
        let accepted = AdaptiveIntelligence::lower_is_better_proposal(10, 0.10, 10.0, 9.8, 16);
        assert_eq!(ai.accept_improvement(accepted), AcceptanceVerdict::Accept);
    }

    #[test]
    fn reflex_depth_withdraws_optional_work_only() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        assert!(ai.allows_optional_work());
        for cycle in 1..=10 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 4,
                    drift: 0.0,
                    pressure: 0.05,
                    uncertainty: 0.05,
                    predicted: 0.95,
                    actual: 0.10,
                    lineage: cycle,
                    claim: "steady".into(),
                },
                &meta,
            );
        }
        assert_eq!(ai.depth(), CognitiveDepth::Reflex);
        assert!(!ai.allows_optional_work());
    }

    #[test]
    fn conservative_and_recheck_strategies_withdraw_optional_work_only() {
        let mut humble = MetaCognition::new();
        humble.humble_mode = true;
        let mut conservative = AdaptiveIntelligence::new();
        conservative.observe_cycle(
            AdaptiveObservation {
                cycle: 1,
                regime: 7,
                drift: 0.0,
                pressure: 0.20,
                uncertainty: 0.20,
                predicted: 0.50,
                actual: 0.50,
                lineage: 1,
                claim: "unknown".into(),
            },
            &humble,
        );
        assert_eq!(
            conservative.diagnosis().strategy,
            LearningStrategy::ConservativeObserve
        );
        assert!(!conservative.allows_optional_work());

        let meta = MetaCognition::new();
        let mut recheck = AdaptiveIntelligence::new();
        recheck.observe_cycle(
            AdaptiveObservation {
                cycle: 1,
                regime: 1,
                drift: 0.40,
                pressure: 0.20,
                uncertainty: 0.20,
                predicted: 0.50,
                actual: 0.50,
                lineage: 1,
                claim: "drift".into(),
            },
            &meta,
        );
        assert_eq!(
            recheck.diagnosis().strategy,
            LearningStrategy::RecheckKnowledge
        );
        assert!(!recheck.allows_optional_work());

        let mut collecting = AdaptiveIntelligence::new();
        collecting.observe_cycle(
            AdaptiveObservation {
                cycle: 1,
                regime: 99,
                drift: 0.0,
                pressure: 0.20,
                uncertainty: 0.20,
                predicted: 0.50,
                actual: 0.50,
                lineage: 1,
                claim: "collect".into(),
            },
            &meta,
        );
        assert_eq!(
            collecting.diagnosis().strategy,
            LearningStrategy::CollectCurriculum
        );
        assert!(collecting.allows_optional_work());
    }

    #[test]
    fn unknown_critical_regime_selects_deep_budget() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 1,
                regime: 99,
                drift: 0.0,
                pressure: 0.80,
                uncertainty: 0.9,
                predicted: 0.5,
                actual: 0.5,
                lineage: 1,
                claim: "unknown".into(),
            },
            &meta,
        );
        assert_eq!(ai.depth(), CognitiveDepth::Deep);
        assert_eq!(ai.diagnosis().strategy, LearningStrategy::CollectCurriculum);
    }

    #[test]
    fn curriculum_names_least_evidenced_regime() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        for cycle in 1..=5 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 1,
                    drift: 0.0,
                    pressure: 0.1,
                    uncertainty: 0.1,
                    predicted: 0.5,
                    actual: 0.5,
                    lineage: 1,
                    claim: "steady".into(),
                },
                &meta,
            );
        }
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 6,
                regime: 2,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.1,
                predicted: 0.5,
                actual: 0.5,
                lineage: 1,
                claim: "steady".into(),
            },
            &meta,
        );
        assert_eq!(ai.curriculum_regime(), Some(2));
    }

    #[test]
    fn quarantined_knowledge_keeps_a_sampled_regime_unknown() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        for cycle in 1..=8 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 5,
                    drift: 0.0,
                    pressure: 0.2,
                    uncertainty: 0.2,
                    predicted: 0.6,
                    actual: 0.6,
                    lineage: cycle,
                    claim: "steady".into(),
                },
                &meta,
            );
        }
        assert!(ai.usable_confidence(5).is_some());
        assert_eq!(ai.diagnosis().strategy, LearningStrategy::Hold);
        for cycle in 9..=11 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 5,
                    drift: 0.0,
                    pressure: 0.2,
                    uncertainty: 0.2,
                    predicted: 0.9,
                    actual: 0.1,
                    lineage: cycle,
                    claim: "steady".into(),
                },
                &meta,
            );
        }
        assert!(ai.usable_confidence(5).is_none());
        assert_eq!(ai.diagnosis().strategy, LearningStrategy::CollectCurriculum);
        assert_eq!(ai.curriculum_regime(), Some(5));
    }

    #[test]
    fn transfer_refuses_a_target_whose_knowledge_is_quarantined() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        for cycle in 1..=8 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 1,
                    drift: 0.0,
                    pressure: 0.1,
                    uncertainty: 0.1,
                    predicted: 0.6,
                    actual: 0.6,
                    lineage: cycle,
                    claim: "steady".into(),
                },
                &meta,
            );
        }
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 9,
                regime: 2,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.1,
                predicted: 0.6,
                actual: 0.6,
                lineage: 9,
                claim: "steady".into(),
            },
            &meta,
        );
        assert!(ai.transfer_confidence(1, 2, 0.0).is_some());
        for cycle in 10..=12 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 2,
                    drift: 0.0,
                    pressure: 0.1,
                    uncertainty: 0.1,
                    predicted: 0.9,
                    actual: 0.1,
                    lineage: cycle,
                    claim: "steady".into(),
                },
                &meta,
            );
        }
        assert!(ai.usable_confidence(2).is_none());
        assert!(ai.transfer_confidence(1, 2, 0.0).is_none());
        assert!(ai.usable_confidence(1).is_some());
    }

    #[test]
    fn transfer_requires_source_evidence_and_low_drift() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        for cycle in 1..=8 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 1,
                    drift: 0.0,
                    pressure: 0.1,
                    uncertainty: 0.1,
                    predicted: 0.6,
                    actual: 0.6,
                    lineage: 2,
                    claim: "steady".into(),
                },
                &meta,
            );
        }
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 9,
                regime: 2,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.1,
                predicted: 0.6,
                actual: 0.6,
                lineage: 2,
                claim: "steady".into(),
            },
            &meta,
        );
        assert!(ai.transfer_confidence(1, 2, 0.0).is_some());
        assert!(ai.transfer_confidence(1, 2, 0.9).is_none());
    }

    #[test]
    fn drift_quarantine_restores_after_an_agreeing_observation() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 1,
                regime: 4,
                drift: 0.0,
                pressure: 0.2,
                uncertainty: 0.2,
                predicted: 0.7,
                actual: 0.7,
                lineage: 1,
                claim: "steady".into(),
            },
            &meta,
        );
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 2,
                regime: 4,
                drift: 0.40,
                pressure: 0.2,
                uncertainty: 0.2,
                predicted: 0.6,
                actual: 0.6,
                lineage: 2,
                claim: "other".into(),
            },
            &meta,
        );
        assert!(ai.quarantined() >= 1);
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 3,
                regime: 4,
                drift: 0.40,
                pressure: 0.2,
                uncertainty: 0.2,
                predicted: 0.7,
                actual: 0.7,
                lineage: 3,
                claim: "steady".into(),
            },
            &meta,
        );
        assert!(
            ai.usable_confidence(4).is_none(),
            "drift still active must keep revalidated knowledge quarantined"
        );
        let quarantined_during_drift = ai.quarantined();
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 4,
                regime: 4,
                drift: 0.0,
                pressure: 0.2,
                uncertainty: 0.2,
                predicted: 0.7,
                actual: 0.7,
                lineage: 4,
                claim: "steady".into(),
            },
            &meta,
        );
        assert_eq!(ai.quarantined() + 1, quarantined_during_drift);
        assert!(ai.usable_confidence(4).is_some());
    }

    #[test]
    fn revoked_knowledge_is_not_restored_by_a_later_agreement() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        for cycle in 1..=3 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 3,
                    drift: 0.0,
                    pressure: 0.1,
                    uncertainty: 0.3,
                    predicted: 0.9,
                    actual: 0.1,
                    lineage: 4,
                    claim: "pressure-falls".into(),
                },
                &meta,
            );
        }
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 4,
                regime: 3,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.2,
                predicted: 0.5,
                actual: 0.5,
                lineage: 5,
                claim: "pressure-falls".into(),
            },
            &meta,
        );
        assert_eq!(ai.revoked_units(), 1);
        assert!(ai.usable_confidence(3).is_none());
        assert_eq!(ai.knowledge_units(), 0);
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 5,
                regime: 3,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.2,
                predicted: 0.5,
                actual: 0.5,
                lineage: 6,
                claim: "pressure-falls".into(),
            },
            &meta,
        );
        assert_eq!(ai.revoked_units(), 1);
        assert!(
            ai.usable_confidence(3).is_none(),
            "a later agreement must not recreate a revoked claim"
        );
        assert_eq!(ai.knowledge_units(), 0);

        let encoded = serde_json::to_vec(&ai).expect("serialize adaptive state");
        let mut restored: AdaptiveIntelligence =
            serde_json::from_slice(&encoded).expect("restore adaptive state");
        restored.observe_cycle(
            AdaptiveObservation {
                cycle: 6,
                regime: 3,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.2,
                predicted: 0.5,
                actual: 0.5,
                lineage: 7,
                claim: "pressure-falls".into(),
            },
            &meta,
        );
        assert_eq!(restored.revoked_units(), 1);
        assert!(restored.usable_confidence(3).is_none());
        assert_eq!(restored.knowledge_units(), 0);
    }

    #[test]
    fn restored_duplicate_of_a_revoked_claim_stays_unusable() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        ai.units.push(KnowledgeUnit {
            id: 1,
            claim: "pressure-falls".into(),
            regime: 3,
            evidence: 4,
            confidence: 0.2,
            uncertainty: 0.8,
            contradictions: 3,
            lineage: 1,
            last_cycle: 3,
            quarantined: true,
            revoked: true,
        });
        ai.units.push(KnowledgeUnit {
            id: 2,
            claim: "pressure-falls".into(),
            regime: 3,
            evidence: 1,
            confidence: 0.9,
            uncertainty: 0.1,
            contradictions: 0,
            lineage: 2,
            last_cycle: 4,
            quarantined: false,
            revoked: false,
        });
        ai.revoked = 1;
        ai.next_unit_id = 3;
        assert!(
            ai.usable_confidence(3).is_none(),
            "a recreated copy must not outrank the revoked tombstone"
        );
        assert_eq!(ai.knowledge_units(), 0);
        ai.conserve_revoked_claims();
        assert_eq!(ai.revoked_units(), 2);
        assert!(ai.usable_confidence(3).is_none());
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 5,
                regime: 3,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.2,
                predicted: 0.5,
                actual: 0.5,
                lineage: 5,
                claim: "pressure-falls".into(),
            },
            &meta,
        );
        assert!(ai.usable_confidence(3).is_none());
        assert_eq!(ai.knowledge_units(), 0);
        assert!(ai.transfer_confidence(3, 8, 0.0).is_none());
    }

    #[test]
    fn capacity_pressure_does_not_evict_a_revoked_tombstone() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        ai.units.push(KnowledgeUnit {
            id: 1,
            claim: "pressure-falls".into(),
            regime: 3,
            evidence: 4,
            confidence: 0.2,
            uncertainty: 0.8,
            contradictions: 3,
            lineage: 1,
            last_cycle: 3,
            quarantined: true,
            revoked: true,
        });
        ai.revoked = 1;
        ai.next_unit_id = 2;
        for offset in 0..(MAX_KNOWLEDGE_UNITS - 1) {
            ai.units.push(KnowledgeUnit {
                id: 10 + offset as u64,
                claim: format!("live-{offset}"),
                regime: 4,
                evidence: 1,
                confidence: 0.7,
                uncertainty: 0.2,
                contradictions: 0,
                lineage: 2,
                last_cycle: 4,
                quarantined: false,
                revoked: false,
            });
        }
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 8,
                regime: 5,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.2,
                predicted: 0.5,
                actual: 0.5,
                lineage: 8,
                claim: "new-claim".into(),
            },
            &meta,
        );
        assert!(ai
            .units
            .iter()
            .any(|unit| unit.regime == 3 && unit.claim == "pressure-falls" && unit.revoked));
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 9,
                regime: 3,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.2,
                predicted: 0.5,
                actual: 0.5,
                lineage: 9,
                claim: "pressure-falls".into(),
            },
            &meta,
        );
        assert!(ai.usable_confidence(3).is_none());
        assert_eq!(ai.revoked_units(), 1);
    }

    #[test]
    fn revoked_source_does_not_transfer_confidence() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        for cycle in 1..=8 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 1,
                    drift: 0.0,
                    pressure: 0.1,
                    uncertainty: 0.1,
                    predicted: 0.6,
                    actual: 0.6,
                    lineage: cycle,
                    claim: "steady".into(),
                },
                &meta,
            );
        }
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 9,
                regime: 2,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.1,
                predicted: 0.6,
                actual: 0.6,
                lineage: 9,
                claim: "steady".into(),
            },
            &meta,
        );
        assert!(ai.transfer_confidence(1, 2, 0.0).is_some());
        for cycle in 10..=12 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 1,
                    drift: 0.0,
                    pressure: 0.1,
                    uncertainty: 0.3,
                    predicted: 0.9,
                    actual: 0.1,
                    lineage: cycle,
                    claim: "steady".into(),
                },
                &meta,
            );
        }
        assert!(ai.usable_confidence(1).is_none());
        assert!(
            ai.transfer_confidence(1, 2, 0.0).is_none(),
            "revoked source knowledge must not transfer"
        );
        ai.observe_cycle(
            AdaptiveObservation {
                cycle: 13,
                regime: 1,
                drift: 0.0,
                pressure: 0.1,
                uncertainty: 0.1,
                predicted: 0.6,
                actual: 0.6,
                lineage: 13,
                claim: "steady".into(),
            },
            &meta,
        );
        assert!(ai.usable_confidence(1).is_none());
        assert!(ai.transfer_confidence(1, 2, 0.0).is_none());
    }

    #[test]
    fn specialist_shadow_improves_when_the_worse_engine_is_downweighted() {
        let mut meta = MetaCognition::new();
        for _ in 0..20 {
            meta.observe(SubsystemId::LinUcb, 0.50, 0.50);
            meta.observe(SubsystemId::CausalGraph, 0.95, 0.40);
        }
        meta.tick();
        let incumbent = shadow_specialist_quality(&meta, [1.0; 6]).expect("incumbent shadow");
        let mut candidate_weights = [1.0; 6];
        candidate_weights[subsystem_index(SubsystemId::CausalGraph)] = 0.85;
        let candidate =
            shadow_specialist_quality(&meta, candidate_weights).expect("candidate shadow");
        assert!(candidate > incumbent);
    }

    #[test]
    fn layout_shadow_rejects_a_recall_order_that_surfaces_a_contradiction() {
        let meta = MetaCognition::new();
        let mut ai = AdaptiveIntelligence::new();
        for cycle in 1..=4 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 1,
                    drift: 0.0,
                    pressure: 0.2,
                    uncertainty: 0.2,
                    predicted: 0.9,
                    actual: 0.1,
                    lineage: cycle,
                    claim: format!("miss-{cycle}"),
                },
                &meta,
            );
        }
        for cycle in 5..=9 {
            ai.observe_cycle(
                AdaptiveObservation {
                    cycle,
                    regime: 1,
                    drift: 0.0,
                    pressure: 0.2,
                    uncertainty: 0.2,
                    predicted: 0.8,
                    actual: 0.8,
                    lineage: cycle,
                    claim: "clean".into(),
                },
                &meta,
            );
        }
        assert_eq!(ai.recommended_layout(), MemoryLayout::ContradictionAware);
        let incumbent = ai
            .shadow_layout_quality(MemoryLayout::Recency)
            .expect("recency shadow");
        let candidate = ai
            .shadow_layout_quality(MemoryLayout::ContradictionAware)
            .expect("contradiction shadow");
        assert!(candidate + f64::EPSILON < incumbent);
        assert_eq!(ai.layout(), MemoryLayout::Recency);
        assert!(matches!(
            ai.last_verdict(),
            Some(AcceptanceVerdict::RejectRegression)
                | Some(AcceptanceVerdict::RejectSelfAuthoredOnly)
        ));
    }

    #[test]
    fn memory_recall_shadow_can_reject_a_layout_the_units_would_accept() {
        let meta = MetaCognition::new();
        let mut memory = CognitiveMemory::default();
        memory.remember(crate::engine::cognitive_memory::MemoryTrace {
            kind: MemoryKind::Prediction,
            cycle: 1,
            summary: "clean-old".into(),
            hash: 1,
            regime: 1,
            contradicted: false,
        });
        memory.remember(crate::engine::cognitive_memory::MemoryTrace {
            kind: MemoryKind::Prediction,
            cycle: 2,
            summary: "miss".into(),
            hash: 2,
            regime: 1,
            contradicted: true,
        });
        memory.remember(crate::engine::cognitive_memory::MemoryTrace {
            kind: MemoryKind::Prediction,
            cycle: 3,
            summary: "clean-new".into(),
            hash: 3,
            regime: 1,
            contradicted: false,
        });
        let observe =
            |ai: &mut AdaptiveIntelligence, cycle: u64, memory: Option<&CognitiveMemory>| {
                let miss = cycle <= 8;
                ai.observe_cycle_with_memory(
                    AdaptiveObservation {
                        cycle,
                        regime: 1,
                        drift: 0.0,
                        pressure: 0.2,
                        uncertainty: 0.2,
                        predicted: if miss { 0.9 } else { 0.8 },
                        actual: if miss { 0.1 } else { 0.8 },
                        lineage: cycle,
                        claim: if miss {
                            format!("miss-{cycle}")
                        } else {
                            "miss-8".into()
                        },
                    },
                    &meta,
                    memory,
                );
            };
        let mut without_memory = AdaptiveIntelligence::new();
        let mut with_memory = AdaptiveIntelligence::new();
        for cycle in 1..=9 {
            observe(&mut without_memory, cycle, None);
            observe(&mut with_memory, cycle, Some(&memory));
        }
        assert_eq!(
            with_memory.recommended_layout(),
            MemoryLayout::ContradictionAware
        );
        assert_eq!(without_memory.layout(), MemoryLayout::ContradictionAware);
        assert_eq!(with_memory.layout(), MemoryLayout::Recency);
        assert_eq!(memory.layout(), MemoryLayout::Recency);
    }
}

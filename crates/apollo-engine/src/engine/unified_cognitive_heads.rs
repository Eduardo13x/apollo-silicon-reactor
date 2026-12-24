//! Bounded heads and the single planner for Apollo's typed cognitive model.
//!
//! Specialist engines contribute correlated teacher signals. They cannot
//! choose an actuator: this module resolves support once per causal group,
//! applies uncertainty, and emits a small deterministic plan.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::engine::cognitive_contract::{
    ActionNomination, BoundedProbability, BoundedSupportSet, CognitiveIdentity, EvidenceOrigin,
    ExpectedOutcome, ExpertId, IntentSemanticKey, NominationSource, OutcomeDirection, ProposalId,
    SignalFamily, UnifiedIntent, MAX_SUPPORT_ORIGINS,
};
use crate::engine::proof_chain::{sha256, ChainLink, GENESIS_DIGEST};
use crate::engine::telemetry_medallion::EvidenceTier;
use crate::engine::unified_cognitive_state::{BoundedLatent, UnifiedState};

pub const MAX_TEACHER_SIGNALS: usize = 64;
pub const MAX_TEACHER_INTENTS: usize = 16;
pub const MAX_SOFT_ACTIONS_PER_CYCLE: usize = 2;
pub const MAX_DISRUPTIVE_ACTIONS_PER_CYCLE: usize = 1;
pub const MAX_RECOMMENDATIONS_PER_CYCLE: usize = 2;
pub const MAX_ACTION_NOMINATIONS: usize =
    crate::engine::action_accumulator::MAX_ADAPTIVE_ENTRIES_PER_CYCLE;
pub const MAX_RANKED_CANDIDATES: usize = 32;
pub const MAX_ABSTENTIONS_PER_CYCLE: usize = 8;
pub const MAX_PLAN_REJECTIONS: usize = 16;
pub const UNIFIED_HEAD_COUNT: usize = 10;
pub const MIN_ABSORPTION_CASES: u64 = 500;
pub const MIN_HEALTHY_MILLIS: u64 = 15 * 60 * 1_000;
const DECISIVE_VETO_THRESHOLD: f32 = 0.80;
const ABSTAIN_UNCERTAINTY: f32 = 0.90;
const RECOMMEND_PROBABILITY_FLOOR: f32 = 0.50;
const RECOMMEND_CONFIDENCE_FLOOR: f32 = 0.50;
pub const SOFT_APPLY_PROBABILITY_FLOOR: f32 = 0.60;
pub const SOFT_APPLY_CONFIDENCE_FLOOR: f32 = 0.60;
pub const DISRUPTIVE_APPLY_PROBABILITY_FLOOR: f32 = 0.75;
pub const DISRUPTIVE_APPLY_CONFIDENCE_FLOOR: f32 = 0.75;
const SYSTEMIC_LOW_DEMAND_THRESHOLD: f32 = 0.20;
const SYSTEMIC_EMERGING_RISK_THRESHOLD: f32 = 0.35;
const SYSTEMIC_SELF_COST_THRESHOLD: f32 = 0.80;
const SYSTEMIC_THERMAL_COST_THRESHOLD: f32 = 0.80;
const SYSTEMIC_APPLY_MARGIN: f32 = 0.01;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactorPolarity {
    Support,
    Veto,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TeacherSignal {
    pub origin: EvidenceOrigin,
    strength: BoundedProbability,
    pub polarity: FactorPolarity,
}

impl TeacherSignal {
    pub fn new(
        origin: EvidenceOrigin,
        strength: f32,
        polarity: FactorPolarity,
    ) -> Result<Self, &'static str> {
        Ok(Self {
            origin,
            strength: BoundedProbability::try_new(strength)?,
            polarity,
        })
    }

    pub fn strength(&self) -> f32 {
        self.strength.get()
    }
}

/// A specialist/oracle may describe a typed action candidate, but it cannot
/// attach production generation authority itself. `CognitiveRuntime` performs
/// the only conversion into an `ActionNomination`.
#[derive(Debug, Clone, PartialEq)]
pub struct TeacherIntent {
    pub origin: EvidenceOrigin,
    pub intent: UnifiedIntent,
    pub expected: ExpectedOutcome,
    pub probability: BoundedProbability,
    pub confidence: BoundedProbability,
    pub uncertainty: BoundedProbability,
    pub tier: EvidenceTier,
}

impl TeacherIntent {
    #[allow(clippy::too_many_arguments)]
    pub fn try_new(
        origin: EvidenceOrigin,
        intent: UnifiedIntent,
        expected: ExpectedOutcome,
        probability: f32,
        confidence: f32,
        uncertainty: f32,
        tier: EvidenceTier,
    ) -> Result<Self, &'static str> {
        intent.validate()?;
        if expected.horizon_cycles == 0 {
            return Err("teacher expected outcome horizon must be nonzero");
        }
        Ok(Self {
            origin,
            intent,
            expected,
            probability: BoundedProbability::try_new(probability)?,
            confidence: BoundedProbability::try_new(confidence)?,
            uncertainty: BoundedProbability::try_new(uncertainty)?,
            tier,
        })
    }

    pub fn into_runtime_nomination(
        self,
        identity: CognitiveIdentity,
    ) -> Result<ActionNomination, &'static str> {
        ActionNomination::try_new_scored(
            identity,
            nomination_source_for_teacher(self.origin.producer),
            self.origin,
            self.intent,
            self.expected,
            self.probability,
            self.confidence,
            self.uncertainty,
            self.tier,
        )
    }

    pub fn nomination_source(&self) -> NominationSource {
        nomination_source_for_teacher(self.origin.producer)
    }
}

fn nomination_source_for_teacher(expert: ExpertId) -> NominationSource {
    match expert {
        ExpertId::Native => NominationSource::NativeTargeting,
        ExpertId::WorldModel => NominationSource::WorldModel,
        ExpertId::Jepa => NominationSource::Jepa,
        ExpertId::Nars => NominationSource::Nars,
        ExpertId::Markov => NominationSource::Markov,
        ExpertId::Mpc => NominationSource::Mpc,
        ExpertId::Causal => NominationSource::Causal,
        ExpertId::Survival => NominationSource::Survival,
        ExpertId::Companion => NominationSource::Companion,
        ExpertId::LearnedPolicy => NominationSource::LearnedPolicy,
        ExpertId::DeterministicOracle => NominationSource::LegacyAdapter,
    }
}

/// Teacher input before the planner. Raw signals are bounded, while effective
/// signals are reduced to one conservative representative per correlation
/// group.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HeadFactors {
    signals: Vec<TeacherSignal>,
}

impl HeadFactors {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Build correlated-group-safe host risk factors from live survival,
    /// thermal, and stutter detectors. Non-finite or non-positive strengths are
    /// ignored so missing/corrupt sensors cannot manufacture a veto.
    pub fn from_host_risks(
        episode: u64,
        memory_veto: f32,
        thermal_veto: f32,
        stutter_veto: f32,
    ) -> Self {
        let mut signals = Vec::with_capacity(3);
        let candidates = [
            (
                1_u64,
                ExpertId::Survival,
                SignalFamily::Survival,
                memory_veto,
            ),
            (
                2_u64,
                ExpertId::Survival,
                SignalFamily::Energy,
                thermal_veto,
            ),
            (
                3_u64,
                ExpertId::Native,
                SignalFamily::Interaction,
                stutter_veto,
            ),
        ];
        for (correlation_group, producer, signal_family, raw_strength) in candidates {
            if !raw_strength.is_finite() || raw_strength <= 0.0 {
                continue;
            }
            if let Ok(signal) = TeacherSignal::new(
                EvidenceOrigin {
                    episode,
                    signal_family,
                    producer,
                    correlation_group,
                },
                raw_strength.clamp(0.0, 1.0),
                FactorPolarity::Veto,
            ) {
                signals.push(signal);
            }
        }
        Self { signals }
    }

    pub fn try_new(signals: Vec<TeacherSignal>) -> Result<Self, &'static str> {
        if signals.len() > MAX_TEACHER_SIGNALS {
            return Err("teacher signal capacity exceeded");
        }
        let unique_groups: BTreeSet<_> = signals
            .iter()
            .map(|signal| signal.origin.correlation_group)
            .collect();
        // Keep one provenance slot reserved for the winning nomination itself.
        if unique_groups.len() > MAX_SUPPORT_ORIGINS.saturating_sub(1) {
            return Err("teacher support capacity exceeded");
        }
        Ok(Self { signals })
    }

    pub fn signals(&self) -> &[TeacherSignal] {
        &self.signals
    }

    pub fn effective_signals(&self) -> Vec<TeacherSignal> {
        let mut sorted = self.signals.clone();
        sorted.sort_by_key(|signal| {
            (
                signal.origin.correlation_group,
                signal.origin.episode,
                format!("{:?}", signal.origin.producer),
            )
        });
        let mut effective = BTreeMap::<u64, TeacherSignal>::new();
        for signal in sorted {
            effective
                .entry(signal.origin.correlation_group)
                .and_modify(|existing| *existing = conservative_signal(existing, &signal))
                .or_insert(signal);
        }
        effective.into_values().collect()
    }

    pub fn support(&self) -> BoundedSupportSet {
        let mut support = BoundedSupportSet::new();
        for signal in self.effective_signals() {
            let _ = support.insert(signal.origin);
        }
        support
    }

    fn has_decisive_veto(&self) -> bool {
        self.effective_signals().iter().any(|signal| {
            signal.polarity == FactorPolarity::Veto && signal.strength() >= DECISIVE_VETO_THRESHOLD
        })
    }
}

fn conservative_signal(existing: &TeacherSignal, candidate: &TeacherSignal) -> TeacherSignal {
    match (existing.polarity, candidate.polarity) {
        (FactorPolarity::Veto, FactorPolarity::Support) => existing.clone(),
        (FactorPolarity::Support, FactorPolarity::Veto) => candidate.clone(),
        _ if candidate.strength() > existing.strength() => candidate.clone(),
        _ => existing.clone(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AbsorptionState {
    Teacher,
    Shadow,
    Canary,
    Absorbed,
    Retired,
}

impl Default for AbsorptionState {
    fn default() -> Self {
        Self::Shadow
    }
}

impl AbsorptionState {
    pub const fn rank(self) -> u8 {
        match self {
            Self::Teacher => 0,
            Self::Shadow => 1,
            Self::Canary => 2,
            Self::Absorbed => 3,
            Self::Retired => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum UnifiedHead {
    Representation = 0,
    Dynamics = 1,
    Temporal = 2,
    Belief = 3,
    Causal = 4,
    Value = 5,
    Planner = 6,
    Survival = 7,
    Meta = 8,
    Action = 9,
}

impl UnifiedHead {
    pub const ALL: [Self; UNIFIED_HEAD_COUNT] = [
        Self::Representation,
        Self::Dynamics,
        Self::Temporal,
        Self::Belief,
        Self::Causal,
        Self::Value,
        Self::Planner,
        Self::Survival,
        Self::Meta,
        Self::Action,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Representation => "representation",
            Self::Dynamics => "dynamics",
            Self::Temporal => "temporal",
            Self::Belief => "belief",
            Self::Causal => "causal",
            Self::Value => "value",
            Self::Planner => "planner",
            Self::Survival => "survival",
            Self::Meta => "meta",
            Self::Action => "action",
        }
    }

    pub const fn teachers(self) -> &'static [ExpertId] {
        match self {
            Self::Representation => &[ExpertId::Jepa],
            Self::Dynamics => &[ExpertId::WorldModel],
            Self::Temporal => &[ExpertId::Markov],
            Self::Belief => &[ExpertId::Nars],
            Self::Causal => &[ExpertId::Causal],
            Self::Value => &[ExpertId::LearnedPolicy],
            Self::Planner => &[ExpertId::Mpc],
            Self::Survival => &[ExpertId::Survival],
            Self::Meta => &[ExpertId::DeterministicOracle],
            Self::Action => &[ExpertId::Native, ExpertId::Companion],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HeadParityEvidence {
    pub shadow_eligible: u64,
    pub shadow_within_tolerance: u64,
    pub canary_eligible: u64,
    pub canary_within_tolerance: u64,
    pub healthy_millis: u64,
    pub deadlines_total: u64,
    pub deadlines_met: u64,
    pub protected_or_identity_violations: u64,
    pub unhandled_rollback_failures: u64,
    pub abstention_checks: u64,
    pub calibrated_abstentions: u64,
    pub baseline_p95_ms: Option<f32>,
    pub candidate_p95_ms: Option<f32>,
    pub resource_budget_ok: bool,
    pub quality_budget_ok: bool,
    pub utility_parity: bool,
    pub parent_rollback_verified: bool,
    pub specialist_decision_required: bool,
    pub specialist_hot_path_enabled: bool,
    /// Scored UX observations. Missing, stale, and below-minimum probes are
    /// not counted, so they cannot satisfy the expansion gate.
    #[serde(default)]
    pub ux_scored: u64,
    /// Consecutive scored observations that were not a regression.
    /// A degraded or broken score resets this to zero.
    #[serde(default)]
    pub ux_healthy_streak: u64,
    /// Cumulative scored regressions. Kept for the audit; the gate uses the streak.
    #[serde(default)]
    pub ux_regressions: u64,
}

impl Default for HeadParityEvidence {
    fn default() -> Self {
        Self {
            shadow_eligible: 0,
            shadow_within_tolerance: 0,
            canary_eligible: 0,
            canary_within_tolerance: 0,
            healthy_millis: 0,
            deadlines_total: 0,
            deadlines_met: 0,
            protected_or_identity_violations: 0,
            unhandled_rollback_failures: 0,
            abstention_checks: 0,
            calibrated_abstentions: 0,
            baseline_p95_ms: None,
            candidate_p95_ms: None,
            resource_budget_ok: false,
            quality_budget_ok: false,
            utility_parity: false,
            parent_rollback_verified: false,
            specialist_decision_required: true,
            specialist_hot_path_enabled: true,
            ux_scored: 0,
            ux_healthy_streak: 0,
            ux_regressions: 0,
        }
    }
}

impl HeadParityEvidence {
    pub fn record_shadow_case(
        &mut self,
        within_tolerance: bool,
        deadline_met: bool,
        healthy_millis: u64,
    ) {
        self.shadow_eligible = self.shadow_eligible.saturating_add(1);
        if within_tolerance {
            self.shadow_within_tolerance = self.shadow_within_tolerance.saturating_add(1);
        }
        self.deadlines_total = self.deadlines_total.saturating_add(1);
        if deadline_met {
            self.deadlines_met = self.deadlines_met.saturating_add(1);
        }
        self.healthy_millis = self.healthy_millis.saturating_add(healthy_millis);
    }

    /// One scored UX observation. Callers must not pass a probe that
    /// [`crate::engine::latency_monitor::assess_latency`] refused to score.
    /// The minimum in [`crate::engine::latency_monitor::LATENCY_MIN_SAMPLES`]
    /// is the expansion requirement and is not lowered here.
    pub fn record_scored_ux(&mut self, regressed: bool) {
        self.ux_scored = self.ux_scored.saturating_add(1);
        if regressed {
            self.ux_regressions = self.ux_regressions.saturating_add(1);
            self.ux_healthy_streak = 0;
        } else {
            self.ux_healthy_streak = self.ux_healthy_streak.saturating_add(1);
        }
    }

    pub fn record_canary_case(&mut self, within_tolerance: bool, deadline_met: bool) {
        self.canary_eligible = self.canary_eligible.saturating_add(1);
        if within_tolerance {
            self.canary_within_tolerance = self.canary_within_tolerance.saturating_add(1);
        }
        self.deadlines_total = self.deadlines_total.saturating_add(1);
        if deadline_met {
            self.deadlines_met = self.deadlines_met.saturating_add(1);
        }
    }

    pub fn record_oracle_unavailable(&mut self, abstained: bool) {
        self.abstention_checks = self.abstention_checks.saturating_add(1);
        if abstained {
            self.calibrated_abstentions = self.calibrated_abstentions.saturating_add(1);
        }
    }

    pub fn record_acceptance_health(
        &mut self,
        baseline_p95_ms: f32,
        candidate_p95_ms: f32,
        resource_budget_ok: bool,
        quality_budget_ok: bool,
        utility_parity: bool,
        parent_rollback_verified: bool,
    ) {
        self.baseline_p95_ms = Some(baseline_p95_ms);
        self.candidate_p95_ms = Some(candidate_p95_ms);
        self.resource_budget_ok = resource_budget_ok;
        self.quality_budget_ok = quality_budget_ok;
        self.utility_parity = utility_parity;
        self.parent_rollback_verified = parent_rollback_verified;
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.shadow_within_tolerance > self.shadow_eligible
            || self.canary_within_tolerance > self.canary_eligible
            || self.deadlines_met > self.deadlines_total
            || self.calibrated_abstentions > self.abstention_checks
            || self.ux_healthy_streak > self.ux_scored
            || self.ux_regressions > self.ux_scored
        {
            return Err("invalid-head-parity-counts");
        }
        for value in [self.baseline_p95_ms, self.candidate_p95_ms]
            .into_iter()
            .flatten()
        {
            if !value.is_finite() || value < 0.0 {
                return Err("invalid-head-parity-latency");
            }
        }
        Ok(())
    }

    pub fn shadow_gate_ready(&self) -> bool {
        self.validate().is_ok()
            && self.shadow_eligible >= MIN_ABSORPTION_CASES
            && self.shadow_within_tolerance == self.shadow_eligible
            && self.healthy_millis >= MIN_HEALTHY_MILLIS
            && self.protected_or_identity_violations == 0
            && self.unhandled_rollback_failures == 0
            && deadline_ratio_ok(self.deadlines_met, self.deadlines_total)
    }

    pub fn absorption_gate_ready(&self) -> bool {
        let (Some(baseline_p95_ms), Some(candidate_p95_ms)) =
            (self.baseline_p95_ms, self.candidate_p95_ms)
        else {
            return false;
        };
        self.shadow_gate_ready()
            && self.canary_eligible >= MIN_ABSORPTION_CASES
            && self.canary_within_tolerance == self.canary_eligible
            && self.abstention_checks > 0
            && self.calibrated_abstentions == self.abstention_checks
            && candidate_p95_ms < 75.0
            && candidate_p95_ms <= baseline_p95_ms * 1.10
            && self.resource_budget_ok
            && self.quality_budget_ok
            && self.utility_parity
            && self.parent_rollback_verified
            && !self.specialist_decision_required
            && self.ux_scored >= crate::engine::latency_monitor::LATENCY_MIN_SAMPLES
            && self.ux_healthy_streak >= crate::engine::latency_monitor::LATENCY_MIN_SAMPLES
    }

    pub fn retirement_gate_ready(&self) -> bool {
        self.absorption_gate_ready() && !self.specialist_hot_path_enabled
    }
}

pub fn next_absorption_state(
    current: AbsorptionState,
    evidence: &HeadParityEvidence,
) -> AbsorptionState {
    match current {
        AbsorptionState::Teacher => AbsorptionState::Teacher,
        AbsorptionState::Shadow if evidence.shadow_gate_ready() => AbsorptionState::Canary,
        AbsorptionState::Canary if evidence.absorption_gate_ready() => AbsorptionState::Absorbed,
        AbsorptionState::Absorbed if evidence.retirement_gate_ready() => AbsorptionState::Retired,
        state => state,
    }
}

fn deadline_ratio_ok(met: u64, total: u64) -> bool {
    total > 0 && met.saturating_mul(100) >= total.saturating_mul(99)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadStatus {
    pub name: &'static str,
    pub state: AbsorptionState,
    pub absorbed_teachers: &'static [ExpertId],
}

#[derive(Debug, Clone, Default)]
pub struct RepresentationHead;
#[derive(Debug, Clone, Default)]
pub struct DynamicsHead;
#[derive(Debug, Clone, Default)]
pub struct TemporalHead;
#[derive(Debug, Clone, Default)]
pub struct BeliefHead;
#[derive(Debug, Clone, Default)]
pub struct CausalHead;
#[derive(Debug, Clone, Default)]
pub struct ValueHead;
#[derive(Debug, Clone, Default)]
pub struct PlannerHead;
#[derive(Debug, Clone, Default)]
pub struct SurvivalHead;
#[derive(Debug, Clone, Default)]
pub struct MetaHead;
#[derive(Debug, Clone, Default)]
pub struct ActionHead;

/// The heads are one model generation. They have distinct typed regions so
/// training can be attributable, but no head has direct actuator authority.
#[derive(Debug, Clone, Default)]
pub struct UnifiedHeads {
    pub representation: RepresentationHead,
    pub dynamics: DynamicsHead,
    pub temporal: TemporalHead,
    pub belief: BeliefHead,
    pub causal: CausalHead,
    pub value: ValueHead,
    pub planner: PlannerHead,
    pub survival: SurvivalHead,
    pub meta: MetaHead,
    pub action: ActionHead,
}

impl UnifiedHeads {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn statuses(&self, states: &[AbsorptionState; UNIFIED_HEAD_COUNT]) -> Vec<HeadStatus> {
        UnifiedHead::ALL
            .into_iter()
            .map(|head| HeadStatus {
                name: head.name(),
                state: states[head.index()],
                absorbed_teachers: head.teachers(),
            })
            .collect()
    }

    pub fn plan(
        &self,
        state: &UnifiedState,
        factors: HeadFactors,
        nominations: Vec<ActionNomination>,
    ) -> UnifiedPlan {
        self.plan_with_authority(
            state,
            factors,
            nominations,
            BoundedProbability::try_new(0.5).expect("constant probability is bounded"),
        )
    }

    /// Fast, bounded decision path. Each concrete intent is treated as an
    /// independent action hypothesis rather than forcing mutually compatible
    /// actions into one artificial categorical distribution.
    pub fn plan_with_authority(
        &self,
        state: &UnifiedState,
        factors: HeadFactors,
        nominations: Vec<ActionNomination>,
        action_authority: BoundedProbability,
    ) -> UnifiedPlan {
        let count = nominations.len().min(MAX_ACTION_NOMINATIONS);
        self.plan_with_nomination_authorities(
            state,
            factors,
            nominations,
            &vec![action_authority; count],
        )
    }

    /// Same planner, with one authority weight per nomination.
    ///
    /// A missing entry fail-closes to zero. It does not borrow another
    /// family's authority and it does not change the apply floors.
    pub fn plan_with_nomination_authorities(
        &self,
        state: &UnifiedState,
        factors: HeadFactors,
        nominations: Vec<ActionNomination>,
        authorities: &[BoundedProbability],
    ) -> UnifiedPlan {
        let support = factors.support();
        if factors.has_decisive_veto() {
            let retained = nominations.len().min(MAX_ACTION_NOMINATIONS);
            let terminal_records = nominations
                .iter()
                .take(retained)
                .enumerate()
                .map(|(sequence, nomination)| PlanningTerminal {
                    proposal_id: ProposalId::new(state.identity, sequence as u32),
                    source: nomination.source,
                    reason: PlanningTerminalReason::DecisiveVeto,
                })
                .collect();
            let overflow_count = nominations.len().saturating_sub(retained);
            return UnifiedPlan {
                identity: state.identity,
                terminal_records,
                terminal_overflow: (overflow_count > 0).then_some(PlanningTerminalRange {
                    identity: state.identity,
                    first_sequence: retained as u32,
                    count: overflow_count.min(u32::MAX as usize) as u32,
                    reason: PlanningTerminalReason::DecisiveVeto,
                }),
                decisions: Vec::new(),
                recommendations: Vec::new(),
                abstentions: Vec::new(),
                support,
                rejections: vec![PlanRejection::DecisiveVeto],
                outcome: PlanOutcome::Abstained(PlanAbstentionReason::DecisiveVeto),
                stale_targets: 0,
                decisive_vetoed: nominations.len().min(u32::MAX as usize) as u32,
                nomination_capacity_dropped: 0,
                budget_withheld: 0,
                duplicates_dropped: 0,
                candidate_capacity_dropped: 0,
                abstentions_dropped: 0,
                floor_gap: ApplyFloorGap::default(),
            };
        }

        let mut rejections = Vec::new();
        let mut candidates = Vec::new();
        let mut abstentions = Vec::new();
        let mut stale_targets = 0_u32;
        let nomination_capacity_dropped = nominations
            .len()
            .saturating_sub(MAX_ACTION_NOMINATIONS)
            .min(u32::MAX as usize) as u32;
        let mut terminal_records =
            Vec::with_capacity(nominations.len().min(MAX_ACTION_NOMINATIONS));
        let overflow_count = nominations.len().saturating_sub(MAX_ACTION_NOMINATIONS);
        let terminal_overflow = (overflow_count > 0).then_some(PlanningTerminalRange {
            identity: state.identity,
            first_sequence: MAX_ACTION_NOMINATIONS as u32,
            count: overflow_count.min(u32::MAX as usize) as u32,
            reason: PlanningTerminalReason::InputCapacity,
        });
        let mut duplicates_dropped = 0_u32;
        let mut candidate_capacity_dropped = 0_u32;
        let mut abstentions_dropped = 0_u32;
        if nominations.len() > MAX_ACTION_NOMINATIONS {
            push_rejection(&mut rejections, PlanRejection::NominationCapacity);
        }
        for (index, nomination) in nominations
            .into_iter()
            .take(MAX_ACTION_NOMINATIONS)
            .enumerate()
        {
            let proposal_id = ProposalId::new(state.identity, index as u32);
            let action_authority = authorities.get(index).copied().unwrap_or_else(|| {
                BoundedProbability::try_new(0.0).expect("zero authority is bounded")
            });
            if !nomination.identity.is_current_for(state.identity) {
                push_rejection(&mut rejections, PlanRejection::StaleIdentity);
                stale_targets = stale_targets.saturating_add(1);
                terminal_records.push(PlanningTerminal {
                    proposal_id,
                    source: nomination.source,
                    reason: PlanningTerminalReason::StaleIdentity,
                });
                continue;
            }
            let semantic = semantic_sort_key(&nomination.intent.semantic_key());
            let uncertainty = nomination
                .uncertainty
                .get()
                .max(relevant_uncertainty(&nomination.intent, state));
            let (mut probability, confidence) =
                estimate_decision(&nomination, uncertainty, action_authority);
            let (expected_cost, expected_risk) = action_cost_and_risk(&nomination.intent);
            let prudence_kappa = 1.5 - action_authority.get();
            let systemic_capped = if matches!(
                route_decision(&nomination.intent, probability, confidence),
                Some(DecisionRoute::Apply)
            ) {
                systemic_should_demote(&nomination.intent, state)
            } else {
                false
            };
            if systemic_capped {
                let (apply_probability_floor, _) = apply_floors(&nomination.intent);
                probability = probability.min(
                    (apply_probability_floor - SYSTEMIC_APPLY_MARGIN)
                        .max(RECOMMEND_PROBABILITY_FLOOR),
                );
            }
            let conservative_lcb = conservative_utility_lcb(
                probability,
                confidence,
                uncertainty,
                prudence_kappa,
                expected_cost,
                expected_risk,
            );
            if uncertainty >= ABSTAIN_UNCERTAINTY {
                push_rejection(&mut rejections, PlanRejection::UncertainContext);
                if !push_abstention(
                    &mut abstentions,
                    proposal_id,
                    &nomination,
                    probability,
                    confidence,
                    uncertainty,
                    PlanAbstentionReason::UncertainContext,
                ) {
                    abstentions_dropped = abstentions_dropped.saturating_add(1);
                    terminal_records.push(PlanningTerminal {
                        proposal_id,
                        source: nomination.source,
                        reason: PlanningTerminalReason::AbstentionCapacity,
                    });
                }
                continue;
            }

            let route = route_decision(&nomination.intent, probability, confidence);
            let Some(mut route) = route else {
                let reason = abstention_reason_below_recommend(&nomination);
                push_rejection(&mut rejections, rejection_for_abstention(reason));
                if !push_abstention(
                    &mut abstentions,
                    proposal_id,
                    &nomination,
                    probability,
                    confidence,
                    uncertainty,
                    reason,
                ) {
                    abstentions_dropped = abstentions_dropped.saturating_add(1);
                    terminal_records.push(PlanningTerminal {
                        proposal_id,
                        source: nomination.source,
                        reason: PlanningTerminalReason::AbstentionCapacity,
                    });
                }
                continue;
            };
            // Selection must know whether an Apply can cross the current
            // materialization seam. Otherwise a high-confidence unsupported
            // intent can win the bounded action slot every cycle and disappear
            // later in `materialize_unified`, starving executable work while
            // looking like a mysterious selected->materialized loss.
            //
            // Withhold authority conservatively: unsupported intents remain
            // recommendations/observations, never Applied and never rewarded.
            let mut lcb_capped = false;
            let withhold = if route == DecisionRoute::Apply
                && !matches!(nomination.intent, UnifiedIntent::ProcessUnfreeze(_))
                && (!conservative_lcb.is_finite() || conservative_lcb <= 0.0)
            {
                route = DecisionRoute::Recommend;
                lcb_capped = true;
                push_rejection(&mut rejections, PlanRejection::UncertainContext);
                Some(WithholdReason::BelowApplyFloor)
            } else if route == DecisionRoute::Apply
                && !intent_has_live_actuator_bridge(nomination.source, &nomination.intent)
            {
                route = DecisionRoute::Recommend;
                push_rejection(&mut rejections, PlanRejection::UnsupportedActuator);
                Some(withhold_for_missing_bridge(&nomination.intent))
            } else if route == DecisionRoute::Recommend {
                Some(WithholdReason::BelowApplyFloor)
            } else {
                None
            };
            let floor_binding = (withhold == Some(WithholdReason::BelowApplyFloor)).then(|| {
                if lcb_capped {
                    FloorBinding::UncertaintyCap
                } else {
                    floor_binding(
                        &nomination,
                        probability,
                        confidence,
                        uncertainty,
                        action_authority.get(),
                        systemic_capped,
                    )
                }
            });

            let dropped = insert_ranked_candidate(
                &mut candidates,
                PlannedCandidate {
                    sort_key: semantic,
                    score: decision_quality(probability, confidence, uncertainty),
                    probability,
                    confidence,
                    uncertainty,
                    conservative_utility_lcb: conservative_lcb,
                    prudence_kappa,
                    expected_cost,
                    expected_risk,
                    route,
                    withhold,
                    floor_binding,
                    proposal_id,
                    nomination,
                },
                &mut rejections,
            );
            match dropped {
                RankedInsert::Duplicate(dropped_id, source) => {
                    duplicates_dropped = duplicates_dropped.saturating_add(1);
                    terminal_records.push(PlanningTerminal {
                        proposal_id: dropped_id,
                        source,
                        reason: PlanningTerminalReason::DuplicateIntent,
                    });
                }
                RankedInsert::Capacity(dropped_id, source) => {
                    candidate_capacity_dropped = candidate_capacity_dropped.saturating_add(1);
                    terminal_records.push(PlanningTerminal {
                        proposal_id: dropped_id,
                        source,
                        reason: PlanningTerminalReason::CandidateCapacity,
                    });
                }
                RankedInsert::Kept => {}
            }
        }

        let mut disruptive = Vec::new();
        let mut soft = Vec::new();
        let mut recommendations = Vec::new();
        let mut budget_dropped = false;
        let mut budget_withheld = 0_u32;
        let mut floor_gap = ApplyFloorGap::default();
        let mut recommendation_dropped = Vec::new();
        for candidate in candidates {
            let mut decision = candidate.into_decision(&support);
            match decision.route {
                DecisionRoute::Apply if is_disruptive(&decision.intent) => {
                    if disruptive.len() < MAX_DISRUPTIVE_ACTIONS_PER_CYCLE {
                        disruptive.push(decision);
                    } else {
                        budget_dropped = true;
                        demote_for_action_budget(&mut decision);
                        retain_recommendation(
                            &mut recommendations,
                            decision,
                            &mut budget_withheld,
                            &mut recommendation_dropped,
                        );
                    }
                }
                DecisionRoute::Apply => {
                    if soft.len() < MAX_SOFT_ACTIONS_PER_CYCLE {
                        soft.push(decision);
                    } else {
                        budget_dropped = true;
                        demote_for_action_budget(&mut decision);
                        retain_recommendation(
                            &mut recommendations,
                            decision,
                            &mut budget_withheld,
                            &mut recommendation_dropped,
                        );
                    }
                }
                DecisionRoute::Recommend => {
                    observe_floor_gap(&mut floor_gap, &decision);
                    if !retain_recommendation(
                        &mut recommendations,
                        decision,
                        &mut budget_withheld,
                        &mut recommendation_dropped,
                    ) {
                        budget_dropped = true;
                    }
                }
            }
        }
        let decisions = if disruptive.is_empty() {
            soft
        } else {
            for mut decision in soft {
                budget_dropped = true;
                demote_for_action_budget(&mut decision);
                retain_recommendation(
                    &mut recommendations,
                    decision,
                    &mut budget_withheld,
                    &mut recommendation_dropped,
                );
            }
            disruptive
        };
        for decision in decisions.iter().chain(&recommendations) {
            terminal_records.push(PlanningTerminal {
                proposal_id: decision.proposal_id,
                source: decision.source,
                reason: match (decision.route, decision.withhold) {
                    (DecisionRoute::Apply, _) => PlanningTerminalReason::Apply,
                    (_, Some(WithholdReason::NoBridge)) => {
                        PlanningTerminalReason::RecommendationNoBridge
                    }
                    (_, Some(WithholdReason::UnsupportedFamily)) => {
                        PlanningTerminalReason::RecommendationUnsupportedFamily
                    }
                    (_, Some(WithholdReason::ActionBudget)) => PlanningTerminalReason::ActionBudget,
                    (_, Some(WithholdReason::BelowApplyFloor)) => {
                        PlanningTerminalReason::from_floor_binding(decision.floor_binding)
                    }
                    _ => PlanningTerminalReason::RecommendationBelowFloor,
                },
            });
        }
        for abstention in &abstentions {
            terminal_records.push(PlanningTerminal {
                proposal_id: abstention.proposal_id,
                source: abstention.source,
                reason: match abstention.reason {
                    PlanAbstentionReason::UncertainContext => {
                        PlanningTerminalReason::AbstainedUncertain
                    }
                    PlanAbstentionReason::LowProbability => {
                        PlanningTerminalReason::AbstainedLowProbability
                    }
                    PlanAbstentionReason::LowConfidence => {
                        PlanningTerminalReason::AbstainedLowConfidence
                    }
                    _ => PlanningTerminalReason::AbstainedUncertain,
                },
            });
        }
        for decision in recommendation_dropped {
            terminal_records.push(PlanningTerminal {
                proposal_id: decision.proposal_id,
                source: decision.source,
                reason: match decision.withhold {
                    Some(WithholdReason::ActionBudget) => PlanningTerminalReason::ActionBudget,
                    Some(WithholdReason::NoBridge) => {
                        PlanningTerminalReason::RecommendationNoBridge
                    }
                    Some(WithholdReason::UnsupportedFamily) => {
                        PlanningTerminalReason::RecommendationUnsupportedFamily
                    }
                    Some(WithholdReason::BelowApplyFloor) => {
                        PlanningTerminalReason::from_floor_binding(decision.floor_binding)
                    }
                    None => PlanningTerminalReason::RecommendationCapacity,
                },
            });
        }
        terminal_records.sort_by_key(|terminal| terminal.proposal_id.sequence);
        if budget_withheld > 0 {
            budget_dropped = true;
        }
        if budget_dropped {
            push_rejection(&mut rejections, PlanRejection::ActionBudget);
        }

        let outcome = if !decisions.is_empty() || !recommendations.is_empty() {
            PlanOutcome::Decided
        } else if let Some(abstention) = abstentions.first() {
            PlanOutcome::Abstained(abstention.reason)
        } else {
            PlanOutcome::Abstained(PlanAbstentionReason::NoCandidate)
        };

        UnifiedPlan {
            identity: state.identity,
            terminal_records,
            terminal_overflow,
            decisions,
            recommendations,
            abstentions,
            support,
            rejections,
            outcome,
            stale_targets,
            decisive_vetoed: 0,
            nomination_capacity_dropped,
            budget_withheld,
            duplicates_dropped,
            candidate_capacity_dropped,
            abstentions_dropped,
            floor_gap,
        }
    }
}

struct PlannedCandidate {
    proposal_id: ProposalId,
    sort_key: String,
    score: f32,
    probability: f32,
    confidence: f32,
    uncertainty: f32,
    conservative_utility_lcb: f32,
    prudence_kappa: f32,
    expected_cost: f32,
    expected_risk: f32,
    route: DecisionRoute,
    withhold: Option<WithholdReason>,
    floor_binding: Option<FloorBinding>,
    nomination: ActionNomination,
}

impl PlannedCandidate {
    fn into_decision(self, support: &BoundedSupportSet) -> UnifiedDecision {
        let mut decision_support = BoundedSupportSet::new();
        let _ = decision_support.insert(self.nomination.origin);
        for origin in support.origins() {
            let _ = decision_support.insert(*origin);
        }
        UnifiedDecision {
            proposal_id: self.proposal_id,
            intent: self.nomination.intent,
            source: self.nomination.source,
            expected: self.nomination.expected,
            support: decision_support,
            probability: bounded_probability(self.probability),
            producer_probability: self.nomination.producer_probability,
            confidence: bounded_probability(self.confidence),
            producer_confidence: self.nomination.producer_confidence,
            uncertainty: bounded_probability(self.uncertainty),
            conservative_utility_lcb: self.conservative_utility_lcb,
            prudence_kappa: self.prudence_kappa,
            expected_cost: self.expected_cost,
            expected_risk: self.expected_risk,
            route: self.route,
            withhold: self.withhold,
            floor_binding: self.floor_binding,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionRoute {
    Apply,
    Recommend,
}

/// Where the cognitive funnel stopped. A side lane cannot rename this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CognitiveFunnelStop {
    Idle,
    BelowApplyFloor,
    Materialized,
}

/// Continuity protection and a survival simulation are visible, and neither
/// one is the reason a recommendation missed the apply floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionFunnelStops {
    pub cognitive: CognitiveFunnelStop,
    pub continuity_side_lane: bool,
    pub survival_simulation: bool,
}

pub fn session_funnel_stops(
    below_apply_floor: u64,
    applies: u64,
    materialized: u64,
    continuity_protected: bool,
    survival_incident: bool,
) -> SessionFunnelStops {
    let cognitive = if applies > 0 || materialized > 0 {
        CognitiveFunnelStop::Materialized
    } else if below_apply_floor > 0 {
        CognitiveFunnelStop::BelowApplyFloor
    } else {
        CognitiveFunnelStop::Idle
    };
    SessionFunnelStops {
        cognitive,
        continuity_side_lane: continuity_protected,
        survival_simulation: survival_incident,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanAbstentionReason {
    NoCandidate,
    DecisiveVeto,
    UncertainContext,
    LowProbability,
    LowConfidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanOutcome {
    Decided,
    Abstained(PlanAbstentionReason),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanRejection {
    StaleIdentity,
    DuplicateIntent,
    DecisiveVeto,
    UncertainContext,
    LowProbability,
    LowConfidence,
    NominationCapacity,
    CandidateCapacity,
    ActionBudget,
    UnsupportedActuator,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionCertificate<'a> {
    pub proposal_id: ProposalId,
    pub source: crate::engine::cognitive_contract::NominationSource,
    pub expected_benefit: f32,
    pub expected_cost: f32,
    pub expected_risk: f32,
    pub uncertainty: f32,
    pub prudence_kappa: f32,
    pub conservative_utility_lcb: f32,
    pub route: DecisionRoute,
    pub withhold: Option<WithholdReason>,
    pub support: &'a BoundedSupportSet,
}

impl DecisionCertificate<'_> {
    /// A planning score is not authority. Recheck policy and exact proposal
    /// scope before either actuator bridge can be formed.
    pub(crate) fn permits_projection(
        &self,
        decision: &UnifiedDecision,
        plan_identity: crate::engine::cognitive_contract::CognitiveIdentity,
    ) -> bool {
        if self.proposal_id.identity != plan_identity
            || self.route != DecisionRoute::Apply
            || self.withhold.is_some()
            || decision.floor_binding.is_some()
            || !(0.5..=1.5).contains(&self.prudence_kappa)
            || self.uncertainty >= ABSTAIN_UNCERTAINTY
            || route_decision(
                &decision.intent,
                decision.probability.get(),
                decision.confidence.get(),
            ) != Some(DecisionRoute::Apply)
        {
            return false;
        }
        let (cost, risk) = action_cost_and_risk(&decision.intent);
        let benefit = decision.probability.get() * decision.confidence.get();
        let expected_lcb = ((benefit - cost) - risk) - self.prudence_kappa * self.uncertainty;
        self.proposal_id == decision.proposal_id
            && self.source == decision.source
            && self.support == &decision.support
            && self.uncertainty.to_bits() == decision.uncertainty.get().to_bits()
            && self.prudence_kappa.to_bits() == decision.prudence_kappa.to_bits()
            && self.expected_benefit.to_bits() == benefit.to_bits()
            && self.expected_cost.to_bits() == cost.to_bits()
            && self.expected_risk.to_bits() == risk.to_bits()
            && expected_lcb.is_finite()
            && self.conservative_utility_lcb.to_bits() == expected_lcb.to_bits()
            && self.conservative_utility_lcb.to_bits()
                == decision.conservative_utility_lcb.to_bits()
            && (matches!(decision.intent, UnifiedIntent::ProcessUnfreeze(_))
                || (self.conservative_utility_lcb > 0.0 && expected_lcb > 0.0))
    }

    /// Canonical little-endian byte encoding of every certificate field.
    /// Uses raw IEEE-754 bit patterns so even a 1-bit float change alters the digest.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(160);
        out.extend_from_slice(b"apollo-decision-cert-v1\0");
        let w = self.proposal_id.identity.world;
        for v in [
            w.daemon_epoch,
            w.revision,
            w.capability_revision,
            w.thermal_revision,
            w.process_revision,
            w.session_revision,
            w.workload_id,
            self.proposal_id.identity.generation.0,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.push(u8::from(w.kill_switch));
        out.push(u8::from(w.sleeping));
        out.extend_from_slice(&self.proposal_id.sequence.to_le_bytes());
        let source_bytes = format!("{:?}", self.source);
        out.extend_from_slice(&(source_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(source_bytes.as_bytes());
        for f in [
            self.expected_benefit,
            self.expected_cost,
            self.expected_risk,
            self.uncertainty,
            self.prudence_kappa,
            self.conservative_utility_lcb,
        ] {
            out.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        out.push(match self.route {
            DecisionRoute::Apply => 1,
            DecisionRoute::Recommend => 2,
        });
        let withhold_tag = match self.withhold {
            None => 0,
            Some(WithholdReason::BelowApplyFloor) => 1,
            Some(WithholdReason::NoBridge) => 2,
            Some(WithholdReason::UnsupportedFamily) => 3,
            Some(WithholdReason::ActionBudget) => 4,
        };
        out.push(withhold_tag);
        let mut origins: Vec<String> = self
            .support
            .origins()
            .iter()
            .map(|o| {
                format!(
                    "{}:{:?}:{:?}:{}",
                    o.episode, o.signal_family, o.producer, o.correlation_group
                )
            })
            .collect();
        origins.sort_unstable();
        out.extend_from_slice(&(origins.len() as u32).to_le_bytes());
        for o in origins {
            out.extend_from_slice(&(o.len() as u32).to_le_bytes());
            out.extend_from_slice(o.as_bytes());
        }
        out
    }

    /// Exact SHA-256 digest of this certificate's canonical bytes.
    pub fn digest(&self) -> [u8; 32] {
        sha256(&self.canonical_bytes())
    }

    /// Append this certificate onto an ordered saga/event chain.
    pub fn chain_after(&self, prev: Option<&ChainLink>) -> ChainLink {
        let (seq, prev_digest) = match prev {
            Some(link) => (link.seq.saturating_add(1), link.digest),
            None => (0, GENESIS_DIGEST),
        };
        ChainLink::compute(seq, prev_digest, &self.canonical_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedDecision {
    pub proposal_id: ProposalId,
    pub intent: UnifiedIntent,
    pub source: crate::engine::cognitive_contract::NominationSource,
    pub expected: crate::engine::cognitive_contract::ExpectedOutcome,
    pub support: BoundedSupportSet,
    pub probability: BoundedProbability,
    pub producer_probability: BoundedProbability,
    pub confidence: BoundedProbability,
    pub producer_confidence: BoundedProbability,
    pub uncertainty: BoundedProbability,
    pub conservative_utility_lcb: f32,
    pub prudence_kappa: f32,
    pub expected_cost: f32,
    pub expected_risk: f32,
    pub route: DecisionRoute,
    /// Why this decision stopped before materialization. Apply decisions have
    /// none: they still have to cross rollout, materialization, and execution.
    pub withhold: Option<WithholdReason>,
    /// Which score component kept a below-floor recommendation from Apply.
    /// Absent unless `withhold` is `BelowApplyFloor`.
    pub floor_binding: Option<FloorBinding>,
}

impl UnifiedDecision {
    /// Compact mathematical certificate for audit, causal attribution, and
    /// downstream verification (`U_c = B - C - R - kappa * sigma`).
    pub fn certificate(&self) -> DecisionCertificate<'_> {
        DecisionCertificate {
            proposal_id: self.proposal_id,
            source: self.source,
            expected_benefit: self.probability.get() * self.confidence.get(),
            expected_cost: self.expected_cost,
            expected_risk: self.expected_risk,
            uncertainty: self.uncertainty.get(),
            prudence_kappa: self.prudence_kappa,
            conservative_utility_lcb: self.conservative_utility_lcb,
            route: self.route,
            withhold: self.withhold,
            support: &self.support,
        }
    }
}

/// The component that left a bridged nomination under the apply floor.
///
/// These are mutually exclusive and ordered by cause: a producer that never
/// cleared the floor is not blamed on a later cap, and a calibration ceiling
/// is not blamed on authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FloorBinding {
    /// The producer's own probability or confidence is already under the floor.
    ProducerBelowFloor,
    /// Current-state freshness raised uncertainty above the nomination's own.
    UncertaintyCap,
    /// Generation/learning authority pulled the estimate under the floor.
    AuthorityCap,
    /// RLCD or predictable-block memory lowered the nomination before routing.
    CalibrationCap,
    /// Whole-system context showed no matching demand or excessive Apollo cost.
    SystemicContextCap,
}

/// Signed distance of emitted below-floor recommendations to their apply floor.
///
/// `distance = min((p - p_floor) / p_floor, (c - c_floor) / c_floor)`.
/// The buckets are the distribution requested for the floor diagnosis.
/// Floors themselves are not stored here and are not changed by recording.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyFloorGap {
    pub producer: u64,
    pub uncertainty: u64,
    pub authority: u64,
    pub calibration: u64,
    pub systemic: u64,
    pub distance_lt_neg_50: u64,
    pub distance_neg_50_to_neg_20: u64,
    pub distance_neg_20_to_neg_10: u64,
    pub distance_neg_10_to_zero: u64,
    pub distance_zero_to_pos_10: u64,
    pub distance_pos_10_to_pos_20: u64,
    pub distance_gt_pos_20: u64,
    pub family_boost: u64,
    pub family_throttle: u64,
    pub family_freeze: u64,
    pub family_qos: u64,
    pub family_prewarm: u64,
    pub family_other: u64,
    /// Observed probability bins for below-floor recommendations.
    /// `[0.70, 0.75)` is the legacy bronze prior `1 - 0.30`.
    pub score_50: u64,
    pub score_55: u64,
    pub score_60: u64,
    pub score_65: u64,
    pub score_70: u64,
    pub score_75: u64,
    pub score_80: u64,
}

impl ApplyFloorGap {
    pub fn observe(
        &mut self,
        binding: FloorBinding,
        gap: f32,
        intent: &UnifiedIntent,
        probability: f32,
    ) {
        let binding_slot = match binding {
            FloorBinding::ProducerBelowFloor => &mut self.producer,
            FloorBinding::UncertaintyCap => &mut self.uncertainty,
            FloorBinding::AuthorityCap => &mut self.authority,
            FloorBinding::CalibrationCap => &mut self.calibration,
            FloorBinding::SystemicContextCap => &mut self.systemic,
        };
        *binding_slot = binding_slot.saturating_add(1);
        let distance_slot = if gap < -0.50 {
            &mut self.distance_lt_neg_50
        } else if gap < -0.20 {
            &mut self.distance_neg_50_to_neg_20
        } else if gap < -0.10 {
            &mut self.distance_neg_20_to_neg_10
        } else if gap < 0.0 {
            &mut self.distance_neg_10_to_zero
        } else if gap < 0.10 {
            &mut self.distance_zero_to_pos_10
        } else if gap < 0.20 {
            &mut self.distance_pos_10_to_pos_20
        } else {
            &mut self.distance_gt_pos_20
        };
        *distance_slot = distance_slot.saturating_add(1);
        let family_slot = match intent {
            UnifiedIntent::ProcessBoost(_) => &mut self.family_boost,
            UnifiedIntent::ProcessThrottle(_) => &mut self.family_throttle,
            UnifiedIntent::ProcessFreeze(_) => &mut self.family_freeze,
            UnifiedIntent::ThreadQos(_) => &mut self.family_qos,
            UnifiedIntent::Prewarm(_) => &mut self.family_prewarm,
            _ => &mut self.family_other,
        };
        *family_slot = family_slot.saturating_add(1);
        let score_slot = if probability < 0.55 {
            &mut self.score_50
        } else if probability < 0.60 {
            &mut self.score_55
        } else if probability < 0.65 {
            &mut self.score_60
        } else if probability < 0.70 {
            &mut self.score_65
        } else if probability < 0.75 {
            &mut self.score_70
        } else if probability < 0.80 {
            &mut self.score_75
        } else {
            &mut self.score_80
        };
        *score_slot = score_slot.saturating_add(1);
    }

    pub fn saturating_add(&mut self, other: &Self) {
        self.producer = self.producer.saturating_add(other.producer);
        self.uncertainty = self.uncertainty.saturating_add(other.uncertainty);
        self.authority = self.authority.saturating_add(other.authority);
        self.calibration = self.calibration.saturating_add(other.calibration);
        self.systemic = self.systemic.saturating_add(other.systemic);
        self.distance_lt_neg_50 = self
            .distance_lt_neg_50
            .saturating_add(other.distance_lt_neg_50);
        self.distance_neg_50_to_neg_20 = self
            .distance_neg_50_to_neg_20
            .saturating_add(other.distance_neg_50_to_neg_20);
        self.distance_neg_20_to_neg_10 = self
            .distance_neg_20_to_neg_10
            .saturating_add(other.distance_neg_20_to_neg_10);
        self.distance_neg_10_to_zero = self
            .distance_neg_10_to_zero
            .saturating_add(other.distance_neg_10_to_zero);
        self.distance_zero_to_pos_10 = self
            .distance_zero_to_pos_10
            .saturating_add(other.distance_zero_to_pos_10);
        self.distance_pos_10_to_pos_20 = self
            .distance_pos_10_to_pos_20
            .saturating_add(other.distance_pos_10_to_pos_20);
        self.distance_gt_pos_20 = self
            .distance_gt_pos_20
            .saturating_add(other.distance_gt_pos_20);
        self.family_boost = self.family_boost.saturating_add(other.family_boost);
        self.family_throttle = self.family_throttle.saturating_add(other.family_throttle);
        self.family_freeze = self.family_freeze.saturating_add(other.family_freeze);
        self.family_qos = self.family_qos.saturating_add(other.family_qos);
        self.family_prewarm = self.family_prewarm.saturating_add(other.family_prewarm);
        self.family_other = self.family_other.saturating_add(other.family_other);
        self.score_50 = self.score_50.saturating_add(other.score_50);
        self.score_55 = self.score_55.saturating_add(other.score_55);
        self.score_60 = self.score_60.saturating_add(other.score_60);
        self.score_65 = self.score_65.saturating_add(other.score_65);
        self.score_70 = self.score_70.saturating_add(other.score_70);
        self.score_75 = self.score_75.saturating_add(other.score_75);
        self.score_80 = self.score_80.saturating_add(other.score_80);
    }

    pub fn binding_total(&self) -> u64 {
        self.producer
            .saturating_add(self.uncertainty)
            .saturating_add(self.authority)
            .saturating_add(self.calibration)
            .saturating_add(self.systemic)
    }

    pub fn distance_total(&self) -> u64 {
        self.distance_lt_neg_50
            .saturating_add(self.distance_neg_50_to_neg_20)
            .saturating_add(self.distance_neg_20_to_neg_10)
            .saturating_add(self.distance_neg_10_to_zero)
            .saturating_add(self.distance_zero_to_pos_10)
            .saturating_add(self.distance_pos_10_to_pos_20)
            .saturating_add(self.distance_gt_pos_20)
    }

    pub fn family_total(&self) -> u64 {
        self.family_boost
            .saturating_add(self.family_throttle)
            .saturating_add(self.family_freeze)
            .saturating_add(self.family_qos)
            .saturating_add(self.family_prewarm)
            .saturating_add(self.family_other)
    }
}

/// Terminal reason for a nomination that was seen and did not become Apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WithholdReason {
    BelowApplyFloor,
    NoBridge,
    UnsupportedFamily,
    /// Cleared the apply floor, then lost the per-cycle action slot. It is not
    /// an Apply and it is not a below-floor recommendation.
    ActionBudget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedAbstention {
    pub proposal_id: ProposalId,
    pub intent: UnifiedIntent,
    pub source: crate::engine::cognitive_contract::NominationSource,
    pub probability: BoundedProbability,
    pub confidence: BoundedProbability,
    pub uncertainty: BoundedProbability,
    pub reason: PlanAbstentionReason,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedPlan {
    pub identity: crate::engine::cognitive_contract::CognitiveIdentity,
    /// Bounded one-record-per-planned-candidate terminal history.
    pub terminal_records: Vec<PlanningTerminal>,
    /// Compact terminal for input beyond the planner bound. The range remains
    /// derivable as ProposalIds without allocating proportional to bad input.
    pub terminal_overflow: Option<PlanningTerminalRange>,
    pub decisions: Vec<UnifiedDecision>,
    pub recommendations: Vec<UnifiedDecision>,
    pub abstentions: Vec<UnifiedAbstention>,
    pub support: BoundedSupportSet,
    pub rejections: Vec<PlanRejection>,
    pub outcome: PlanOutcome,
    pub stale_targets: u32,
    /// Nominations terminated by a decisive teacher veto before ranking.
    pub decisive_vetoed: u32,
    /// Nominations rejected before evaluation because the ingress bound was
    /// exceeded. The aggregate rejection enum alone does not preserve count.
    pub nomination_capacity_dropped: u32,
    pub budget_withheld: u32,
    pub duplicates_dropped: u32,
    pub candidate_capacity_dropped: u32,
    pub abstentions_dropped: u32,
    /// Binding cause and distance buckets for recommendations emitted because
    /// they sit under the apply floor. One observation per emitted recommendation.
    pub floor_gap: ApplyFloorGap,
}

impl UnifiedPlan {
    /// Every nomination that entered planning has exactly one terminal slot.
    pub fn terminals_account_for(&self, nominations_considered: usize) -> bool {
        let accounted = self.terminal_records.len().saturating_add(
            self.terminal_overflow
                .as_ref()
                .map_or(0, |range| range.count as usize),
        );
        accounted == nominations_considered
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanningTerminalReason {
    Apply,
    RecommendationBelowFloor,
    RecommendationNoBridge,
    RecommendationUnsupportedFamily,
    RecommendationCapacity,
    ActionBudget,
    AbstainedUncertain,
    AbstainedLowProbability,
    AbstainedLowConfidence,
    StaleIdentity,
    DecisiveVeto,
    DuplicateIntent,
    CandidateCapacity,
    AbstentionCapacity,
    InputCapacity,
    /// The producer's own score was already under the apply floor.
    RecommendationProducerFloor,
    /// Freshness raised uncertainty over the nomination's own uncertainty.
    RecommendationUncertaintyFloor,
    /// Authority pulled a cleared producer score under the apply floor.
    RecommendationAuthorityFloor,
    /// Calibration pulled a cleared producer score under the apply floor.
    RecommendationCalibrationFloor,
    /// Whole-system context demoted an otherwise apply-eligible nomination.
    RecommendationSystemicFloor,
}

impl PlanningTerminalReason {
    /// Every named floor binding, plus a below-floor recommendation whose
    /// binding was not recorded. These are one population: the WhyR floor total.
    pub const fn is_apply_floor(self) -> bool {
        matches!(
            self,
            Self::RecommendationBelowFloor
                | Self::RecommendationProducerFloor
                | Self::RecommendationUncertaintyFloor
                | Self::RecommendationAuthorityFloor
                | Self::RecommendationCalibrationFloor
                | Self::RecommendationSystemicFloor
        )
    }

    pub const fn from_floor_binding(binding: Option<FloorBinding>) -> Self {
        match binding {
            Some(FloorBinding::ProducerBelowFloor) => Self::RecommendationProducerFloor,
            Some(FloorBinding::UncertaintyCap) => Self::RecommendationUncertaintyFloor,
            Some(FloorBinding::AuthorityCap) => Self::RecommendationAuthorityFloor,
            Some(FloorBinding::CalibrationCap) => Self::RecommendationCalibrationFloor,
            Some(FloorBinding::SystemicContextCap) => Self::RecommendationSystemicFloor,
            None => Self::RecommendationBelowFloor,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanningTerminal {
    pub proposal_id: ProposalId,
    pub source: NominationSource,
    pub reason: PlanningTerminalReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanningTerminalRange {
    pub identity: crate::engine::cognitive_contract::CognitiveIdentity,
    pub first_sequence: u32,
    pub count: u32,
    pub reason: PlanningTerminalReason,
}

fn observe_floor_gap(floor_gap: &mut ApplyFloorGap, decision: &UnifiedDecision) {
    if decision.withhold != Some(WithholdReason::BelowApplyFloor) {
        return;
    }
    let Some(binding) = decision.floor_binding else {
        return;
    };
    floor_gap.observe(
        binding,
        relative_floor_gap(
            decision.probability.get(),
            decision.confidence.get(),
            &decision.intent,
        ),
        &decision.intent,
        decision.probability.get(),
    );
}

fn demote_for_action_budget(decision: &mut UnifiedDecision) {
    decision.route = DecisionRoute::Recommend;
    decision.withhold = Some(WithholdReason::ActionBudget);
    decision.floor_binding = None;
}

/// Keeps a terminal recommendation inside the cycle cap.
///
/// A nomination that already cleared the apply floor is preferred over one
/// that was only below the floor, because the floor miss is already in
/// `floor_gap`. Returns whether the decision itself was stored.
fn retain_recommendation(
    recommendations: &mut Vec<UnifiedDecision>,
    decision: UnifiedDecision,
    budget_withheld: &mut u32,
    dropped: &mut Vec<UnifiedDecision>,
) -> bool {
    if recommendations.len() < MAX_RECOMMENDATIONS_PER_CYCLE {
        recommendations.push(decision);
        return true;
    }
    if decision.withhold == Some(WithholdReason::ActionBudget) {
        if let Some(index) = recommendations
            .iter()
            .position(|kept| kept.withhold == Some(WithholdReason::BelowApplyFloor))
        {
            dropped.push(recommendations.remove(index));
            *budget_withheld = budget_withheld.saturating_add(1);
            recommendations.push(decision);
            return true;
        }
    }
    *budget_withheld = budget_withheld.saturating_add(1);
    dropped.push(decision);
    false
}

fn estimate_decision(
    nomination: &ActionNomination,
    uncertainty: f32,
    action_authority: BoundedProbability,
) -> (f32, f32) {
    let confidence = nomination
        .confidence
        .get()
        .min((1.0 - uncertainty).clamp(0.0, 1.0));
    // Authority adjusts how much observed uncertainty should count against the
    // expected benefit. It may reduce a producer's calibrated probability, but
    // it cannot manufacture more certainty than the nomination supplied.
    let authority = action_authority.get();
    let authority_adjusted = (1.0 - uncertainty * (1.5 - authority)).clamp(0.0, 1.0);
    let probability = nomination.probability.get().min(authority_adjusted);
    (probability, confidence)
}

fn decision_quality(probability: f32, confidence: f32, uncertainty: f32) -> f32 {
    probability * confidence * (1.0 - uncertainty).clamp(0.0, 1.0)
}

pub(crate) fn action_cost_and_risk(intent: &UnifiedIntent) -> (f32, f32) {
    if matches!(intent, UnifiedIntent::ProcessUnfreeze(_)) {
        (0.0, 0.0)
    } else if is_disruptive(intent) {
        (0.10, 0.10)
    } else {
        (0.02, 0.02)
    }
}

/// Conservative lower confidence bound on net utility:
/// `U_c = B - C - R - kappa * sigma`, where `B = probability * confidence`.
pub(crate) fn conservative_utility_lcb(
    probability: f32,
    confidence: f32,
    uncertainty: f32,
    prudence_kappa: f32,
    expected_cost: f32,
    expected_risk: f32,
) -> f32 {
    if ![
        probability,
        confidence,
        uncertainty,
        prudence_kappa,
        expected_cost,
        expected_risk,
    ]
    .iter()
    .all(|v| v.is_finite())
    {
        return f32::NEG_INFINITY;
    }
    let benefit = probability * confidence;
    benefit - expected_cost - expected_risk - prudence_kappa * uncertainty
}

pub(crate) fn apply_floor_probability(intent: &UnifiedIntent) -> f32 {
    apply_floors(intent).0
}

fn apply_floors(intent: &UnifiedIntent) -> (f32, f32) {
    if is_disruptive(intent) {
        (
            DISRUPTIVE_APPLY_PROBABILITY_FLOOR,
            DISRUPTIVE_APPLY_CONFIDENCE_FLOOR,
        )
    } else {
        (SOFT_APPLY_PROBABILITY_FLOOR, SOFT_APPLY_CONFIDENCE_FLOOR)
    }
}

fn relative_floor_gap(probability: f32, confidence: f32, intent: &UnifiedIntent) -> f32 {
    let (probability_floor, confidence_floor) = apply_floors(intent);
    let probability_gap = (probability - probability_floor) / probability_floor;
    let confidence_gap = (confidence - confidence_floor) / confidence_floor;
    probability_gap.min(confidence_gap)
}

fn floor_binding(
    nomination: &ActionNomination,
    probability: f32,
    confidence: f32,
    uncertainty: f32,
    _authority: f32,
    systemic_capped: bool,
) -> FloorBinding {
    let (probability_floor, confidence_floor) = apply_floors(&nomination.intent);
    let producer_probability = nomination.producer_probability.get();
    let producer_confidence = nomination.producer_confidence.get();
    if producer_probability < probability_floor || producer_confidence < confidence_floor {
        return FloorBinding::ProducerBelowFloor;
    }
    if nomination.probability.get() + f32::EPSILON < producer_probability
        || nomination.confidence.get() + f32::EPSILON < producer_confidence
    {
        return FloorBinding::CalibrationCap;
    }
    if uncertainty > nomination.uncertainty.get() + 1.0e-4 {
        return FloorBinding::UncertaintyCap;
    }
    if systemic_capped {
        return FloorBinding::SystemicContextCap;
    }
    let _ = (probability, confidence);
    FloorBinding::AuthorityCap
}

fn systemic_should_demote(intent: &UnifiedIntent, state: &UnifiedState) -> bool {
    if matches!(intent, UnifiedIntent::ProcessUnfreeze(_)) {
        return false;
    }
    let diagnosis = state.systemic_diagnosis();
    if diagnosis.emerging_risk >= SYSTEMIC_EMERGING_RISK_THRESHOLD {
        return false;
    }

    let relevant = match intent {
        UnifiedIntent::ProcessBoost(_) | UnifiedIntent::ThreadQos(_) => max_region_demand(&[
            &state.scheduling,
            &state.visual,
            &state.workload,
            &state.media,
        ]),
        UnifiedIntent::ProcessThrottle(_) => max_region_demand(&[
            &state.workload,
            &state.scheduling,
            &state.io_network,
            &state.energy_thermal,
        ]),
        UnifiedIntent::ProcessFreeze(_) | UnifiedIntent::MemoryPolicy(_) => {
            max_region_demand(&[&state.memory, &state.survival])
        }
        UnifiedIntent::Prewarm(_) => {
            max_region_demand(&[&state.temporal_causal, &state.visual, &state.workload])
        }
        UnifiedIntent::IoPolicy(_) | UnifiedIntent::NetworkPolicy(_) => {
            max_region_demand(&[&state.io_network])
        }
        UnifiedIntent::EnergyPolicy(_) => max_region_demand(&[&state.energy_thermal]),
        UnifiedIntent::Coordinated(_) => {
            (diagnosis.observed_domains > 0).then_some(diagnosis.host_demand)
        }
        UnifiedIntent::KernelTuning(_)
        | UnifiedIntent::Spotlight(_)
        | UnifiedIntent::Quarantine(_)
        | UnifiedIntent::ProcessUnfreeze(_) => None,
    };

    let low_relevance = relevant.is_some_and(|demand| demand <= SYSTEMIC_LOW_DEMAND_THRESHOLD);
    let optional_work = matches!(
        intent,
        UnifiedIntent::ProcessBoost(_)
            | UnifiedIntent::ThreadQos(_)
            | UnifiedIntent::Prewarm(_)
            | UnifiedIntent::IoPolicy(_)
            | UnifiedIntent::NetworkPolicy(_)
            | UnifiedIntent::EnergyPolicy(_)
    );
    let optional_performance = matches!(
        intent,
        UnifiedIntent::ProcessBoost(_) | UnifiedIntent::ThreadQos(_) | UnifiedIntent::Prewarm(_)
    );
    let thermal_cost = state
        .thermal_pressure()
        .is_some_and(|demand| demand >= SYSTEMIC_THERMAL_COST_THRESHOLD);
    low_relevance
        || (optional_work && diagnosis.self_cost >= SYSTEMIC_SELF_COST_THRESHOLD)
        || (optional_performance && thermal_cost)
}

fn max_region_demand(regions: &[&BoundedLatent]) -> Option<f32> {
    regions
        .iter()
        .filter(|region| region.available() && !region.values().is_empty())
        .flat_map(|region| region.values().iter().copied())
        .reduce(f32::max)
}

fn abstention_reason_below_recommend(nomination: &ActionNomination) -> PlanAbstentionReason {
    // The uncertainty penalty has already pulled this nomination under the
    // recommend floor. If its own scores still clear that floor, the stop is
    // the uncertainty, not a weak producer score.
    if nomination.probability.get() >= RECOMMEND_PROBABILITY_FLOOR
        && nomination.confidence.get() >= RECOMMEND_CONFIDENCE_FLOOR
    {
        PlanAbstentionReason::UncertainContext
    } else if nomination.confidence.get() < RECOMMEND_CONFIDENCE_FLOOR {
        PlanAbstentionReason::LowConfidence
    } else {
        PlanAbstentionReason::LowProbability
    }
}

fn route_decision(
    intent: &UnifiedIntent,
    probability: f32,
    confidence: f32,
) -> Option<DecisionRoute> {
    let (probability_floor, confidence_floor) = apply_floors(intent);
    if probability >= probability_floor && confidence >= confidence_floor {
        Some(DecisionRoute::Apply)
    } else if probability >= RECOMMEND_PROBABILITY_FLOOR && confidence >= RECOMMEND_CONFIDENCE_FLOOR
    {
        Some(DecisionRoute::Recommend)
    } else {
        None
    }
}

/// Production materialization capability known by the Unified planner.
///
/// This is deliberately narrower than the intent vocabulary. The contract can
/// describe future actions before Apollo has a safe host bridge for them, but
/// such intents must stay recommendation-only until that bridge exists.
/// Markov Prewarm is the one non-root special bridge currently owned by the
/// daemon cycle; all other live bridges project through `materialize_unified`.
pub fn intent_has_live_actuator_bridge(source: NominationSource, intent: &UnifiedIntent) -> bool {
    matches!(
        intent,
        UnifiedIntent::ProcessBoost(_)
            | UnifiedIntent::ProcessThrottle(_)
            | UnifiedIntent::ProcessFreeze(_)
            | UnifiedIntent::ProcessUnfreeze(_)
            | UnifiedIntent::ThreadQos(_)
            | UnifiedIntent::KernelTuning(_)
            | UnifiedIntent::MemoryPolicy(_)
            | UnifiedIntent::Spotlight(_)
            | UnifiedIntent::Quarantine(_)
    ) || (source == NominationSource::Markov && matches!(intent, UnifiedIntent::Prewarm(_)))
}

fn withhold_for_missing_bridge(intent: &UnifiedIntent) -> WithholdReason {
    match intent {
        UnifiedIntent::Prewarm(_) => WithholdReason::NoBridge,
        _ => WithholdReason::UnsupportedFamily,
    }
}

enum RankedInsert {
    Kept,
    Duplicate(ProposalId, NominationSource),
    Capacity(ProposalId, NominationSource),
}

fn insert_ranked_candidate(
    candidates: &mut Vec<PlannedCandidate>,
    candidate: PlannedCandidate,
    rejections: &mut Vec<PlanRejection>,
) -> RankedInsert {
    if let Some(existing) = candidates
        .iter_mut()
        .find(|existing| existing.sort_key == candidate.sort_key)
    {
        push_rejection(rejections, PlanRejection::DuplicateIntent);
        if candidate_order(&candidate, existing) == Ordering::Less {
            let dropped = (existing.proposal_id, existing.nomination.source);
            *existing = candidate;
            candidates.sort_by(candidate_order);
            return RankedInsert::Duplicate(dropped.0, dropped.1);
        }
        return RankedInsert::Duplicate(candidate.proposal_id, candidate.nomination.source);
    }

    candidates.push(candidate);
    candidates.sort_by(candidate_order);
    if candidates.len() > MAX_RANKED_CANDIDATES {
        let dropped = candidates
            .pop()
            .expect("candidate capacity overflow has a last candidate");
        push_rejection(rejections, PlanRejection::CandidateCapacity);
        return RankedInsert::Capacity(dropped.proposal_id, dropped.nomination.source);
    }
    RankedInsert::Kept
}

fn candidate_order(left: &PlannedCandidate, right: &PlannedCandidate) -> Ordering {
    right
        .score
        .partial_cmp(&left.score)
        .unwrap_or(Ordering::Equal)
        .then_with(|| left.sort_key.cmp(&right.sort_key))
        .then_with(|| {
            right
                .probability
                .partial_cmp(&left.probability)
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| {
            right
                .confidence
                .partial_cmp(&left.confidence)
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| {
            left.uncertainty
                .partial_cmp(&right.uncertainty)
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| {
            evidence_tier_rank(right.nomination.tier).cmp(&evidence_tier_rank(left.nomination.tier))
        })
        .then_with(|| {
            nomination_source_rank(left.nomination.source)
                .cmp(&nomination_source_rank(right.nomination.source))
        })
        .then_with(|| {
            left.nomination
                .expected
                .objective
                .cmp(&right.nomination.expected.objective)
        })
        .then_with(|| {
            outcome_direction_rank(left.nomination.expected.direction)
                .cmp(&outcome_direction_rank(right.nomination.expected.direction))
        })
        .then_with(|| {
            left.nomination
                .expected
                .horizon_cycles
                .cmp(&right.nomination.expected.horizon_cycles)
        })
        .then_with(|| {
            left.nomination
                .origin
                .episode
                .cmp(&right.nomination.origin.episode)
        })
        .then_with(|| {
            signal_family_rank(left.nomination.origin.signal_family)
                .cmp(&signal_family_rank(right.nomination.origin.signal_family))
        })
        .then_with(|| {
            expert_rank(left.nomination.origin.producer)
                .cmp(&expert_rank(right.nomination.origin.producer))
        })
        .then_with(|| {
            left.nomination
                .origin
                .correlation_group
                .cmp(&right.nomination.origin.correlation_group)
        })
}

fn evidence_tier_rank(tier: EvidenceTier) -> u8 {
    match tier {
        EvidenceTier::Bronze => 0,
        EvidenceTier::Silver => 1,
        EvidenceTier::Gold => 2,
    }
}

fn nomination_source_rank(source: NominationSource) -> u8 {
    match source {
        NominationSource::NativeTargeting => 0,
        NominationSource::LearnedPolicy => 1,
        NominationSource::Markov => 2,
        NominationSource::WorldModel => 3,
        NominationSource::Jepa => 4,
        NominationSource::Nars => 5,
        NominationSource::Mpc => 6,
        NominationSource::Causal => 7,
        NominationSource::Survival => 8,
        NominationSource::Companion => 9,
        NominationSource::Reflex => 10,
        NominationSource::SysctlGovernor => 11,
        NominationSource::IoGovernor => 12,
        NominationSource::NetworkGovernor => 13,
        NominationSource::EnergyGovernor => 14,
        NominationSource::LegacyAdapter => 15,
    }
}

fn outcome_direction_rank(direction: OutcomeDirection) -> u8 {
    match direction {
        OutcomeDirection::Improve => 0,
        OutcomeDirection::Preserve => 1,
        OutcomeDirection::Recover => 2,
    }
}

fn signal_family_rank(family: SignalFamily) -> u8 {
    match family {
        SignalFamily::Representation => 0,
        SignalFamily::Dynamics => 1,
        SignalFamily::Temporal => 2,
        SignalFamily::Belief => 3,
        SignalFamily::Causal => 4,
        SignalFamily::Value => 5,
        SignalFamily::Planning => 6,
        SignalFamily::Survival => 7,
        SignalFamily::Memory => 8,
        SignalFamily::Scheduling => 9,
        SignalFamily::Network => 10,
        SignalFamily::Energy => 11,
        SignalFamily::Interaction => 12,
    }
}

fn expert_rank(expert: ExpertId) -> u8 {
    match expert {
        ExpertId::Native => 0,
        ExpertId::WorldModel => 1,
        ExpertId::Jepa => 2,
        ExpertId::Nars => 3,
        ExpertId::Markov => 4,
        ExpertId::Mpc => 5,
        ExpertId::Causal => 6,
        ExpertId::Survival => 7,
        ExpertId::Companion => 8,
        ExpertId::LearnedPolicy => 9,
        ExpertId::DeterministicOracle => 10,
    }
}

fn push_abstention(
    abstentions: &mut Vec<UnifiedAbstention>,
    proposal_id: ProposalId,
    nomination: &ActionNomination,
    probability: f32,
    confidence: f32,
    uncertainty: f32,
    reason: PlanAbstentionReason,
) -> bool {
    if abstentions.len() >= MAX_ABSTENTIONS_PER_CYCLE {
        return false;
    }
    abstentions.push(UnifiedAbstention {
        proposal_id,
        intent: nomination.intent.clone(),
        source: nomination.source,
        probability: bounded_probability(probability),
        confidence: bounded_probability(confidence),
        uncertainty: bounded_probability(uncertainty),
        reason,
    });
    true
}

fn push_rejection(rejections: &mut Vec<PlanRejection>, rejection: PlanRejection) {
    if rejections.len() < MAX_PLAN_REJECTIONS && !rejections.contains(&rejection) {
        rejections.push(rejection);
    }
}

fn rejection_for_abstention(reason: PlanAbstentionReason) -> PlanRejection {
    match reason {
        PlanAbstentionReason::UncertainContext => PlanRejection::UncertainContext,
        PlanAbstentionReason::LowProbability => PlanRejection::LowProbability,
        PlanAbstentionReason::LowConfidence => PlanRejection::LowConfidence,
        PlanAbstentionReason::NoCandidate | PlanAbstentionReason::DecisiveVeto => {
            PlanRejection::DecisiveVeto
        }
    }
}

fn bounded_probability(value: f32) -> BoundedProbability {
    BoundedProbability::try_new(value.clamp(0.0, 1.0))
        .expect("derived cognitive probability is finite and bounded")
}

fn semantic_sort_key(key: &IntentSemanticKey) -> String {
    format!("{key:?}")
}

fn is_disruptive(intent: &UnifiedIntent) -> bool {
    match intent {
        UnifiedIntent::ProcessFreeze(_)
        | UnifiedIntent::KernelTuning(_)
        | UnifiedIntent::MemoryPolicy(_)
        | UnifiedIntent::Spotlight(_)
        | UnifiedIntent::Quarantine(_)
        | UnifiedIntent::NetworkPolicy(_)
        | UnifiedIntent::Coordinated(_) => true,
        UnifiedIntent::ProcessThrottle(throttle) => throttle.aggressive,
        UnifiedIntent::ProcessBoost(_)
        | UnifiedIntent::ProcessUnfreeze(_)
        | UnifiedIntent::ThreadQos(_)
        | UnifiedIntent::Prewarm(_)
        | UnifiedIntent::IoPolicy(_)
        | UnifiedIntent::EnergyPolicy(_) => false,
    }
}

fn relevant_uncertainty(intent: &UnifiedIntent, state: &UnifiedState) -> f32 {
    let freshness = state.uncertainty;
    match intent {
        UnifiedIntent::ProcessBoost(_) => freshness.scheduling.max(freshness.visual),
        UnifiedIntent::ProcessThrottle(_) | UnifiedIntent::ThreadQos(_) => freshness.scheduling,
        UnifiedIntent::ProcessFreeze(_) | UnifiedIntent::MemoryPolicy(_) => {
            freshness.memory.max(freshness.survival)
        }
        UnifiedIntent::Prewarm(_) => freshness.temporal_causal,
        UnifiedIntent::IoPolicy(_) | UnifiedIntent::NetworkPolicy(_) => freshness.io_network,
        UnifiedIntent::EnergyPolicy(_) => freshness.energy_thermal,
        UnifiedIntent::KernelTuning(_)
        | UnifiedIntent::Spotlight(_)
        | UnifiedIntent::Quarantine(_) => freshness.scheduling.max(freshness.energy_thermal),
        UnifiedIntent::ProcessUnfreeze(_) => 0.0,
        UnifiedIntent::Coordinated(_) => freshness
            .memory
            .max(freshness.scheduling)
            .max(freshness.temporal_causal),
    }
}

#[cfg(test)]
mod ux_expansion_tests {
    use super::*;
    use crate::engine::latency_monitor::LATENCY_MIN_SAMPLES;

    fn canary_ready_without_ux() -> HeadParityEvidence {
        HeadParityEvidence {
            shadow_eligible: MIN_ABSORPTION_CASES,
            shadow_within_tolerance: MIN_ABSORPTION_CASES,
            canary_eligible: MIN_ABSORPTION_CASES,
            canary_within_tolerance: MIN_ABSORPTION_CASES,
            healthy_millis: MIN_HEALTHY_MILLIS,
            deadlines_total: 1_000,
            deadlines_met: 1_000,
            protected_or_identity_violations: 0,
            unhandled_rollback_failures: 0,
            abstention_checks: 4,
            calibrated_abstentions: 4,
            baseline_p95_ms: Some(40.0),
            candidate_p95_ms: Some(42.0),
            resource_budget_ok: true,
            quality_budget_ok: true,
            utility_parity: true,
            parent_rollback_verified: true,
            specialist_decision_required: false,
            specialist_hot_path_enabled: true,
            ux_scored: 0,
            ux_healthy_streak: 0,
            ux_regressions: 0,
        }
    }

    #[test]
    fn shadow_can_enter_canary_before_ux_is_measured() {
        let evidence = canary_ready_without_ux();
        assert!(evidence.shadow_gate_ready());
        assert!(!evidence.absorption_gate_ready());
        assert_eq!(
            next_absorption_state(AbsorptionState::Shadow, &evidence),
            AbsorptionState::Canary
        );
        assert_eq!(
            next_absorption_state(AbsorptionState::Canary, &evidence),
            AbsorptionState::Canary
        );
    }

    #[test]
    fn scored_healthy_ux_is_required_before_expansion() {
        let mut evidence = canary_ready_without_ux();
        for _ in 0..(LATENCY_MIN_SAMPLES - 1) {
            evidence.record_scored_ux(false);
        }
        assert!(!evidence.absorption_gate_ready());
        evidence.record_scored_ux(false);
        assert!(evidence.absorption_gate_ready());
        assert_eq!(
            next_absorption_state(AbsorptionState::Canary, &evidence),
            AbsorptionState::Absorbed
        );
        assert_eq!(LATENCY_MIN_SAMPLES, 3);
    }

    #[test]
    fn negative_ux_stops_expansion_until_a_new_healthy_streak() {
        let mut evidence = canary_ready_without_ux();
        for _ in 0..LATENCY_MIN_SAMPLES {
            evidence.record_scored_ux(false);
        }
        assert!(evidence.absorption_gate_ready());
        evidence.record_scored_ux(true);
        assert_eq!(evidence.ux_regressions, 1);
        assert_eq!(evidence.ux_healthy_streak, 0);
        assert!(!evidence.absorption_gate_ready());
        assert_eq!(
            next_absorption_state(AbsorptionState::Canary, &evidence),
            AbsorptionState::Canary
        );
        for _ in 0..(LATENCY_MIN_SAMPLES - 1) {
            evidence.record_scored_ux(false);
        }
        assert!(!evidence.absorption_gate_ready());
        evidence.record_scored_ux(false);
        assert!(evidence.absorption_gate_ready());
    }

    #[test]
    fn rsi_expansion_stays_closed_until_every_head_has_a_healthy_ux_streak() {
        use crate::engine::cognitive_generation::CognitiveGeneration;
        use crate::engine::cognitive_runtime::{CognitiveRollout, CognitiveRuntime};
        use crate::engine::rsi::GenerationId;

        let generation = CognitiveGeneration::new(GenerationId(0), None, 1);
        let mut runtime =
            CognitiveRuntime::from_generation(CognitiveRollout::Shadow, generation).unwrap();
        assert!(!runtime.ux_expansion_ready());
        for _ in 0..LATENCY_MIN_SAMPLES {
            runtime.record_host_ux(false);
        }
        assert!(runtime.ux_expansion_ready());
        runtime.note_host_ux_unmeasured();
        assert!(!runtime.ux_expansion_ready());
        runtime.record_host_ux(false);
        assert!(runtime.ux_expansion_ready());
        runtime.record_host_ux(true);
        assert!(!runtime.ux_expansion_ready());
        assert_eq!(LATENCY_MIN_SAMPLES, 3);
    }

    #[test]
    fn host_risk_factors_trigger_decisive_veto_only_above_threshold_and_ignore_nan() {
        let benign = HeadFactors::from_host_risks(10, f32::NAN, 0.0, 0.79);
        assert_eq!(benign.effective_signals().len(), 1);
        assert!(!benign.has_decisive_veto());

        let crisis = HeadFactors::from_host_risks(11, 1.0, 0.85, 0.85);
        assert_eq!(crisis.effective_signals().len(), 3);
        assert!(crisis.has_decisive_veto());
        assert_eq!(crisis.support().origins().len(), 3);
    }

    #[test]
    fn conservative_lcb_demotes_high_uncertainty_apply_and_emits_certificate() {
        use crate::engine::capability_graph::CapabilityGraph;
        use crate::engine::cognitive_contract::{
            ActionNomination, BoundedProbability, EvidenceOrigin, ExpectedOutcome, ExpertId,
            NominationSource, OutcomeDirection, PrewarmIntent, SignalFamily, UnifiedIntent,
        };
        use crate::engine::telemetry_medallion::ActuatorObjective;
        use crate::engine::unified_cognitive_state::{
            RegionInput, UnifiedState, UnifiedStateInputs,
        };
        use crate::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};

        let world = WorldIdentity {
            daemon_epoch: 1,
            revision: 1,
            capability_revision: 1,
            thermal_revision: 1,
            process_revision: 1,
            session_revision: 1,
            workload_id: 1,
            kill_switch: false,
            sleeping: false,
        };
        let identity =
            CognitiveIdentity::try_new(world, crate::engine::rsi::GenerationId(0)).unwrap();
        let snapshot =
            WorldStateSnapshot::new(world, 1, FeatureStore::try_new(1, vec![0.5]).unwrap())
                .unwrap();
        let capabilities = CapabilityGraph::try_new(1, "test", vec![]).unwrap();
        let state = UnifiedState::encode(
            &snapshot,
            &capabilities,
            UnifiedStateInputs {
                generation: crate::engine::rsi::GenerationId(0),
                temporal_causal: RegionInput::fresh(vec![0.8]),
                ..UnifiedStateInputs::default()
            },
        )
        .unwrap();
        let origin = EvidenceOrigin {
            episode: 1,
            signal_family: SignalFamily::Temporal,
            producer: ExpertId::Markov,
            correlation_group: 7,
        };
        let intent = UnifiedIntent::Prewarm(PrewarmIntent {
            application_class: "Safari".to_owned(),
            target: None,
            ttl_cycles: 3,
        });
        let expected = ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 3,
        };

        let make_nomination = |unc: f32| {
            ActionNomination::try_new_scored(
                identity,
                NominationSource::Markov,
                origin,
                intent.clone(),
                expected.clone(),
                BoundedProbability::try_new(0.62).unwrap(),
                BoundedProbability::try_new(0.62).unwrap(),
                BoundedProbability::try_new(unc).unwrap(),
                EvidenceTier::Bronze,
            )
            .unwrap()
        };

        let heads = UnifiedHeads::new();
        let authority = BoundedProbability::try_new(0.5).unwrap();

        // Low uncertainty -> LCB = 0.62*0.62 - 0.04 - 1.0*0.10 = +0.2444 > 0 -> Apply.
        let low_plan = heads.plan_with_nomination_authorities(
            &state,
            HeadFactors::empty(),
            vec![make_nomination(0.10)],
            &[authority],
        );
        assert_eq!(low_plan.decisions.len(), 1);
        let cert = low_plan.decisions[0].certificate();
        assert_eq!(cert.route, DecisionRoute::Apply);
        assert!(cert.conservative_utility_lcb > 0.0);
        assert!(cert.permits_projection(&low_plan.decisions[0], low_plan.identity));
        let mut forged = low_plan.decisions[0].clone();
        forged.conservative_utility_lcb =
            f32::from_bits(forged.conservative_utility_lcb.to_bits() + 1);
        let forged_cert = forged.certificate();
        let forged_link = forged_cert.chain_after(None);
        assert!(crate::engine::proof_chain::verify_sequence([(
            &forged_link,
            forged_cert.canonical_bytes().as_slice()
        )])
        .is_ok());
        assert!(!forged_cert.permits_projection(&forged, low_plan.identity));

        // High uncertainty (0.38) -> probability/confidence still >= 0.60, but
        // LCB = 0.62*0.62 - 0.04 - 1.0*0.38 = -0.0356 <= 0 -> demoted to Recommend.
        let high_plan = heads.plan_with_nomination_authorities(
            &state,
            HeadFactors::empty(),
            vec![make_nomination(0.38)],
            &[authority],
        );
        assert!(high_plan.decisions.is_empty());
        assert_eq!(high_plan.recommendations.len(), 1);
        let rec = &high_plan.recommendations[0];
        assert_eq!(rec.floor_binding, Some(FloorBinding::UncertaintyCap));
        assert!(rec.certificate().conservative_utility_lcb <= 0.0);

        // Non-finite LCB is safely rejected.
        assert_eq!(
            conservative_utility_lcb(f32::NAN, 0.8, 0.1, 1.0, 0.02, 0.02),
            f32::NEG_INFINITY
        );

        // Chained byte-level verification over DecisionCertificates (saga style).
        let cert0 = low_plan.decisions[0].certificate();
        let cert1 = rec.certificate();
        let link0 = cert0.chain_after(None);
        let link1 = cert1.chain_after(Some(&link0));
        let b0 = cert0.canonical_bytes();
        let b1 = cert1.canonical_bytes();
        assert!(crate::engine::proof_chain::verify_sequence([
            (&link0, b0.as_slice()),
            (&link1, b1.as_slice())
        ])
        .is_ok());
        // Flipping 1 bit in certificate bytes breaks the chain immediately.
        let mut tampered_b1 = b1.clone();
        if let Some(last) = tampered_b1.last_mut() {
            *last ^= 0x01;
        }
        assert!(crate::engine::proof_chain::verify_sequence([
            (&link0, b0.as_slice()),
            (&link1, tampered_b1.as_slice()),
        ])
        .is_err());
        // Reordering certificates breaks the chain.
        assert!(crate::engine::proof_chain::verify_sequence([
            (&link1, b1.as_slice()),
            (&link0, b0.as_slice()),
        ])
        .is_err());
    }
}

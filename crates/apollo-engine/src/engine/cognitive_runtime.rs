//! Bounded runtime facade for the versioned unified cognitive model.

use serde::{Deserialize, Serialize};

use crate::engine::cognitive_contract::{
    ActionNomination, BoundedProbability, CognitiveIdentity, NominationSource,
};
use crate::engine::cognitive_generation::CognitiveGeneration;
use crate::engine::rsi::GenerationId;
use crate::engine::unified_cognitive_heads::{
    intent_has_live_actuator_bridge, next_absorption_state, AbsorptionState, ApplyFloorGap,
    HeadFactors, HeadParityEvidence, HeadStatus, PlanAbstentionReason, PlanOutcome,
    PlanningTerminalReason, TeacherIntent, UnifiedHead, UnifiedHeads, UnifiedPlan,
    MAX_TEACHER_INTENTS, UNIFIED_HEAD_COUNT,
};
use crate::engine::unified_cognitive_learning::{
    LearningEpisode, LearningScopeMismatch, LearningScopeStatus, RlcdLookupStatus,
    RlcdMemorySummary, UnifiedLearner, UnifiedLearningState,
};
use crate::engine::unified_cognitive_state::UnifiedState;
use crate::engine::world_state::WorldIdentity;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CognitiveRollout {
    Shadow,
    Canary,
    Active,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CognitiveRuntimeStatus {
    pub nominations_seen: u64,
    /// Apply decisions emitted by the planner. Unlike the legacy
    /// `decisions_proposed`, this denominator excludes recommendations.
    pub apply_selected: u64,
    pub decisions_proposed: u64,
    pub recommended: u64,
    /// High-confidence intents deliberately kept recommendation-only because
    /// no current safe actuator/materialization bridge exists.
    pub unsupported_recommended: u64,
    /// Recommendations that have a live bridge but sit below the apply floor.
    pub recommend_below_apply_floor: u64,
    /// Prewarm (or another bridged family) whose source cannot use that bridge.
    pub recommend_no_bridge: u64,
    /// Intent families with no materializer in the current catalog.
    pub recommend_unsupported_family: u64,
    /// Nominations that cleared the apply floor and then lost the cycle slot.
    pub recommend_action_budget: u64,
    /// Nominations rejected because their identity was not current.
    pub stale_targets: u64,
    pub decisive_vetoed: u64,
    pub nomination_capacity_dropped: u64,
    pub terminal_conservation_mismatches: u64,
    /// Why emitted below-floor recommendations missed Apply, plus how far.
    pub apply_floor_gap: ApplyFloorGap,
    pub abstained: u64,
    pub failed: u64,
    pub materialized: u64,
    pub effects: u64,
    pub rlcd_recalibrated: u64,
    /// Admitted or reverted effects that cannot train because materialization,
    /// admission, or execution identity is missing. The handoff is terminal:
    /// those ids are stamped before the ledger, so a retry cannot create them.
    pub learning_lineage_rejected: u64,
    pub learning_scope_rejected: LearningScopeStatus,
    pub gate_memory_capped: u64,
    pub rlcd_records_matched: u64,
    pub rlcd_mature_records_matched: u64,
    pub rlcd_probability_capped: u64,
    pub rlcd_confidence_capped: u64,
    pub rlcd_compiled_bounds_reads: u64,
    pub rlcd_legacy_ignored: u64,
    pub rlcd_lookup: RlcdLookupStatus,
    /// Grounded read-only machine context seen by this decision cycle.
    pub machine_understanding_seen: u64,
    /// Only speculative authority that was conservatively lowered, never
    /// raised, by an independently observed forecast-uncertainty signal.
    pub machine_understanding_demotions: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CognitiveRequest {
    pub state: Option<UnifiedState>,
    pub factors: HeadFactors,
    pub nominations: Vec<ActionNomination>,
    pub teacher_intents: Vec<TeacherIntent>,
    /// Source-only candidates that could not be constructed because their
    /// producer had no valid world identity. They are diagnostic only and
    /// never enter planning or materialization.
    pub unavailable_sources: Vec<NominationSource>,
    /// Metacognitive AIS diagnosis. This is context only: it must never grant
    /// action authority, increase nomination probability, or become reward.
    pub ais_awareness: Option<AisAwareness>,
    /// Named runtime-performance diagnosis. The raw cycle signal also exists in
    /// `UnifiedState.world_features`; this sidecar adds baseline/benchmark
    /// semantics without turning performance into planner authority or reward.
    pub performance_awareness: Option<PerformanceAwareness>,
    pub canary_eligible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AisFocus {
    /// The host is healthy and has no meaningful optimization demand.
    Preserve,
    /// Capability is under-measured; gather natural evidence without forcing work.
    Observe,
    /// Verified knowledge is the limiting factor; learn from real outcomes.
    Learn,
    /// The host has measurable optimization demand worth addressing.
    Optimize,
    /// Operational health is degraded and recovery takes precedence.
    Recover,
}

/// Bounded AIS projection consumed by the Unified Core as metacognitive
/// context. Every value is normalized to [0, 1]. The composite score is
/// deliberately descriptive rather than an optimization reward so Apollo
/// cannot improve its own objective by manufacturing interventions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AisAwareness {
    capability: f32,
    optimization_opportunity: f32,
    evidence_coverage: f32,
    operational_health: f32,
    decision_precision: f32,
    signal_quality: f32,
    learning_velocity: f32,
    resource_efficiency: f32,
    safety_compliance: f32,
    adaptability: f32,
    wisdom: f32,
}

impl AisAwareness {
    #[allow(clippy::too_many_arguments)]
    pub fn try_new(
        capability: f32,
        optimization_opportunity: f32,
        evidence_coverage: f32,
        operational_health: f32,
        decision_precision: f32,
        signal_quality: f32,
        learning_velocity: f32,
        resource_efficiency: f32,
        safety_compliance: f32,
        adaptability: f32,
        wisdom: f32,
    ) -> Result<Self, &'static str> {
        let values = [
            capability,
            optimization_opportunity,
            evidence_coverage,
            operational_health,
            decision_precision,
            signal_quality,
            learning_velocity,
            resource_efficiency,
            safety_compliance,
            adaptability,
            wisdom,
        ];
        if values
            .iter()
            .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
        {
            return Err("ais awareness must be finite and normalized");
        }
        Ok(Self {
            capability,
            optimization_opportunity,
            evidence_coverage,
            operational_health,
            decision_precision,
            signal_quality,
            learning_velocity,
            resource_efficiency,
            safety_compliance,
            adaptability,
            wisdom,
        })
    }

    pub fn capability(self) -> f32 {
        self.capability
    }

    pub fn optimization_opportunity(self) -> f32 {
        self.optimization_opportunity
    }

    pub fn evidence_coverage(self) -> f32 {
        self.evidence_coverage
    }

    pub fn operational_health(self) -> f32 {
        self.operational_health
    }

    pub fn dimensions(self) -> [f32; 7] {
        [
            self.decision_precision,
            self.signal_quality,
            self.learning_velocity,
            self.resource_efficiency,
            self.safety_compliance,
            self.adaptability,
            self.wisdom,
        ]
    }

    /// What the Core should pay attention to. This does not create an action;
    /// real nominations still need their normal evidence and RLCD outcome path.
    pub fn focus(self) -> AisFocus {
        if self.operational_health < 0.80 {
            AisFocus::Recover
        } else if self.optimization_opportunity >= 0.20 {
            AisFocus::Optimize
        } else if self.evidence_coverage < 0.80 {
            AisFocus::Observe
        } else if self.learning_velocity < 0.80 || self.adaptability < 0.70 || self.wisdom < 0.65 {
            AisFocus::Learn
        } else {
            AisFocus::Preserve
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeBenchmarkState {
    /// No benchmark lane is enabled for this runtime.
    Unavailable,
    /// The lane exists but has not completed its required observation window.
    Collecting,
    /// A completed window exists but thermal conditions make it non-comparable.
    Confounded,
    /// Completed treatment p95/fluidity remain inside the paired control budget.
    WithinBudget,
    /// A sufficiently sampled candidate exceeds the absolute or relative budget.
    Regressed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerformanceFocus {
    /// Current loop cost is healthy and no experimental regression is present.
    Stable,
    /// A real control/treatment experiment exists but evidence is incomplete/confounded.
    Observe,
    /// Current daemon c-p95 is above the nominal control-loop budget.
    ElevatedCost,
    /// A sufficiently sampled RSI control/treatment benchmark regressed.
    BenchmarkRegression,
    /// User-visible fluidity is degraded; this dominates a nominal cycle p95.
    FluidityRisk,
}

/// Cycle-local performance context for the Unified Core. It deliberately does
/// not implement any actuation predicate: it tells the Core how expensive and
/// trustworthy the current runtime looks, not whether an action is authorized.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PerformanceAwareness {
    current_p95_ms: f32,
    fluidity_degraded: bool,
    benchmark_active: bool,
    benchmark_control_p95_ms: Option<f32>,
    benchmark_treatment_p95_ms: Option<f32>,
    benchmark_control_fluidity: Option<f32>,
    benchmark_treatment_fluidity: Option<f32>,
    benchmark_control_cycles: u64,
    benchmark_treatment_cycles: u64,
    benchmark_windows: u64,
    benchmark_required_windows: u64,
    benchmark_control_thermal: bool,
    benchmark_treatment_thermal: bool,
}

impl PerformanceAwareness {
    const P95_LIMIT_MS: f32 = 75.0;

    #[allow(clippy::too_many_arguments)]
    pub fn try_new(
        current_p95_ms: f32,
        fluidity_degraded: bool,
        benchmark_active: bool,
        benchmark_control_p95_ms: Option<f32>,
        benchmark_treatment_p95_ms: Option<f32>,
        benchmark_control_fluidity: Option<f32>,
        benchmark_treatment_fluidity: Option<f32>,
        benchmark_control_cycles: u64,
        benchmark_treatment_cycles: u64,
        benchmark_windows: u64,
        benchmark_required_windows: u64,
        benchmark_control_thermal: bool,
        benchmark_treatment_thermal: bool,
    ) -> Result<Self, &'static str> {
        if !valid_positive_metric(current_p95_ms) {
            return Err("performance current p95 must be finite and positive");
        }
        for value in [benchmark_control_p95_ms, benchmark_treatment_p95_ms]
            .into_iter()
            .flatten()
        {
            if !valid_positive_metric(value) {
                return Err("performance benchmark p95 must be finite and positive");
            }
        }
        for value in [benchmark_control_fluidity, benchmark_treatment_fluidity]
            .into_iter()
            .flatten()
        {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err("performance benchmark fluidity must be finite and normalized");
            }
        }
        Ok(Self {
            current_p95_ms,
            fluidity_degraded,
            benchmark_active,
            benchmark_control_p95_ms,
            benchmark_treatment_p95_ms,
            benchmark_control_fluidity,
            benchmark_treatment_fluidity,
            benchmark_control_cycles,
            benchmark_treatment_cycles,
            benchmark_windows,
            benchmark_required_windows,
            benchmark_control_thermal,
            benchmark_treatment_thermal,
        })
    }

    pub fn current_p95_ms(self) -> f32 {
        self.current_p95_ms
    }

    pub fn fluidity_degraded(self) -> bool {
        self.fluidity_degraded
    }

    pub fn benchmark_state(self) -> RuntimeBenchmarkState {
        if !self.benchmark_active {
            return RuntimeBenchmarkState::Unavailable;
        }
        let (
            Some(control_p95),
            Some(treatment_p95),
            Some(control_fluidity),
            Some(treatment_fluidity),
        ) = (
            self.benchmark_control_p95_ms,
            self.benchmark_treatment_p95_ms,
            self.benchmark_control_fluidity,
            self.benchmark_treatment_fluidity,
        )
        else {
            return RuntimeBenchmarkState::Collecting;
        };
        if self.benchmark_required_windows == 0
            || self.benchmark_windows < self.benchmark_required_windows
            || self.benchmark_control_cycles == 0
            || self.benchmark_treatment_cycles == 0
        {
            return RuntimeBenchmarkState::Collecting;
        }
        if self.benchmark_control_thermal || self.benchmark_treatment_thermal {
            return RuntimeBenchmarkState::Confounded;
        }
        let latency_ok = treatment_p95 <= control_p95 * 1.05 + 0.5;
        let fluidity_ok = treatment_fluidity + 0.02 >= control_fluidity;
        if latency_ok && fluidity_ok {
            RuntimeBenchmarkState::WithinBudget
        } else {
            RuntimeBenchmarkState::Regressed
        }
    }

    pub fn benchmark_ratio(self) -> Option<f32> {
        match (
            self.benchmark_control_p95_ms,
            self.benchmark_treatment_p95_ms,
        ) {
            (Some(control), Some(treatment)) => {
                let ratio = treatment / control;
                ratio.is_finite().then_some(ratio)
            }
            _ => None,
        }
    }

    pub fn benchmark_progress(self) -> Option<f32> {
        if !self.benchmark_active || self.benchmark_required_windows == 0 {
            return None;
        }
        Some(
            (self.benchmark_windows as f64 / self.benchmark_required_windows as f64).clamp(0.0, 1.0)
                as f32,
        )
    }

    pub fn focus(self) -> PerformanceFocus {
        if self.fluidity_degraded {
            PerformanceFocus::FluidityRisk
        } else if self.benchmark_state() == RuntimeBenchmarkState::Regressed {
            PerformanceFocus::BenchmarkRegression
        } else if self.current_p95_ms >= Self::P95_LIMIT_MS {
            PerformanceFocus::ElevatedCost
        } else if matches!(
            self.benchmark_state(),
            RuntimeBenchmarkState::Collecting | RuntimeBenchmarkState::Confounded
        ) {
            PerformanceFocus::Observe
        } else {
            PerformanceFocus::Stable
        }
    }
}

fn valid_positive_metric(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

#[derive(Debug, Clone)]
pub struct CognitiveCycleOutput {
    pub plan: Option<UnifiedPlan>,
    pub retained_nominations: Vec<ActionNomination>,
    /// Bounded source-level terminals for failures before the planner can run.
    /// Missing world state has no ProposalId; sequence/source still make the
    /// rejected input count and cause observable without retaining payloads.
    pub early_terminals: Vec<EarlyCognitiveTerminal>,
    pub early_terminal_overflow: u64,
    pub may_materialize: bool,
    pub decision_state: CognitiveDecisionState,
    pub status: CognitiveRuntimeStatus,
}

pub const MAX_EARLY_COGNITIVE_TERMINALS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EarlyTerminalReason {
    StateUnavailable,
    GenerationMismatch,
    InvalidTeacherInput,
    InvalidLearningState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlyCognitiveTerminal {
    pub identity: Option<CognitiveIdentity>,
    pub sequence: u32,
    pub source: NominationSource,
    pub reason: EarlyTerminalReason,
}

fn early_terminals(
    nominations: &[ActionNomination],
    teachers: &[TeacherIntent],
    unavailable_sources: &[NominationSource],
    identity: Option<CognitiveIdentity>,
    reason: EarlyTerminalReason,
) -> (Vec<EarlyCognitiveTerminal>, u64) {
    let total = nominations
        .len()
        .saturating_add(teachers.len())
        .saturating_add(unavailable_sources.len());
    let records = nominations
        .iter()
        .map(|nomination| nomination.source)
        .chain(teachers.iter().map(TeacherIntent::nomination_source))
        .chain(unavailable_sources.iter().copied())
        .take(MAX_EARLY_COGNITIVE_TERMINALS)
        .enumerate()
        .map(|(sequence, source)| EarlyCognitiveTerminal {
            identity,
            sequence: sequence.min(u32::MAX as usize) as u32,
            source,
            reason,
        })
        .collect();
    (
        records,
        total.saturating_sub(MAX_EARLY_COGNITIVE_TERMINALS) as u64,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CognitiveAbstentionReason {
    StateUnavailable,
    Plan(PlanAbstentionReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CognitiveFailure {
    GenerationMismatch,
    InvalidLearningState,
    InvalidTeacherInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CognitiveDecisionState {
    Decided,
    Recommended,
    Abstained(CognitiveAbstentionReason),
    Failed(CognitiveFailure),
}

use crate::engine::model_calibration::expert_memory;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitiveRuntimeCheckpoint {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "expert_memory::decode_prior"
    )]
    pub expert_prior: Option<Box<expert_memory::Prior>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "expert_memory::resources::decode"
    )]
    pub resource_history: Option<Box<expert_memory::resources::History>>,
    pub generation: GenerationId,
    pub learning: UnifiedLearningState,
    #[serde(default)]
    pub head_parity: [HeadParityEvidence; UNIFIED_HEAD_COUNT],
}

pub struct CognitiveRuntime {
    pub experts: expert_memory::Pool,
    pub resources: Box<expert_memory::resources::Bank>,
    generation: CognitiveGeneration,
    rollout: CognitiveRollout,
    heads: UnifiedHeads,
    learner: UnifiedLearner,
    learning: UnifiedLearningState,
    head_parity: [HeadParityEvidence; UNIFIED_HEAD_COUNT],
    status: CognitiveRuntimeStatus,
    current_world: Option<WorldIdentity>,
    ais_awareness: Option<AisAwareness>,
    performance_awareness: Option<PerformanceAwareness>,
    /// The latest host UX sample in this process was scored. A restored streak
    /// does not count until a new measurement arrives.
    ux_measurement_current: bool,
}

impl Clone for CognitiveRuntime {
    fn clone(&self) -> Self {
        Self {
            generation: self.generation.clone(),
            experts: self.experts.clone(),
            resources: self.resources.clone(),
            rollout: self.rollout,
            heads: self.heads.clone(),
            learner: self.learner,
            learning: self.learning.clone(),
            head_parity: self.head_parity,
            status: self.status.clone(),
            current_world: self.current_world,
            // Awareness is an observation of one accepted cycle, not durable
            // cognitive state. Transaction snapshots must not resurrect it.
            ais_awareness: None,
            performance_awareness: None,
            ux_measurement_current: self.ux_measurement_current,
        }
    }
}

/// Advisory forecasts may only lower authority of speculative nominations.
/// Native restoration, Survival, safety and verified causal actions keep their
/// prior gates; understanding never grants a nomination, creates an action or
/// produces a Gold receipt.
fn machine_uncertainty_cap(
    source: NominationSource,
    interval_width: Option<f32>,
    existing: f32,
) -> f32 {
    let Some(width) =
        interval_width.filter(|width| width.is_finite() && (0.65..=1.0).contains(width))
    else {
        return existing;
    };
    if !matches!(
        source,
        NominationSource::WorldModel
            | NominationSource::Markov
            | NominationSource::Jepa
            | NominationSource::Mpc
    ) {
        return existing;
    }
    let fraction = 0.25 * ((width - 0.65) / 0.35).clamp(0.0, 1.0);
    (existing * (1.0 - fraction)).min(existing).clamp(0.0, 1.0)
}

impl CognitiveRuntime {
    pub fn new(rollout: CognitiveRollout) -> Self {
        Self::from_generation(
            rollout,
            CognitiveGeneration::new(crate::engine::rsi::GenerationId(0), None, 1),
        )
        .expect("G0 cognitive generation must be valid")
    }

    pub fn from_generation(
        rollout: CognitiveRollout,
        generation: CognitiveGeneration,
    ) -> Result<Self, &'static str> {
        generation
            .validate()
            .map_err(|_| "invalid-cognitive-generation")?;
        generation.learning.validate()?;
        let head_parity = generation.head_parity;
        Ok(Self {
            learning: generation.learning.clone(),
            generation,
            rollout,
            heads: UnifiedHeads::new(),
            learner: UnifiedLearner,
            head_parity,
            experts: Default::default(),
            resources: Default::default(),
            status: CognitiveRuntimeStatus::default(),
            current_world: None,
            ais_awareness: None,
            performance_awareness: None,
            ux_measurement_current: false,
        })
    }

    pub fn restore(
        rollout: CognitiveRollout,
        generation: CognitiveGeneration,
        checkpoint: Option<CognitiveRuntimeCheckpoint>,
    ) -> Result<Self, &'static str> {
        let mut runtime = Self::from_generation(rollout, generation)?;
        if let Some(checkpoint) = checkpoint {
            if checkpoint.generation != runtime.generation.id {
                return Err("runtime-checkpoint-generation-mismatch");
            }
            checkpoint.learning.validate()?;
            if checkpoint
                .head_parity
                .iter()
                .any(|evidence| evidence.validate().is_err())
            {
                return Err("invalid-runtime-head-parity");
            }
            runtime.learning = checkpoint.learning;
            runtime.head_parity = checkpoint.head_parity;
            runtime.experts.restore(checkpoint.expert_prior);
            runtime.resources.restore(checkpoint.resource_history);
        }
        Ok(runtime)
    }

    /// Expire the previous authorization even when this cycle skips planning.
    pub fn begin_cycle(&mut self) {
        self.current_world = None;
        self.ais_awareness = None;
        self.performance_awareness = None;
    }

    pub fn is_current_for(&self, identity: CognitiveIdentity) -> bool {
        self.generation.id == identity.generation && self.current_world == Some(identity.world)
    }

    pub fn decide(&mut self, request: CognitiveRequest) -> CognitiveCycleOutput {
        self.begin_cycle();
        let committed_resource_history = self.learning.resource_responses.as_ref();
        let resource_history_ready = committed_resource_history.is_none()
            || self
                .resources
                .consume_committed_history(committed_resource_history);
        let CognitiveRequest {
            state,
            factors,
            mut nominations,
            teacher_intents,
            unavailable_sources,
            ais_awareness,
            performance_awareness,
            canary_eligible,
        } = request;
        let state = if resource_history_ready { state } else { None };
        self.status.nominations_seen = self.status.nominations_seen.saturating_add(
            nominations
                .len()
                .saturating_add(teacher_intents.len())
                .saturating_add(unavailable_sources.len()) as u64,
        );
        let Some(state) = state else {
            self.status.abstained = self.status.abstained.saturating_add(1);
            let (early_terminals, early_terminal_overflow) = early_terminals(
                &nominations,
                &teacher_intents,
                &unavailable_sources,
                None,
                EarlyTerminalReason::StateUnavailable,
            );
            return CognitiveCycleOutput {
                plan: None,
                retained_nominations: Vec::new(),
                early_terminals,
                early_terminal_overflow,
                may_materialize: false,
                decision_state: CognitiveDecisionState::Abstained(
                    CognitiveAbstentionReason::StateUnavailable,
                ),
                status: self.status.clone(),
            };
        };
        if state.identity.generation != self.generation.id {
            self.status.failed = self.status.failed.saturating_add(1);
            let (early_terminals, early_terminal_overflow) = early_terminals(
                &nominations,
                &teacher_intents,
                &unavailable_sources,
                Some(state.identity),
                EarlyTerminalReason::GenerationMismatch,
            );
            return CognitiveCycleOutput {
                plan: None,
                retained_nominations: Vec::new(),
                early_terminals,
                early_terminal_overflow,
                may_materialize: false,
                decision_state: CognitiveDecisionState::Failed(
                    CognitiveFailure::GenerationMismatch,
                ),
                status: self.status.clone(),
            };
        }
        if teacher_intents.len() > MAX_TEACHER_INTENTS {
            self.status.failed = self.status.failed.saturating_add(1);
            let (early_terminals, early_terminal_overflow) = early_terminals(
                &nominations,
                &teacher_intents,
                &unavailable_sources,
                Some(state.identity),
                EarlyTerminalReason::InvalidTeacherInput,
            );
            return CognitiveCycleOutput {
                plan: None,
                retained_nominations: Vec::new(),
                early_terminals,
                early_terminal_overflow,
                may_materialize: false,
                decision_state: CognitiveDecisionState::Failed(
                    CognitiveFailure::InvalidTeacherInput,
                ),
                status: self.status.clone(),
            };
        }
        let mut converted_teachers = Vec::with_capacity(teacher_intents.len());
        for teacher in &teacher_intents {
            let Ok(nomination) = teacher.clone().into_runtime_nomination(state.identity) else {
                self.status.failed = self.status.failed.saturating_add(1);
                let (early_terminals, early_terminal_overflow) = early_terminals(
                    &nominations,
                    &teacher_intents,
                    &unavailable_sources,
                    Some(state.identity),
                    EarlyTerminalReason::InvalidTeacherInput,
                );
                return CognitiveCycleOutput {
                    plan: None,
                    retained_nominations: Vec::new(),
                    early_terminals,
                    early_terminal_overflow,
                    may_materialize: false,
                    decision_state: CognitiveDecisionState::Failed(
                        CognitiveFailure::InvalidTeacherInput,
                    ),
                    status: self.status.clone(),
                };
            };
            converted_teachers.push(nomination);
        }
        nominations.extend(converted_teachers);
        let generation_cap = self.generation.action_head_authority();
        if !generation_cap.is_finite() || !(0.0..=1.0).contains(&generation_cap) {
            self.status.failed = self.status.failed.saturating_add(1);
            let (early_terminals, early_terminal_overflow) = early_terminals(
                &nominations,
                &[],
                &unavailable_sources,
                Some(state.identity),
                EarlyTerminalReason::InvalidLearningState,
            );
            return CognitiveCycleOutput {
                plan: None,
                retained_nominations: Vec::new(),
                early_terminals,
                early_terminal_overflow,
                may_materialize: false,
                decision_state: CognitiveDecisionState::Failed(
                    CognitiveFailure::InvalidLearningState,
                ),
                status: self.status.clone(),
            };
        }
        let uncertainty = state
            .machine_understanding()
            .and_then(|projection| projection.promoted_interval_width);
        if state.machine_understanding().is_some() {
            self.status.machine_understanding_seen =
                self.status.machine_understanding_seen.saturating_add(1);
        }
        let mut authorities = Vec::with_capacity(nominations.len());
        let current_pressure = state.legacy_core_signals().pressure;
        for nomination in &mut nominations {
            let (audit, learned) = self
                .learning
                .calibrate_and_authorize(nomination, current_pressure);
            self.status
                .rlcd_lookup
                .record_with_scope(audit.rlcd_lookup, audit.rlcd_scope_mismatch);
            if audit.gate_memory_capped {
                self.status.gate_memory_capped = self.status.gate_memory_capped.saturating_add(1);
            }
            if audit.rlcd_record_matched {
                self.status.rlcd_records_matched =
                    self.status.rlcd_records_matched.saturating_add(1);
            }
            if audit.rlcd_record_mature {
                self.status.rlcd_mature_records_matched =
                    self.status.rlcd_mature_records_matched.saturating_add(1);
            }
            if audit.rlcd_compiled_bounds_used {
                self.status.rlcd_compiled_bounds_reads =
                    self.status.rlcd_compiled_bounds_reads.saturating_add(1);
            }
            if audit.rlcd_legacy_ignored {
                self.status.rlcd_legacy_ignored = self.status.rlcd_legacy_ignored.saturating_add(1);
            }
            if audit.rlcd_probability_capped {
                self.status.rlcd_probability_capped =
                    self.status.rlcd_probability_capped.saturating_add(1);
            }
            if audit.rlcd_confidence_capped {
                self.status.rlcd_confidence_capped =
                    self.status.rlcd_confidence_capped.saturating_add(1);
            }
            if audit.rlcd_changed() {
                self.status.rlcd_recalibrated = self.status.rlcd_recalibrated.saturating_add(1);
            }
            let base = learned.min(generation_cap).clamp(0.0, 1.0);
            let capped = machine_uncertainty_cap(nomination.source, uncertainty, base);
            if capped < base {
                self.status.machine_understanding_demotions = self
                    .status
                    .machine_understanding_demotions
                    .saturating_add(1);
            }
            let Ok(authority) = BoundedProbability::try_new(capped) else {
                self.status.failed = self.status.failed.saturating_add(1);
                let (early_terminals, early_terminal_overflow) = early_terminals(
                    &nominations,
                    &[],
                    &unavailable_sources,
                    Some(state.identity),
                    EarlyTerminalReason::InvalidLearningState,
                );
                return CognitiveCycleOutput {
                    plan: None,
                    retained_nominations: Vec::new(),
                    early_terminals,
                    early_terminal_overflow,
                    may_materialize: false,
                    decision_state: CognitiveDecisionState::Failed(
                        CognitiveFailure::InvalidLearningState,
                    ),
                    status: self.status.clone(),
                };
            };
            authorities.push(authority);
        }
        self.ais_awareness = ais_awareness;
        self.performance_awareness = performance_awareness;
        self.current_world = Some(state.identity.world);
        let nominations_considered = nominations.len();
        let retained_nominations = nominations
            .iter()
            .take(super::unified_cognitive_heads::MAX_ACTION_NOMINATIONS)
            .cloned()
            .collect();
        let plan =
            self.heads
                .plan_with_nomination_authorities(&state, factors, nominations, &authorities);
        if !plan.terminals_account_for(nominations_considered) {
            self.status.terminal_conservation_mismatches = self
                .status
                .terminal_conservation_mismatches
                .saturating_add(1);
        }
        self.status.decisive_vetoed = self
            .status
            .decisive_vetoed
            .saturating_add(u64::from(plan.decisive_vetoed));
        self.status.nomination_capacity_dropped = self
            .status
            .nomination_capacity_dropped
            .saturating_add(u64::from(plan.nomination_capacity_dropped));
        self.status.decisions_proposed = self
            .status
            .decisions_proposed
            .saturating_add((plan.decisions.len() + plan.recommendations.len()) as u64);
        self.status.apply_selected = self
            .status
            .apply_selected
            .saturating_add(plan.decisions.len() as u64);
        self.status.recommended = self
            .status
            .recommended
            .saturating_add(plan.recommendations.len() as u64);
        self.status.unsupported_recommended = self.status.unsupported_recommended.saturating_add(
            plan.recommendations
                .iter()
                .filter(|decision| {
                    !intent_has_live_actuator_bridge(decision.source, &decision.intent)
                })
                .count() as u64,
        );
        for terminal in &plan.terminal_records {
            match terminal.reason {
                reason if reason.is_apply_floor() => {
                    self.status.recommend_below_apply_floor =
                        self.status.recommend_below_apply_floor.saturating_add(1);
                }
                PlanningTerminalReason::RecommendationNoBridge => {
                    self.status.recommend_no_bridge =
                        self.status.recommend_no_bridge.saturating_add(1);
                }
                PlanningTerminalReason::RecommendationUnsupportedFamily => {
                    self.status.recommend_unsupported_family =
                        self.status.recommend_unsupported_family.saturating_add(1);
                }
                PlanningTerminalReason::ActionBudget => {
                    self.status.recommend_action_budget =
                        self.status.recommend_action_budget.saturating_add(1);
                }
                _ => {}
            }
        }
        self.status.apply_floor_gap.saturating_add(&plan.floor_gap);
        self.status.stale_targets = self
            .status
            .stale_targets
            .saturating_add(u64::from(plan.stale_targets));
        let decision_state = match plan.outcome {
            PlanOutcome::Decided
                if plan.decisions.is_empty() && !plan.recommendations.is_empty() =>
            {
                CognitiveDecisionState::Recommended
            }
            PlanOutcome::Decided => CognitiveDecisionState::Decided,
            PlanOutcome::Abstained(reason) => {
                self.status.abstained = self.status.abstained.saturating_add(1);
                CognitiveDecisionState::Abstained(CognitiveAbstentionReason::Plan(reason))
            }
        };
        let may_materialize = matches!(self.rollout, CognitiveRollout::Active)
            || matches!(self.rollout, CognitiveRollout::Canary) && canary_eligible;
        CognitiveCycleOutput {
            plan: Some(plan),
            retained_nominations,
            early_terminals: Vec::new(),
            early_terminal_overflow: 0,
            may_materialize,
            decision_state,
            status: self.status.clone(),
        }
    }

    /// Records actions that were actually projected from typed Apply decisions.
    /// Selection alone is not materialization: unsupported actuator bridges and
    /// rollout mode must not inflate this counter.
    pub fn record_materialized(&mut self, count: usize) {
        self.status.materialized = self.status.materialized.saturating_add(count as u64);
    }

    /// A handoff with this error cannot become trainable on a later cycle.
    /// `learning-world-unavailable` stays retryable: the world may appear.
    pub fn learning_handoff_is_terminal(error: &str) -> bool {
        matches!(
            error,
            "learning-generation-mismatch"
                | "learning-world-authority-mismatch"
                | "learning-decision-id-zero"
                | "actuator learning requires materialization, admission, and execution lineage"
        )
    }

    fn validate_learning_scope(&mut self, episode: &LearningEpisode) -> Result<(), &'static str> {
        if episode.decision_id.0 == 0 {
            return Err("learning-decision-id-zero");
        }
        if episode.identity.generation != self.generation.id {
            let mut mismatch =
                self.current_world
                    .map_or_else(LearningScopeMismatch::default, |world| {
                        LearningScopeMismatch::between(
                            episode.identity,
                            CognitiveIdentity {
                                world,
                                generation: self.generation.id,
                            },
                        )
                    });
            mismatch.generation = true;
            self.status.learning_scope_rejected.record(mismatch);
            return Err("learning-generation-mismatch");
        }
        let current_world = self.current_world.ok_or("learning-world-unavailable")?;
        if !episode.identity.world.shares_authority_with(current_world) {
            self.status
                .learning_scope_rejected
                .record(LearningScopeMismatch::between(
                    episode.identity,
                    CognitiveIdentity {
                        world: current_world,
                        generation: self.generation.id,
                    },
                ));
            return Err("learning-world-authority-mismatch");
        }
        if self
            .learning
            .has_processed(self.generation.id, episode.decision_id)
        {
            return Err("duplicate-learning-episode");
        }
        Ok(())
    }

    /// Durable learning entrypoint. The trusted outcome producer must verify
    /// the exact episode against the authenticated outcome commitment; a
    /// caller-supplied unverified digest is not sufficient.
    /// On ambiguous CAS failure, recover the committed state before retrying.
    pub fn observe_durable<S: super::causal_saga_consumption::AnchorCas>(
        &mut self,
        episode: LearningEpisode,
        directory: &std::path::Path,
        store: &S,
        expected: &super::causal_saga::AuthenticatedAnchor,
        evidence: super::causal_saga::Digest,
        key: &super::causal_saga::Digest,
        response: Option<expert_memory::resources::ResponseSample>,
        verify_outcome: impl FnOnce(&LearningEpisode, &super::causal_saga::AuthenticatedAnchor) -> bool,
    ) -> Result<
        super::causal_saga::AuthenticatedAnchor,
        super::unified_learning_publication::PublicationError<S::Error>,
    > {
        use super::unified_learning_publication::PublicationError;
        self.validate_learning_scope(&episode)
            .map_err(PublicationError::Invalid)?;
        if expected.stage != super::causal_saga::SagaStage::Outcome
            || !expected.verifies(key)
            || !verify_outcome(&episode, expected)
        {
            return Err(PublicationError::Invalid(
                "learning-outcome-binding-mismatch",
            ));
        }
        let mut staged_resources = self.resources.clone();
        let resource_responses = if let Some(sample) = response {
            if !staged_resources.accepts_sample(&sample, episode.decision_id) {
                return Err(PublicationError::Invalid(
                    "resource sample lineage mismatch",
                ));
            }
            staged_resources.learn_accepted(sample.clone());
            if !self
                .resources
                .verifies_response_update(&sample, &staged_resources)
            {
                return Err(PublicationError::Invalid(
                    "resource response mathematical verification failed",
                ));
            }
            staged_resources.durable_responses()
        } else {
            None
        };
        let (update, anchor) = match self.learner.apply_durable(
            &mut self.learning,
            episode,
            directory,
            store,
            expected,
            evidence,
            key,
            resource_responses,
        ) {
            Ok(value) => value,
            Err(error) => {
                if matches!(&error, PublicationError::Invalid("actuator learning requires materialization, admission, and execution lineage")) {
                    self.status.learning_lineage_rejected =
                        self.status.learning_lineage_rejected.saturating_add(1);
                }
                return Err(error);
            }
        };
        self.resources = staged_resources;
        if update.actuator_effect.is_some() {
            self.status.effects = self.status.effects.saturating_add(1);
        }
        Ok(anchor)
    }

    /// Recover the authenticated publication before accepting another episode.
    pub fn recover_durable_learning<S: super::causal_saga_consumption::AnchorCas>(
        &mut self,
        directory: &std::path::Path,
        store: &S,
        key: &super::causal_saga::Digest,
    ) -> Result<(), super::unified_learning_publication::PublicationError<S::Error>> {
        self.learning = super::unified_learning_publication::recover_global_learning(
            directory,
            store,
            self.generation.id,
            key,
        )?;
        self.restore_committed_resource_responses();
        Ok(())
    }

    pub fn restore_committed_resource_responses(&mut self) {
        let _ = self
            .resources
            .consume_committed_history(self.learning.resource_responses.as_ref());
    }

    pub fn observe(&mut self, episode: LearningEpisode) -> Result<(), &'static str> {
        self.validate_learning_scope(&episode)?;
        let decision_id = episode.decision_id;
        let update = match self.learner.apply(&mut self.learning, episode) {
            Ok(update) => update,
            Err(
                error @ "actuator learning requires materialization, admission, and execution lineage",
            ) => {
                self.status.learning_lineage_rejected =
                    self.status.learning_lineage_rejected.saturating_add(1);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        self.learning
            .mark_processed(self.generation.id, decision_id);
        if update.actuator_effect.is_some() {
            self.status.effects = self.status.effects.saturating_add(1);
        }
        Ok(())
    }

    /// Activation is intentionally lineage-bound. A caller must persist the
    /// same bundle first; this facade refuses partial or sibling replacement.
    pub fn activate(&mut self, generation: CognitiveGeneration) -> Result<(), &'static str> {
        generation
            .validate()
            .map_err(|_| "invalid-cognitive-generation")?;
        if generation.id == self.generation.id {
            return Err("generation-already-active");
        }
        if generation.parent != Some(self.generation.id) {
            return Err("generation-parent-mismatch");
        }
        generation.learning.validate()?;
        self.learning = generation.learning.clone();
        self.head_parity = generation.head_parity;
        self.generation = generation;
        self.experts = Default::default();
        self.resources = Default::default();
        self.current_world = None;
        self.ais_awareness = None;
        self.performance_awareness = None;
        Ok(())
    }

    pub fn rollback_to(&mut self, generation: CognitiveGeneration) -> Result<(), &'static str> {
        generation
            .validate()
            .map_err(|_| "invalid-cognitive-generation")?;
        if self.generation.parent != Some(generation.id) {
            return Err("generation-rollback-target-mismatch");
        }
        generation.learning.validate()?;
        self.learning = generation.learning.clone();
        self.head_parity = generation.head_parity;
        self.generation = generation;
        self.experts = Default::default();
        self.resources = Default::default();
        self.current_world = None;
        self.ais_awareness = None;
        self.performance_awareness = None;
        Ok(())
    }

    pub fn checkpoint(&self) -> CognitiveRuntimeCheckpoint {
        CognitiveRuntimeCheckpoint {
            expert_prior: self.experts.checkpoint(),
            resource_history: self.resources.checkpoint(),
            generation: self.generation.id,
            learning: self.learning.clone(),
            head_parity: self.head_parity,
        }
    }

    pub fn generation(&self) -> &CognitiveGeneration {
        &self.generation
    }
    pub fn learning(&self) -> &UnifiedLearningState {
        &self.learning
    }
    pub fn status(&self) -> &CognitiveRuntimeStatus {
        &self.status
    }

    pub fn rlcd_summary(&self) -> RlcdMemorySummary {
        self.learning.rlcd_summary()
    }

    pub fn ais_awareness(&self) -> Option<AisAwareness> {
        self.ais_awareness
    }

    pub fn performance_awareness(&self) -> Option<PerformanceAwareness> {
        self.performance_awareness
    }

    pub fn head_statuses(&self) -> Vec<HeadStatus> {
        self.heads.statuses(&self.generation.head_absorption)
    }

    pub fn head_parity(&self, head: UnifiedHead) -> HeadParityEvidence {
        self.head_parity[head.index()]
    }

    pub fn head_parity_snapshot(&self) -> [HeadParityEvidence; UNIFIED_HEAD_COUNT] {
        self.head_parity
    }

    pub fn proposed_absorption_states(&self) -> [AbsorptionState; UNIFIED_HEAD_COUNT] {
        let mut states = self.generation.head_absorption;
        for head in UnifiedHead::ALL {
            states[head.index()] =
                next_absorption_state(states[head.index()], &self.head_parity[head.index()]);
        }
        states
    }

    pub fn record_shadow_parity(
        &mut self,
        head: UnifiedHead,
        within_tolerance: bool,
        deadline_met: bool,
        healthy_millis: u64,
    ) {
        self.head_parity[head.index()].record_shadow_case(
            within_tolerance,
            deadline_met,
            healthy_millis,
        );
    }

    /// Host UX applies to every head. Expansion stays closed until the
    /// unchanged latency minimum is a healthy streak. A regression clears it.
    pub fn record_host_ux(&mut self, regressed: bool) {
        self.ux_measurement_current = true;
        for evidence in &mut self.head_parity {
            evidence.record_scored_ux(regressed);
        }
    }

    /// The current cycle has no scored UX sample. The healthy streak stays,
    /// but promotion cannot treat that gap as a fresh measurement.
    pub fn note_host_ux_unmeasured(&mut self) {
        self.ux_measurement_current = false;
    }

    /// RSI promotion may proceed only after every head has the same healthy
    /// streak the absorption gate already requires, and this process has a
    /// current measurement. The latency minimum is not lowered here.
    pub fn ux_expansion_ready(&self) -> bool {
        self.ux_measurement_current
            && self.head_parity.iter().all(|evidence| {
                evidence.ux_scored >= crate::engine::latency_monitor::LATENCY_MIN_SAMPLES
                    && evidence.ux_healthy_streak
                        >= crate::engine::latency_monitor::LATENCY_MIN_SAMPLES
            })
    }

    pub fn record_canary_parity(
        &mut self,
        head: UnifiedHead,
        within_tolerance: bool,
        deadline_met: bool,
    ) {
        self.head_parity[head.index()].record_canary_case(within_tolerance, deadline_met);
    }

    pub fn record_oracle_unavailable(&mut self, head: UnifiedHead, abstained: bool) {
        self.head_parity[head.index()].record_oracle_unavailable(abstained);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_head_acceptance_health(
        &mut self,
        head: UnifiedHead,
        baseline_p95_ms: f32,
        candidate_p95_ms: f32,
        resource_budget_ok: bool,
        quality_budget_ok: bool,
        utility_parity: bool,
        parent_rollback_verified: bool,
    ) {
        self.head_parity[head.index()].record_acceptance_health(
            baseline_p95_ms,
            candidate_p95_ms,
            resource_budget_ok,
            quality_budget_ok,
            utility_parity,
            parent_rollback_verified,
        );
    }

    pub fn record_head_safety_violation(&mut self, head: UnifiedHead) {
        let evidence = &mut self.head_parity[head.index()];
        evidence.protected_or_identity_violations =
            evidence.protected_or_identity_violations.saturating_add(1);
    }

    pub fn record_head_rollback_failure(&mut self, head: UnifiedHead) {
        let evidence = &mut self.head_parity[head.index()];
        evidence.unhandled_rollback_failures =
            evidence.unhandled_rollback_failures.saturating_add(1);
    }

    pub fn mark_specialist_decision_independent(&mut self, head: UnifiedHead) {
        self.head_parity[head.index()].specialist_decision_required = false;
    }

    pub fn mark_specialist_hot_path_removed(&mut self, head: UnifiedHead) {
        self.head_parity[head.index()].specialist_hot_path_enabled = false;
    }
}

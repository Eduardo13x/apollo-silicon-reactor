//! Bounded runtime facade for the versioned unified cognitive model.

use serde::{Deserialize, Serialize};

use crate::engine::cognitive_contract::{ActionNomination, BoundedProbability};
use crate::engine::cognitive_generation::CognitiveGeneration;
use crate::engine::rsi::GenerationId;
use crate::engine::unified_cognitive_heads::{
    intent_has_live_actuator_bridge, next_absorption_state, AbsorptionState, ApplyFloorGap,
    HeadFactors, HeadParityEvidence, HeadStatus, PlanAbstentionReason, PlanOutcome, TeacherIntent,
    UnifiedHead, UnifiedHeads, UnifiedPlan, WithholdReason, MAX_TEACHER_INTENTS,
    UNIFIED_HEAD_COUNT,
};
use crate::engine::unified_cognitive_learning::{
    LearningEpisode, RlcdMemorySummary, UnifiedLearner, UnifiedLearningState,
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
    /// Why emitted below-floor recommendations missed Apply, plus how far.
    pub apply_floor_gap: ApplyFloorGap,
    pub abstained: u64,
    pub failed: u64,
    pub materialized: u64,
    pub effects: u64,
    pub rlcd_recalibrated: u64,
    pub gate_memory_capped: u64,
    pub rlcd_records_matched: u64,
    pub rlcd_mature_records_matched: u64,
    pub rlcd_probability_capped: u64,
    pub rlcd_confidence_capped: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CognitiveRequest {
    pub state: Option<UnifiedState>,
    pub factors: HeadFactors,
    pub nominations: Vec<ActionNomination>,
    pub teacher_intents: Vec<TeacherIntent>,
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
    pub may_materialize: bool,
    pub decision_state: CognitiveDecisionState,
    pub status: CognitiveRuntimeStatus,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitiveRuntimeCheckpoint {
    pub generation: GenerationId,
    pub learning: UnifiedLearningState,
    #[serde(default)]
    pub head_parity: [HeadParityEvidence; UNIFIED_HEAD_COUNT],
}

pub struct CognitiveRuntime {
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
}

impl Clone for CognitiveRuntime {
    fn clone(&self) -> Self {
        Self {
            generation: self.generation.clone(),
            rollout: self.rollout,
            heads: self.heads.clone(),
            learner: self.learner.clone(),
            learning: self.learning.clone(),
            head_parity: self.head_parity,
            status: self.status.clone(),
            current_world: self.current_world,
            // Awareness is an observation of one accepted cycle, not durable
            // cognitive state. Transaction snapshots must not resurrect it.
            ais_awareness: None,
            performance_awareness: None,
        }
    }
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
            status: CognitiveRuntimeStatus::default(),
            current_world: None,
            ais_awareness: None,
            performance_awareness: None,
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
        }
        Ok(runtime)
    }

    pub fn decide(&mut self, request: CognitiveRequest) -> CognitiveCycleOutput {
        let CognitiveRequest {
            state,
            factors,
            mut nominations,
            teacher_intents,
            ais_awareness,
            performance_awareness,
            canary_eligible,
        } = request;
        // Awareness is cycle-local diagnostic context. Clear it before any
        // fail-closed early return so a missing/mismatched state cannot leave a
        // stale prior-cycle diagnosis visible as current Core knowledge.
        self.ais_awareness = None;
        self.performance_awareness = None;
        self.status.nominations_seen = self
            .status
            .nominations_seen
            .saturating_add(nominations.len().saturating_add(teacher_intents.len()) as u64);
        let Some(state) = state else {
            self.status.abstained = self.status.abstained.saturating_add(1);
            return CognitiveCycleOutput {
                plan: None,
                may_materialize: false,
                decision_state: CognitiveDecisionState::Abstained(
                    CognitiveAbstentionReason::StateUnavailable,
                ),
                status: self.status.clone(),
            };
        };
        if state.identity.generation != self.generation.id {
            self.status.failed = self.status.failed.saturating_add(1);
            return CognitiveCycleOutput {
                plan: None,
                may_materialize: false,
                decision_state: CognitiveDecisionState::Failed(
                    CognitiveFailure::GenerationMismatch,
                ),
                status: self.status.clone(),
            };
        }
        if teacher_intents.len() > MAX_TEACHER_INTENTS {
            self.status.failed = self.status.failed.saturating_add(1);
            return CognitiveCycleOutput {
                plan: None,
                may_materialize: false,
                decision_state: CognitiveDecisionState::Failed(
                    CognitiveFailure::InvalidTeacherInput,
                ),
                status: self.status.clone(),
            };
        }
        for teacher in teacher_intents {
            let Ok(nomination) = teacher.into_runtime_nomination(state.identity) else {
                self.status.failed = self.status.failed.saturating_add(1);
                return CognitiveCycleOutput {
                    plan: None,
                    may_materialize: false,
                    decision_state: CognitiveDecisionState::Failed(
                        CognitiveFailure::InvalidTeacherInput,
                    ),
                    status: self.status.clone(),
                };
            };
            nominations.push(nomination);
        }
        let current_pressure = state.legacy_core_signals().pressure;
        for nomination in &mut nominations {
            let audit = self
                .learning
                .calibrate_nomination_with_audit(nomination, current_pressure);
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
        }
        let generation_cap = self.generation.action_head_authority();
        if !generation_cap.is_finite() || !(0.0..=1.0).contains(&generation_cap) {
            self.status.failed = self.status.failed.saturating_add(1);
            return CognitiveCycleOutput {
                plan: None,
                may_materialize: false,
                decision_state: CognitiveDecisionState::Failed(
                    CognitiveFailure::InvalidLearningState,
                ),
                status: self.status.clone(),
            };
        }
        let mut authorities = Vec::with_capacity(nominations.len());
        for nomination in &nominations {
            let learned = self
                .learning
                .authority_for_nomination(nomination, current_pressure);
            let capped = learned.min(generation_cap).clamp(0.0, 1.0);
            let Ok(authority) = BoundedProbability::try_new(capped) else {
                self.status.failed = self.status.failed.saturating_add(1);
                return CognitiveCycleOutput {
                    plan: None,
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
        let plan =
            self.heads
                .plan_with_nomination_authorities(&state, factors, nominations, &authorities);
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
        for decision in &plan.recommendations {
            match decision.withhold {
                Some(WithholdReason::BelowApplyFloor) => {
                    self.status.recommend_below_apply_floor =
                        self.status.recommend_below_apply_floor.saturating_add(1);
                }
                Some(WithholdReason::NoBridge) => {
                    self.status.recommend_no_bridge =
                        self.status.recommend_no_bridge.saturating_add(1);
                }
                Some(WithholdReason::UnsupportedFamily) => {
                    self.status.recommend_unsupported_family =
                        self.status.recommend_unsupported_family.saturating_add(1);
                }
                Some(WithholdReason::ActionBudget) => {
                    self.status.recommend_action_budget =
                        self.status.recommend_action_budget.saturating_add(1);
                }
                None => {}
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

    pub fn observe(&mut self, episode: LearningEpisode) -> Result<(), &'static str> {
        if episode.decision_id.0 == 0 {
            return Err("learning-decision-id-zero");
        }
        if episode.identity.generation != self.generation.id {
            return Err("learning-generation-mismatch");
        }
        let current_world = self.current_world.ok_or("learning-world-unavailable")?;
        if !episode.identity.world.shares_authority_with(current_world) {
            return Err("learning-world-authority-mismatch");
        }
        if self
            .learning
            .has_processed(self.generation.id, episode.decision_id)
        {
            return Err("duplicate-learning-episode");
        }
        let decision_id = episode.decision_id;
        let update = self.learner.apply(&mut self.learning, episode)?;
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
        self.current_world = None;
        self.ais_awareness = None;
        self.performance_awareness = None;
        Ok(())
    }

    pub fn checkpoint(&self) -> CognitiveRuntimeCheckpoint {
        CognitiveRuntimeCheckpoint {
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
        for evidence in &mut self.head_parity {
            evidence.record_scored_ux(regressed);
        }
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

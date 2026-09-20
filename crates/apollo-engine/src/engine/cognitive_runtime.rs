//! Bounded runtime facade for the versioned unified cognitive model.

use crate::engine::cognitive_contract::ActionNomination;
use crate::engine::cognitive_generation::CognitiveGeneration;
use crate::engine::decision_ledger::DecisionId;
use crate::engine::unified_cognitive_heads::{HeadFactors, UnifiedHeads, UnifiedPlan};
use crate::engine::unified_cognitive_learning::{
    LearningEpisode, UnifiedLearner, UnifiedLearningState,
};
use crate::engine::unified_cognitive_state::UnifiedState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CognitiveRollout {
    Shadow,
    Canary,
    Active,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CognitiveRuntimeStatus {
    pub nominations_seen: u64,
    pub decisions_proposed: u64,
    pub materialized: u64,
    pub effects: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CognitiveRequest {
    pub state: Option<UnifiedState>,
    pub factors: HeadFactors,
    pub nominations: Vec<ActionNomination>,
    pub canary_eligible: bool,
}

#[derive(Debug, Clone)]
pub struct CognitiveCycleOutput {
    pub plan: Option<UnifiedPlan>,
    pub status: CognitiveRuntimeStatus,
}

pub struct CognitiveRuntime {
    generation: CognitiveGeneration,
    rollout: CognitiveRollout,
    heads: UnifiedHeads,
    learner: UnifiedLearner,
    learning: UnifiedLearningState,
    status: CognitiveRuntimeStatus,
    observed_decisions: std::collections::VecDeque<DecisionId>,
}

impl CognitiveRuntime {
    pub fn new(rollout: CognitiveRollout) -> Self {
        Self {
            generation: CognitiveGeneration::new(crate::engine::rsi::GenerationId(0), None, 1),
            rollout,
            heads: UnifiedHeads::new(),
            learner: UnifiedLearner,
            learning: UnifiedLearningState::default(),
            status: CognitiveRuntimeStatus::default(),
            observed_decisions: std::collections::VecDeque::with_capacity(256),
        }
    }

    pub fn decide(&mut self, request: CognitiveRequest) -> CognitiveCycleOutput {
        self.status.nominations_seen = self
            .status
            .nominations_seen
            .saturating_add(request.nominations.len() as u64);
        let Some(state) = request.state else {
            return CognitiveCycleOutput {
                plan: None,
                status: self.status.clone(),
            };
        };
        let plan = self
            .heads
            .plan(&state, request.factors, request.nominations);
        self.status.decisions_proposed = self
            .status
            .decisions_proposed
            .saturating_add(plan.decisions.len() as u64);
        if matches!(self.rollout, CognitiveRollout::Active)
            || matches!(self.rollout, CognitiveRollout::Canary) && request.canary_eligible
        {
            self.status.materialized = self
                .status
                .materialized
                .saturating_add(plan.decisions.len() as u64);
        }
        CognitiveCycleOutput {
            plan: Some(plan),
            status: self.status.clone(),
        }
    }

    pub fn observe(&mut self, episode: LearningEpisode) -> Result<(), &'static str> {
        if episode.identity.generation != self.generation.id {
            return Err("learning-generation-mismatch");
        }
        if self.observed_decisions.contains(&episode.decision_id) {
            return Err("duplicate-learning-episode");
        }
        let decision_id = episode.decision_id;
        let update = self.learner.apply(&mut self.learning, episode)?;
        if self.observed_decisions.len() == 256 {
            self.observed_decisions.pop_front();
        }
        self.observed_decisions.push_back(decision_id);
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
        self.learning = generation.learning.clone();
        self.generation = generation;
        Ok(())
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
}

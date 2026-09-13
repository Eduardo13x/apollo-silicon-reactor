//! Shadow-only, bounded self-improvement proposals.
//!
//! This module intentionally cannot reach an actuator, policy store, learned
//! state, evidence promotion, or AIS. It turns normalized observations into a
//! small advisory backlog and evaluates supplied replay episodes.

use serde::{Deserialize, Serialize};

const MAX_CANDIDATES: usize = 32;
const MAX_STALENESS: u8 = 2;
const MIN_OPTIONAL_COST_MS: f64 = 4.0;
const NEGATIVE_VALUE: f64 = -0.01;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FoundryAuthority {
    Shadow,
}

impl Default for FoundryAuthority {
    fn default() -> Self {
        Self::Shadow
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImprovementFamily {
    OptionalCadence,
    ComputeRouting,
    ExplorationRate,
    ReasoningBudget,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FoundryObservation {
    pub cycle: u64,
    pub capability_revision: u64,
    pub continuity_allows_optional_work: bool,
    pub optional_cost_ms: f64,
    pub realized_value: f64,
    pub staleness: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImprovementCandidate {
    pub id: u64,
    pub family: ImprovementFamily,
    /// A normalized advisory delta, not an executable setting.
    pub proposed_delta: f64,
    pub created_cycle: u64,
    pub capability_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReplayEpisode {
    pub cycle: u64,
    pub safe: bool,
    pub user_latency_ms: f64,
    pub optional_cost_ms: f64,
    pub realized_value: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReplayVerdict {
    InsufficientEvidence,
    Rejected,
    AdvisoryValidated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FoundryStatus {
    pub authority: FoundryAuthority,
    pub candidates: usize,
    pub latest_family: Option<ImprovementFamily>,
    pub rejected_observations: u64,
    pub blocked_observations: u64,
    pub applied: bool,
}

impl Default for FoundryStatus {
    fn default() -> Self {
        Self {
            authority: FoundryAuthority::Shadow,
            candidates: 0,
            latest_family: None,
            rejected_observations: 0,
            blocked_observations: 0,
            applied: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct SelfImprovementFoundry {
    candidates: Vec<ImprovementCandidate>,
    rejected_observations: u64,
    blocked_observations: u64,
}

impl SelfImprovementFoundry {
    /// Unsafe or stale inputs are refused; blocked continuity is never relaxed.
    pub fn observe(&mut self, observation: FoundryObservation) -> FoundryStatus {
        if !observation.optional_cost_ms.is_finite() || !observation.realized_value.is_finite() {
            self.rejected_observations = self.rejected_observations.saturating_add(1);
            return self.status();
        }
        if !observation.continuity_allows_optional_work || observation.staleness > MAX_STALENESS {
            self.blocked_observations = self.blocked_observations.saturating_add(1);
            return self.status();
        }
        if observation.optional_cost_ms < MIN_OPTIONAL_COST_MS
            || observation.realized_value > NEGATIVE_VALUE
        {
            return self.status();
        }
        let candidate = ImprovementCandidate {
            id: candidate_id(observation),
            family: ImprovementFamily::OptionalCadence,
            proposed_delta: -0.10,
            created_cycle: observation.cycle,
            capability_revision: observation.capability_revision,
        };
        if !self
            .candidates
            .iter()
            .any(|existing| existing.id == candidate.id)
        {
            if self.candidates.len() == MAX_CANDIDATES {
                self.candidates.remove(0);
            }
            self.candidates.push(candidate);
        }
        self.status()
    }

    /// Pure replay comparison: safety first, then latency and optional cost.
    pub fn evaluate_replay(
        &self,
        candidate: &ImprovementCandidate,
        episodes: &[ReplayEpisode],
    ) -> ReplayVerdict {
        if !self.candidates.iter().any(|known| known.id == candidate.id) || episodes.len() < 4 {
            return ReplayVerdict::InsufficientEvidence;
        }
        let mut baseline = 0.0;
        let mut proposal = 0.0;
        for episode in episodes {
            if !episode.safe
                || !episode.user_latency_ms.is_finite()
                || !episode.optional_cost_ms.is_finite()
                || !episode.realized_value.is_finite()
            {
                return ReplayVerdict::Rejected;
            }
            baseline += episode.realized_value - episode.user_latency_ms * 0.001;
            proposal += episode.realized_value
                - episode.optional_cost_ms * (1.0 + candidate.proposed_delta) * 0.01
                - episode.user_latency_ms * 0.001;
        }
        if proposal > baseline + 0.001 {
            ReplayVerdict::AdvisoryValidated
        } else {
            ReplayVerdict::Rejected
        }
    }

    pub fn candidates(&self) -> &[ImprovementCandidate] {
        &self.candidates
    }

    pub fn status(&self) -> FoundryStatus {
        FoundryStatus {
            authority: FoundryAuthority::Shadow,
            candidates: self.candidates.len(),
            latest_family: self.candidates.last().map(|candidate| candidate.family),
            rejected_observations: self.rejected_observations,
            blocked_observations: self.blocked_observations,
            applied: false,
        }
    }
}

fn candidate_id(observation: FoundryObservation) -> u64 {
    observation.cycle.rotate_left(17)
        ^ observation.capability_revision.rotate_left(3)
        ^ observation.optional_cost_ms.to_bits()
        ^ observation.realized_value.to_bits().rotate_left(29)
}

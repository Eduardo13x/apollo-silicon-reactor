//! Canonical, bounded learning records derived from closed ledger episodes.

use serde::{Deserialize, Serialize};

use crate::engine::cognitive_contract::{BoundedSupportSet, CognitiveIdentity, UnifiedIntent};
use crate::engine::credit_assignment::AttributionConfidence;
use crate::engine::decision_ledger::{DecisionLifecycle, ResolvedDecisionEpisode};
use crate::engine::telemetry_medallion::{EvidenceProvenance, EvidenceTier};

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
    pub evidence: BoundedSupportSet,
    pub tier: EvidenceTier,
    pub attribution: AttributionQuality,
    pub effect: Option<MeasuredEffect>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasuredEffect {
    pub utility_delta: f32,
    pub confidence: f32,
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
        let gate = match resolved.lifecycle {
            DecisionLifecycle::Blocked => GateOutcome::Blocked,
            DecisionLifecycle::Rejected => GateOutcome::Rejected,
            DecisionLifecycle::Vetoed => GateOutcome::Vetoed,
            DecisionLifecycle::Expired => GateOutcome::Expired,
            DecisionLifecycle::Failed => GateOutcome::Failed,
            DecisionLifecycle::Reverted => GateOutcome::Reverted,
            DecisionLifecycle::NoOp => GateOutcome::NoOp,
            _ => GateOutcome::Admitted,
        };
        // A successful syscall is not an empirical effect. Gold needs the
        // locally observed window *and* a causal attribution for that window.
        let local = resolved.authority_eligible
            && resolved
                .envelope
                .observed_outcome
                .as_ref()
                .is_some_and(|outcome| {
                    outcome.provenance() == EvidenceProvenance::ObservedLocal
                        && outcome.tier() == EvidenceTier::Gold
                })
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
        Ok(Self {
            identity,
            decision_id: resolved.id,
            proposed,
            gate,
            evidence,
            tier: if local {
                EvidenceTier::Gold
            } else {
                EvidenceTier::Bronze
            },
            attribution: if local {
                AttributionQuality::Local
            } else {
                AttributionQuality::ImportedOrUnknown
            },
            effect: local.then(|| {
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
        })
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
}

impl Default for UnifiedLearningState {
    fn default() -> Self {
        Self {
            action_authority: 0.5,
            representation_observations: 0,
        }
    }
}

impl UnifiedLearningState {
    pub fn action_authority(&self) -> f32 {
        self.action_authority
    }

    pub fn representation_observations(&self) -> u64 {
        self.representation_observations
    }
}

#[derive(Default)]
pub struct UnifiedLearner;
impl UnifiedLearner {
    pub fn close(&self, episode: LearningEpisode) -> Result<HeadUpdate, &'static str> {
        let gate_context = match episode.gate {
            GateOutcome::Admitted => None,
            other => Some(other),
        };
        Ok(HeadUpdate {
            gate_context,
            actuator_effect: (episode.attribution == AttributionQuality::Local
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
                || !effect.confidence.is_finite()
                || !(0.0..=1.0).contains(&effect.confidence)
            {
                return Err("measured effect is invalid");
            }
            update.authority_delta =
                (effect.utility_delta * effect.confidence * 0.05).clamp(-0.05, 0.05);
        }
        // Commit only after all validation above: partial head updates are forbidden.
        let mut next = state.clone();
        if update.actuator_effect.is_some() {
            next.action_authority =
                (next.action_authority + update.authority_delta).clamp(0.0, 1.0);
        } else if episode.tier == EvidenceTier::Bronze {
            next.representation_observations = next.representation_observations.saturating_add(1);
        }
        *state = next;
        Ok(update)
    }
}

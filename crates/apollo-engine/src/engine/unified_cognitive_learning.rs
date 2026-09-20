//! Canonical, bounded learning records derived from closed ledger episodes.

use crate::engine::cognitive_contract::{BoundedSupportSet, CognitiveIdentity, UnifiedIntent};
use crate::engine::decision_ledger::{DecisionLifecycle, ResolvedDecisionEpisode};
use crate::engine::telemetry_medallion::EvidenceTier;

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
        let local = resolved.authority_eligible;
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
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeadUpdate {
    pub gate_context: Option<GateOutcome>,
    pub actuator_effect: Option<f32>,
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
                .then_some(0.0),
        })
    }
}

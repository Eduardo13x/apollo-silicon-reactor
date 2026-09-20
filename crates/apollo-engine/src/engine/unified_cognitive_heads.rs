//! Bounded heads and the single planner for Apollo's typed cognitive model.
//!
//! Specialist engines contribute correlated teacher signals. They cannot
//! choose an actuator: this module resolves support once per causal group,
//! applies uncertainty, and emits a small deterministic plan.

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::cognitive_contract::{
    ActionNomination, BoundedProbability, BoundedSupportSet, EvidenceOrigin, ExpertId,
    IntentSemanticKey, UnifiedIntent,
};
use crate::engine::unified_cognitive_state::UnifiedState;

pub const MAX_TEACHER_SIGNALS: usize = 64;
pub const MAX_SOFT_ACTIONS_PER_CYCLE: usize = 2;
pub const MAX_DISRUPTIVE_ACTIONS_PER_CYCLE: usize = 1;
const DECISIVE_VETO_THRESHOLD: f32 = 0.80;
const ABSTAIN_UNCERTAINTY: f32 = 0.90;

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

    pub fn try_new(signals: Vec<TeacherSignal>) -> Result<Self, &'static str> {
        if signals.len() > MAX_TEACHER_SIGNALS {
            return Err("teacher signal capacity exceeded");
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadMode {
    Shadow,
    Active,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadStatus {
    pub name: &'static str,
    pub mode: HeadMode,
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

    pub fn statuses(&self) -> Vec<HeadStatus> {
        vec![
            HeadStatus {
                name: "representation",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::Jepa],
            },
            HeadStatus {
                name: "dynamics",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::WorldModel],
            },
            HeadStatus {
                name: "temporal",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::Markov],
            },
            HeadStatus {
                name: "belief",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::Nars],
            },
            HeadStatus {
                name: "causal",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::Causal],
            },
            HeadStatus {
                name: "value",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::LearnedPolicy],
            },
            HeadStatus {
                name: "planner",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::Mpc],
            },
            HeadStatus {
                name: "survival",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::Survival],
            },
            HeadStatus {
                name: "meta",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::DeterministicOracle],
            },
            HeadStatus {
                name: "action",
                mode: HeadMode::Shadow,
                absorbed_teachers: &[ExpertId::Native, ExpertId::Companion],
            },
        ]
    }

    pub fn plan(
        &self,
        state: &UnifiedState,
        factors: HeadFactors,
        nominations: Vec<ActionNomination>,
    ) -> UnifiedPlan {
        let support = factors.support();
        if factors.has_decisive_veto() {
            return UnifiedPlan {
                identity: state.identity,
                decisions: Vec::new(),
                support,
                rejections: vec![PlanRejection::DecisiveVeto],
            };
        }

        let mut rejections = Vec::new();
        let mut keys = BTreeSet::new();
        let mut candidates = Vec::new();
        for nomination in nominations {
            if !nomination.identity.is_current_for(state.identity) {
                rejections.push(PlanRejection::StaleIdentity);
                continue;
            }
            let semantic = semantic_sort_key(&nomination.intent.semantic_key());
            if !keys.insert(semantic) {
                rejections.push(PlanRejection::DuplicateIntent);
                continue;
            }
            let uncertainty = nomination
                .uncertainty
                .get()
                .max(relevant_uncertainty(&nomination.intent, state));
            if uncertainty >= ABSTAIN_UNCERTAINTY {
                rejections.push(PlanRejection::UncertainContext);
                continue;
            }
            candidates.push(PlannedCandidate {
                sort_key: semantic_sort_key(&nomination.intent.semantic_key()),
                uncertainty,
                nomination,
            });
        }
        candidates.sort_by(|left, right| {
            left.uncertainty
                .partial_cmp(&right.uncertainty)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.sort_key.cmp(&right.sort_key))
        });

        let disruptive: Vec<_> = candidates
            .iter()
            .filter(|candidate| is_disruptive(&candidate.nomination.intent))
            .take(MAX_DISRUPTIVE_ACTIONS_PER_CYCLE)
            .collect();
        let selected: Vec<_> = if disruptive.is_empty() {
            candidates
                .iter()
                .filter(|candidate| !is_disruptive(&candidate.nomination.intent))
                .take(MAX_SOFT_ACTIONS_PER_CYCLE)
                .collect()
        } else {
            disruptive
        };
        if selected.len() < candidates.len() {
            rejections.push(PlanRejection::ActionBudget);
        }

        UnifiedPlan {
            identity: state.identity,
            decisions: selected
                .into_iter()
                .map(|candidate| UnifiedDecision {
                    intent: candidate.nomination.intent.clone(),
                    source: candidate.nomination.source,
                    expected: candidate.nomination.expected.clone(),
                    support: support.clone(),
                    uncertainty: BoundedProbability::try_new(candidate.uncertainty)
                        .expect("bounded uncertainty"),
                })
                .collect(),
            support,
            rejections,
        }
    }
}

struct PlannedCandidate {
    sort_key: String,
    uncertainty: f32,
    nomination: ActionNomination,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanRejection {
    StaleIdentity,
    DuplicateIntent,
    DecisiveVeto,
    UncertainContext,
    ActionBudget,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedDecision {
    pub intent: UnifiedIntent,
    pub source: crate::engine::cognitive_contract::NominationSource,
    pub expected: crate::engine::cognitive_contract::ExpectedOutcome,
    pub support: BoundedSupportSet,
    pub uncertainty: BoundedProbability,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedPlan {
    pub identity: crate::engine::cognitive_contract::CognitiveIdentity,
    pub decisions: Vec<UnifiedDecision>,
    pub support: BoundedSupportSet,
    pub rejections: Vec<PlanRejection>,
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

//! Inert, typed personal-strategy drafts derived from consent-filtered advice.
//!
//! A routine here is a *proposal for a strategy*, not executable automation.
//! No OS handle, callable step, user-data connector or root capability crosses
//! this module. The per-user broker owns preview tokens and revocation.

use serde::{Deserialize, Serialize};

use super::personal_behavior::{
    AdviceBasis, BehaviorAdvice, ExperimentSuggestion, Imitation, WorkContext, WorkStrategy,
    WorkTask,
};

pub const ROUTINE_SCHEMA_VERSION: u16 = 1;
pub const MAX_ROUTINE_STEPS: usize = 8;

/// Closed fictional fixtures. None of these variants can refer to real app,
/// file, process or hardware state; they have no actuation adapter or handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyntheticFixture {
    Nominal,
    MissingEvidence,
    BlockedPrerequisite,
    ForcedStepFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyntheticReplayStatus {
    ShadowCompleted,
    ShadowRejected,
    ShadowCancelled,
    ShadowBudgetExceeded,
    InsufficientEvidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyntheticStepStatus {
    WouldConsider,
    Blocked,
    Failed,
    Cancelled,
    BudgetExceeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyntheticStepReason {
    SyntheticAssumptionOnly,
    EvidenceAbsent,
    SyntheticPrerequisiteBlocked,
    SyntheticStepFailure,
    ExplicitCancellation,
    SyntheticBudgetExhausted,
}

/// Closed *fictional* world. This is not an observation of an OS, app or
/// human, and none of its counters is a measured effect or outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShadowWorldState {
    pub revision: u8,
    pub hypothetical_imitation_checks: u8,
    pub hypothetical_hypotheses: u8,
    pub evidence_available: bool,
    pub prerequisite_ready: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShadowStateTransition {
    ConsideredImitation,
    ConsideredAlternative,
    NoChange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShadowWorldTrace {
    pub kind: &'static str,
    pub origin: &'static str,
    pub initial: ShadowWorldState,
    pub final_state: ShadowWorldState,
    pub transitions_applied: u8,
    pub real_environment_observed: bool,
    pub user_outcome_observed: bool,
    pub external_effects: bool,
}

/// This adapter is private, sealed and pure. No trait with a callback, handle,
/// path or OS action crosses the boundary. The only possible mutation is of
/// these bounded scalar counters in this stack-local fictional snapshot.
struct ClosedSyntheticWorld {
    state: ShadowWorldState,
    initial: ShadowWorldState,
    transitions: u8,
}

impl ClosedSyntheticWorld {
    fn for_fixture(fixture: SyntheticFixture) -> Self {
        let initial = ShadowWorldState {
            revision: 0,
            hypothetical_imitation_checks: 0,
            hypothetical_hypotheses: 0,
            evidence_available: fixture != SyntheticFixture::MissingEvidence,
            prerequisite_ready: fixture != SyntheticFixture::BlockedPrerequisite,
        };
        Self {
            state: initial.clone(),
            initial,
            transitions: 0,
        }
    }

    fn apply_consideration(&mut self, step: &RoutineStep) -> ShadowStateTransition {
        // The caller applies transitions only for an already accepted
        // hypothetical `would-consider` step. This is not an actuator.
        debug_assert!(self.transitions < MAX_ROUTINE_STEPS as u8);
        self.transitions += 1;
        self.state.revision += 1;
        match step.kind {
            RoutineStepKind::Imitation => {
                self.state.hypothetical_imitation_checks += 1;
                ShadowStateTransition::ConsideredImitation
            }
            RoutineStepKind::AlternativeHypothesis => {
                self.state.hypothetical_hypotheses += 1;
                ShadowStateTransition::ConsideredAlternative
            }
        }
    }

    fn trace(&self) -> ShadowWorldTrace {
        ShadowWorldTrace {
            kind: "closed-memory-only",
            origin: "fictional-preset",
            initial: self.initial.clone(),
            final_state: self.state.clone(),
            transitions_applied: self.transitions,
            real_environment_observed: false,
            user_outcome_observed: false,
            external_effects: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SyntheticStepReceipt {
    pub index: u8,
    pub strategy: WorkStrategy,
    pub kind: RoutineStepKind,
    pub status: SyntheticStepStatus,
    pub reason: SyntheticStepReason,
    pub synthetic: bool,
    pub shadow_transition: ShadowStateTransition,
    pub shadow_before: ShadowWorldState,
    pub shadow_after: ShadowWorldState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SyntheticReplayResult {
    pub mode: &'static str,
    pub fixture: SyntheticFixture,
    pub budget_steps: u8,
    pub status: SyntheticReplayStatus,
    pub steps_considered: u8,
    pub synthetic_step_receipts: Vec<SyntheticStepReceipt>,
    pub shadow_world: ShadowWorldTrace,
    pub synthetic_fixture_replayed: bool,
    pub environment_simulated: bool,
    pub execution_enabled: bool,
    pub real_action_receipt: bool,
    pub gold_evidence: bool,
    pub causal_proof: bool,
    pub observed_outcome: Option<()>,
    pub utility_estimate: Option<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntheticReplayError {
    InvalidParameters,
    InvalidDraft,
}

/// A pure, closed synthetic-fixture rehearsal. No callback, I/O trait, actor,
/// dynamic plugin, shell or OS capability is accepted, so the only possible
/// effect is constructing the bounded in-memory result.
pub fn replay_synthetic_fixture(
    draft: &RoutineDraft,
    fixture: SyntheticFixture,
    budget_steps: u8,
    cancel_before_step: Option<u8>,
) -> Result<SyntheticReplayResult, SyntheticReplayError> {
    if budget_steps == 0
        || budget_steps as usize > MAX_ROUTINE_STEPS
        || cancel_before_step.is_some_and(|step| step == 0 || step as usize > MAX_ROUTINE_STEPS)
    {
        return Err(SyntheticReplayError::InvalidParameters);
    }
    // Absence of advice is not a malformed draft, but only for the current
    // schema and when no conflicting advisory metadata is present. Otherwise
    // `available()` alone would bypass schema and consistency validation.
    if draft.schema_version != ROUTINE_SCHEMA_VERSION
        || (!draft.available() && (draft.imitation.is_some() || draft.alternative.is_some()))
        || (draft.available() && !draft.structurally_valid())
    {
        return Err(SyntheticReplayError::InvalidDraft);
    }

    let mut world = ClosedSyntheticWorld::for_fixture(fixture);
    let mut result = SyntheticReplayResult {
        mode: "synthetic-fixture-only",
        fixture,
        budget_steps,
        status: SyntheticReplayStatus::InsufficientEvidence,
        steps_considered: 0,
        synthetic_step_receipts: Vec::with_capacity(draft.typed_steps.len()),
        shadow_world: world.trace(),
        synthetic_fixture_replayed: draft.available(),
        environment_simulated: false,
        execution_enabled: false,
        real_action_receipt: false,
        gold_evidence: false,
        causal_proof: false,
        observed_outcome: None,
        utility_estimate: None,
    };
    if !draft.available() {
        return Ok(result);
    }
    result.status = SyntheticReplayStatus::ShadowCompleted;
    for step in &draft.typed_steps {
        let early_stop = if cancel_before_step == Some(step.index) {
            Some((
                SyntheticReplayStatus::ShadowCancelled,
                SyntheticStepStatus::Cancelled,
                SyntheticStepReason::ExplicitCancellation,
            ))
        } else if result.steps_considered >= budget_steps {
            Some((
                SyntheticReplayStatus::ShadowBudgetExceeded,
                SyntheticStepStatus::BudgetExceeded,
                SyntheticStepReason::SyntheticBudgetExhausted,
            ))
        } else {
            None
        };
        if let Some((status, step_status, reason)) = early_stop {
            result.status = status;
            let before = world.state.clone();
            result.synthetic_step_receipts.push(SyntheticStepReceipt {
                index: step.index,
                strategy: step.strategy,
                kind: step.kind,
                status: step_status,
                reason,
                synthetic: true,
                shadow_transition: ShadowStateTransition::NoChange,
                shadow_before: before.clone(),
                shadow_after: before,
            });
            break;
        }
        // Increment only after cancellation/budget preflight. This is a
        // hypothetical consideration count, never a real action receipt.
        result.steps_considered += 1;
        let (status, reason, stop) = match fixture {
            SyntheticFixture::MissingEvidence if step.evidence_ids.is_empty() => (
                SyntheticStepStatus::Blocked,
                SyntheticStepReason::EvidenceAbsent,
                true,
            ),
            SyntheticFixture::BlockedPrerequisite if step.index == 1 => (
                SyntheticStepStatus::Blocked,
                SyntheticStepReason::SyntheticPrerequisiteBlocked,
                true,
            ),
            SyntheticFixture::ForcedStepFailure if step.index == 1 => (
                SyntheticStepStatus::Failed,
                SyntheticStepReason::SyntheticStepFailure,
                true,
            ),
            _ => (
                SyntheticStepStatus::WouldConsider,
                SyntheticStepReason::SyntheticAssumptionOnly,
                false,
            ),
        };
        let before = world.state.clone();
        let transition = if status == SyntheticStepStatus::WouldConsider {
            world.apply_consideration(step)
        } else {
            ShadowStateTransition::NoChange
        };
        result.synthetic_step_receipts.push(SyntheticStepReceipt {
            index: step.index,
            strategy: step.strategy,
            kind: step.kind,
            status,
            reason,
            synthetic: true,
            shadow_transition: transition,
            shadow_before: before,
            shadow_after: world.state.clone(),
        });
        if stop {
            result.status = SyntheticReplayStatus::ShadowRejected;
            break;
        }
    }
    result.shadow_world = world.trace();
    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoutineStepKind {
    Imitation,
    AlternativeHypothesis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoutineBasis {
    Demonstrated,
    ExplicitPreference,
    FavorableUserFeedback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutineStep {
    pub index: u8,
    pub kind: RoutineStepKind,
    pub strategy: WorkStrategy,
    pub basis: RoutineBasis,
    pub evidence_ids: Vec<u64>,
    /// The declared source of these IDs is a typed user-supplied example,
    /// never a verified capture from an external application.
    pub evidence_provenance: &'static str,
    pub estimated_effect: &'static str,
    pub execution_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutineDraft {
    pub schema_version: u16,
    pub task: WorkTask,
    pub context: WorkContext,
    pub typed_steps: Vec<RoutineStep>,
    pub imitation: Option<Imitation>,
    pub alternative: Option<ExperimentSuggestion>,
}

impl RoutineDraft {
    /// `BehaviorAdvice` is already filtered by the owner's current Recommend
    /// grants. Never create a pseudo-step from absent evidence.
    pub fn from_advice(advice: BehaviorAdvice) -> Self {
        let mut typed_steps = Vec::with_capacity(2);
        if let Some(imitation) = &advice.imitation {
            typed_steps.push(RoutineStep {
                index: 1,
                kind: RoutineStepKind::Imitation,
                strategy: imitation.strategy,
                basis: match imitation.basis {
                    AdviceBasis::Demonstrated => RoutineBasis::Demonstrated,
                    AdviceBasis::ExplicitPreference => RoutineBasis::ExplicitPreference,
                },
                evidence_ids: imitation.evidence_ids.clone(),
                evidence_provenance: "user-supplied-typed-example",
                estimated_effect: "unknown",
                execution_available: false,
            });
        }
        if let Some(alternative) = &advice.experiment {
            if !typed_steps
                .iter()
                .any(|step| step.strategy == alternative.strategy)
            {
                typed_steps.push(RoutineStep {
                    index: typed_steps.len() as u8 + 1,
                    kind: RoutineStepKind::AlternativeHypothesis,
                    strategy: alternative.strategy,
                    basis: RoutineBasis::FavorableUserFeedback,
                    evidence_ids: alternative.evidence_ids.clone(),
                    evidence_provenance: "user-supplied-typed-example",
                    estimated_effect: "unknown",
                    execution_available: false,
                });
            }
        }
        // The current behavior model exposes at most two candidates. Keep a
        // hard cap even if future models widen the advisory candidate pool.
        typed_steps.truncate(MAX_ROUTINE_STEPS);
        Self {
            schema_version: ROUTINE_SCHEMA_VERSION,
            task: advice.task,
            context: advice.context,
            typed_steps,
            imitation: advice.imitation,
            alternative: advice.experiment,
        }
    }

    pub fn available(&self) -> bool {
        !self.typed_steps.is_empty()
    }

    pub fn strategies(&self) -> Vec<WorkStrategy> {
        self.typed_steps.iter().map(|step| step.strategy).collect()
    }

    /// This checks only the integrity of the typed *draft*, not the machine,
    /// the safety of executing a proposed action, or any claimed benefit.
    pub fn structurally_valid(&self) -> bool {
        self.schema_version == ROUTINE_SCHEMA_VERSION
            && self.available()
            && self.typed_steps.len() <= MAX_ROUTINE_STEPS
            && self.typed_steps.iter().enumerate().all(|(i, step)| {
                step.index as usize == i + 1
                    && !step.execution_available
                    && step.estimated_effect == "unknown"
                    && step.evidence_ids.len() <= 8
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::personal_behavior::BehaviorAdvice;

    #[test]
    fn no_observed_strategy_cannot_be_fabricated_as_routine() {
        let draft = RoutineDraft::from_advice(BehaviorAdvice {
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            imitation: None,
            experiment: None,
            insufficient_evidence: true,
        });
        assert!(!draft.available());
        assert!(!draft.structurally_valid());
    }

    #[test]
    fn demonstrated_and_hypothesis_steps_preserve_evidence_without_authority() {
        let draft = RoutineDraft::from_advice(BehaviorAdvice {
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            imitation: Some(Imitation {
                strategy: WorkStrategy::GatherEvidence,
                basis: AdviceBasis::Demonstrated,
                demonstrations: 2,
                helpful_feedback: 1,
                unhelpful_feedback: 0,
                evidence_ids: vec![10, 11],
            }),
            experiment: Some(ExperimentSuggestion {
                strategy: WorkStrategy::Prototype,
                favorable_feedback: 2,
                evidence_ids: vec![15, 16],
                hypothesis_only: true,
            }),
            insufficient_evidence: false,
        });
        assert!(draft.structurally_valid());
        assert_eq!(draft.typed_steps.len(), 2);
        assert_eq!(draft.typed_steps[0].kind, RoutineStepKind::Imitation);
        assert_eq!(draft.typed_steps[0].evidence_ids, [10, 11]);
        assert_eq!(
            draft.typed_steps[1].kind,
            RoutineStepKind::AlternativeHypothesis
        );
        assert_eq!(
            draft.typed_steps[1].basis,
            RoutineBasis::FavorableUserFeedback
        );
        assert!(draft
            .typed_steps
            .iter()
            .all(|step| !step.execution_available));
        assert!(draft
            .typed_steps
            .iter()
            .all(|step| step.estimated_effect == "unknown"));
    }

    fn synthetic_test_draft() -> RoutineDraft {
        RoutineDraft::from_advice(BehaviorAdvice {
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            imitation: Some(Imitation {
                strategy: WorkStrategy::GatherEvidence,
                basis: AdviceBasis::Demonstrated,
                demonstrations: 1,
                helpful_feedback: 1,
                unhelpful_feedback: 0,
                evidence_ids: vec![1],
            }),
            experiment: Some(ExperimentSuggestion {
                strategy: WorkStrategy::Prototype,
                favorable_feedback: 2,
                evidence_ids: vec![2, 3],
                hypothesis_only: true,
            }),
            insufficient_evidence: false,
        })
    }

    #[test]
    fn s02_nominal_replay_is_deterministic_inert_and_preserves_step_lineage() {
        let draft = synthetic_test_draft();
        let first = replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 2, None).unwrap();
        let second = replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 2, None).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.status, SyntheticReplayStatus::ShadowCompleted);
        assert_eq!(first.steps_considered, 2);
        assert_eq!(first.synthetic_step_receipts.len(), 2);
        assert_eq!(first.synthetic_step_receipts[0].index, 1);
        assert_eq!(
            first.synthetic_step_receipts[1].kind,
            RoutineStepKind::AlternativeHypothesis
        );
        assert!(first
            .synthetic_step_receipts
            .iter()
            .all(|step| { step.synthetic && step.status == SyntheticStepStatus::WouldConsider }));
        assert_eq!(first.mode, "synthetic-fixture-only");
        assert!(first.synthetic_fixture_replayed);
        assert!(!first.environment_simulated);
        assert!(!first.execution_enabled);
        assert!(!first.real_action_receipt);
        assert!(!first.gold_evidence);
        assert!(!first.causal_proof);
        assert_eq!(first.observed_outcome, None);
        assert_eq!(first.utility_estimate, None);
    }

    #[test]
    fn s03_synthetic_prerequisite_failure_and_missing_evidence_stop_early() {
        let draft = synthetic_test_draft();
        for (fixture, receipt_status, reason) in [
            (
                SyntheticFixture::BlockedPrerequisite,
                SyntheticStepStatus::Blocked,
                SyntheticStepReason::SyntheticPrerequisiteBlocked,
            ),
            (
                SyntheticFixture::ForcedStepFailure,
                SyntheticStepStatus::Failed,
                SyntheticStepReason::SyntheticStepFailure,
            ),
        ] {
            let report = replay_synthetic_fixture(&draft, fixture, 8, None).unwrap();
            assert_eq!(report.status, SyntheticReplayStatus::ShadowRejected);
            assert_eq!(report.steps_considered, 1);
            assert_eq!(report.synthetic_step_receipts.len(), 1);
            assert_eq!(report.synthetic_step_receipts[0].status, receipt_status);
            assert_eq!(report.synthetic_step_receipts[0].reason, reason);
        }
        let mut no_evidence = draft.clone();
        no_evidence.typed_steps[0].evidence_ids.clear();
        no_evidence.typed_steps[0].basis = RoutineBasis::ExplicitPreference;
        let missing =
            replay_synthetic_fixture(&no_evidence, SyntheticFixture::MissingEvidence, 8, None)
                .unwrap();
        assert_eq!(missing.status, SyntheticReplayStatus::ShadowRejected);
        assert_eq!(
            missing.synthetic_step_receipts[0].reason,
            SyntheticStepReason::EvidenceAbsent
        );
        let evidenced =
            replay_synthetic_fixture(&draft, SyntheticFixture::MissingEvidence, 8, None).unwrap();
        assert_eq!(evidenced.status, SyntheticReplayStatus::ShadowCompleted);
    }

    #[test]
    fn s04_cancel_preflight_and_budget_stop_before_hypothetical_next_step() {
        let draft = synthetic_test_draft();
        let immediately =
            replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 2, Some(1)).unwrap();
        assert_eq!(immediately.status, SyntheticReplayStatus::ShadowCancelled);
        assert_eq!(immediately.steps_considered, 0);
        assert_eq!(immediately.synthetic_step_receipts.len(), 1);
        assert_eq!(
            immediately.synthetic_step_receipts[0].status,
            SyntheticStepStatus::Cancelled
        );
        let later =
            replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 2, Some(2)).unwrap();
        assert_eq!(later.steps_considered, 1);
        assert_eq!(later.status, SyntheticReplayStatus::ShadowCancelled);
        assert_eq!(
            later.synthetic_step_receipts[1].reason,
            SyntheticStepReason::ExplicitCancellation
        );
        let budget = replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 1, None).unwrap();
        assert_eq!(budget.status, SyntheticReplayStatus::ShadowBudgetExceeded);
        assert_eq!(budget.steps_considered, 1);
        assert_eq!(
            budget.synthetic_step_receipts[1].status,
            SyntheticStepStatus::BudgetExceeded
        );
        assert_eq!(budget.synthetic_step_receipts[1].index, 2);
        for (limit, cancel) in [(0, None), (9, None), (1, Some(0)), (1, Some(9))] {
            assert_eq!(
                replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, limit, cancel),
                Err(SyntheticReplayError::InvalidParameters)
            );
        }
    }

    #[test]
    fn s04_max_eight_step_cap_never_expands_compute_or_evidence() {
        let mut draft = synthetic_test_draft();
        let basis = draft.typed_steps[0].clone();
        for index in 3..=8_u8 {
            let mut step = basis.clone();
            step.index = index;
            draft.typed_steps.push(step);
        }
        assert_eq!(draft.typed_steps.len(), MAX_ROUTINE_STEPS);
        assert!(draft.structurally_valid());
        let full = replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 8, None).unwrap();
        assert_eq!(full.synthetic_step_receipts.len(), 8);
        assert_eq!(full.steps_considered, 8);
        assert_eq!(full.status, SyntheticReplayStatus::ShadowCompleted);
        let mut overflow = basis;
        overflow.index = 9;
        draft.typed_steps.push(overflow);
        assert_eq!(
            replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 8, None),
            Err(SyntheticReplayError::InvalidDraft)
        );
    }

    #[test]
    fn s01_no_evidence_never_claims_synthetic_success_or_observed_outcome() {
        let draft = RoutineDraft::from_advice(BehaviorAdvice {
            task: WorkTask::Debug,
            context: WorkContext::Normal,
            imitation: None,
            experiment: None,
            insufficient_evidence: true,
        });
        let result = replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 1, None).unwrap();
        assert_eq!(result.status, SyntheticReplayStatus::InsufficientEvidence);
        assert_eq!(result.steps_considered, 0);
        assert!(result.synthetic_step_receipts.is_empty());
        assert!(!result.synthetic_fixture_replayed);
        assert_eq!(result.observed_outcome, None);
    }

    #[test]
    fn w01_closed_world_adapter_transitions_only_hypothetical_typed_steps() {
        let draft = synthetic_test_draft();
        let first = replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 8, None).unwrap();
        let second = replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 8, None).unwrap();
        assert_eq!(
            first, second,
            "same typed state must replay deterministically"
        );
        let world = &first.shadow_world;
        assert_eq!(world.kind, "closed-memory-only");
        assert_eq!(world.origin, "fictional-preset");
        assert_eq!(world.initial.revision, 0);
        assert!(world.initial.evidence_available);
        assert!(world.initial.prerequisite_ready);
        assert_eq!(world.transitions_applied, 2);
        assert_eq!(world.final_state.revision, 2);
        assert_eq!(world.final_state.hypothetical_imitation_checks, 1);
        assert_eq!(world.final_state.hypothetical_hypotheses, 1);
        assert!(!world.real_environment_observed);
        assert!(!world.user_outcome_observed);
        assert!(!world.external_effects);
        let first_step = &first.synthetic_step_receipts[0];
        assert_eq!(
            first_step.shadow_transition,
            ShadowStateTransition::ConsideredImitation
        );
        assert_eq!(first_step.shadow_before.revision, 0);
        assert_eq!(first_step.shadow_after.revision, 1);
        let second_step = &first.synthetic_step_receipts[1];
        assert_eq!(
            second_step.shadow_transition,
            ShadowStateTransition::ConsideredAlternative
        );
        assert_eq!(second_step.shadow_before, first_step.shadow_after);
        assert_eq!(second_step.shadow_after, world.final_state);
    }

    #[test]
    fn w02_all_blocking_fixture_results_preserve_fictional_world_state() {
        let mut draft = synthetic_test_draft();
        draft.typed_steps[0].evidence_ids.clear();
        for fixture in [
            SyntheticFixture::MissingEvidence,
            SyntheticFixture::BlockedPrerequisite,
            SyntheticFixture::ForcedStepFailure,
        ] {
            let result = replay_synthetic_fixture(&draft, fixture, 8, None).unwrap();
            assert_eq!(result.status, SyntheticReplayStatus::ShadowRejected);
            assert_eq!(result.shadow_world.initial, result.shadow_world.final_state);
            assert_eq!(result.shadow_world.transitions_applied, 0);
            assert_eq!(result.synthetic_step_receipts.len(), 1);
            let stopped = &result.synthetic_step_receipts[0];
            assert_eq!(stopped.shadow_transition, ShadowStateTransition::NoChange);
            assert_eq!(stopped.shadow_before, stopped.shadow_after);
            assert!(matches!(
                stopped.status,
                SyntheticStepStatus::Blocked | SyntheticStepStatus::Failed
            ));
        }
    }

    #[test]
    fn w03_cancellation_and_budget_do_not_mutate_unconsidered_step() {
        let draft = synthetic_test_draft();
        for (budget, cancel, expected_transitions) in
            [(2, Some(1), 0), (2, Some(2), 1), (1, None, 1)]
        {
            let report =
                replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, budget, cancel)
                    .unwrap();
            assert_eq!(
                report.shadow_world.transitions_applied,
                expected_transitions
            );
            assert_eq!(
                report.shadow_world.final_state.revision,
                expected_transitions
            );
            let stopped = report.synthetic_step_receipts.last().unwrap();
            assert_eq!(stopped.shadow_transition, ShadowStateTransition::NoChange);
            assert_eq!(stopped.shadow_before, stopped.shadow_after);
            assert!(!report.shadow_world.external_effects);
        }
    }

    #[test]
    fn w04_w05_max_eight_step_adapter_and_absent_draft_are_bounded_and_inert() {
        let mut draft = synthetic_test_draft();
        let template = draft.typed_steps[0].clone();
        for index in 3..=8_u8 {
            let mut step = template.clone();
            step.index = index;
            draft.typed_steps.push(step);
        }
        let report = replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 8, None).unwrap();
        assert_eq!(report.shadow_world.transitions_applied, 8);
        assert_eq!(report.shadow_world.final_state.revision, 8);
        assert_eq!(report.synthetic_step_receipts.len(), 8);
        assert_eq!(
            report
                .shadow_world
                .final_state
                .hypothetical_imitation_checks,
            7
        );
        assert_eq!(report.shadow_world.final_state.hypothetical_hypotheses, 1);
        let mut invalid = draft;
        let mut ninth = template;
        ninth.index = 9;
        invalid.typed_steps.push(ninth);
        assert_eq!(
            replay_synthetic_fixture(&invalid, SyntheticFixture::Nominal, 8, None),
            Err(SyntheticReplayError::InvalidDraft)
        );

        let absent = RoutineDraft::from_advice(BehaviorAdvice {
            task: WorkTask::Debug,
            context: WorkContext::Normal,
            imitation: None,
            experiment: None,
            insufficient_evidence: true,
        });
        let missing =
            replay_synthetic_fixture(&absent, SyntheticFixture::Nominal, 1, None).unwrap();
        assert_eq!(missing.status, SyntheticReplayStatus::InsufficientEvidence);
        assert_eq!(
            missing.shadow_world.initial,
            missing.shadow_world.final_state
        );
        assert_eq!(missing.shadow_world.transitions_applied, 0);
        assert!(missing.synthetic_step_receipts.is_empty());
    }

    #[test]
    fn w04_invalid_empty_drafts_are_rejected_before_shadow_world_creation() {
        let valid_empty = RoutineDraft::from_advice(BehaviorAdvice {
            task: WorkTask::Debug,
            context: WorkContext::Normal,
            imitation: None,
            experiment: None,
            insufficient_evidence: true,
        });
        assert!(!valid_empty.available());
        let genuine = replay_synthetic_fixture(&valid_empty, SyntheticFixture::Nominal, 1, None)
            .expect("a genuine empty v1 draft means insufficient evidence");
        assert_eq!(genuine.status, SyntheticReplayStatus::InsufficientEvidence);
        assert_eq!(
            genuine.shadow_world.initial,
            genuine.shadow_world.final_state
        );

        for invalid_schema in [0, 2] {
            let mut draft = valid_empty.clone();
            draft.schema_version = invalid_schema;
            assert_eq!(
                replay_synthetic_fixture(&draft, SyntheticFixture::Nominal, 1, None),
                Err(SyntheticReplayError::InvalidDraft),
                "empty draft with unsupported schema {invalid_schema} must fail closed"
            );
        }

        let populated = synthetic_test_draft();
        let mut contradictory_imitation = valid_empty.clone();
        contradictory_imitation.imitation = populated.imitation;
        assert_eq!(
            replay_synthetic_fixture(&contradictory_imitation, SyntheticFixture::Nominal, 1, None),
            Err(SyntheticReplayError::InvalidDraft)
        );

        let mut contradictory_alternative = valid_empty;
        contradictory_alternative.alternative = populated.alternative;
        assert_eq!(
            replay_synthetic_fixture(
                &contradictory_alternative,
                SyntheticFixture::Nominal,
                1,
                None
            ),
            Err(SyntheticReplayError::InvalidDraft)
        );
    }
}

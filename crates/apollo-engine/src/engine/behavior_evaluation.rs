//! Pure, bounded evaluation of explicitly preregistered personal task outcomes.
//!
//! Entries are typed user reports, not measurements authenticated by Apollo.
//! In particular, this ledger cannot grant permissions, invoke an actuator,
//! establish causality, or promote system-level learning. A per-UID broker owns
//! all identity, consent, persistence, and collection decisions outside it.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::personal_behavior::{BehaviorModel, WorkContext, WorkTask};

pub const TRIAL_SCHEMA_VERSION: u16 = 1;
pub const MAX_TRIAL_CONTRACTS: usize = 16;
pub const MAX_TRIAL_OUTCOMES: usize = 128;
pub const MAX_PROSPECTIVE_ATTEMPTS: usize = 128;
pub const MAX_ATTEMPTS_PER_TRIAL: usize = 16;
pub const MAX_TRIAL_STATE_BYTES: usize = 256 * 1024;
const MAX_SOURCE_BYTES: usize = 64;
const MAX_EVIDENCE_IDS: usize = 8;
const MAX_SCALAR: f64 = 1_000_000_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutcomeMetric {
    DurationMs,
    ErrorCount,
    Interruptions,
    QualityPercent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetricDirection {
    LowerIsBetter,
    HigherIsBetter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObservedArm {
    Manual,
    Advisory,
}

/// This is a *broker issued* user-initiated attempt label; it does not
/// authenticate independent task identity or a separate machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskCohort {
    Exploratory,
    Heldout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskTerminal {
    Open,
    Completed,
    Censored,
    CensoredOnRestore,
    CensoredOnGrantLoss,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProspectiveTaskAttempt {
    pub attempt_id: u64,
    pub trial_id: u64,
    pub source_id: String,
    pub source_revision: u64,
    pub arm: ObservedArm,
    pub cohort: TaskCohort,
    /// Actual broker CLOCK_MONOTONIC receipt time, never client supplied.
    pub issued_at_ns: u64,
    pub terminal_at_ns: Option<u64>,
    pub terminal: TaskTerminal,
    /// Explicitly user-reported metric, not externally verified telemetry.
    pub reported_value: Option<f64>,
}

/// Original immutable broker-issued identity, not a client-owned arm, user
/// TaskId or authorization. FINISH must match this entire key before writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProspectiveAttemptIdentity {
    pub attempt_id: u64,
    pub trial_id: u64,
    pub issued_at_ns: u64,
}

impl From<&ProspectiveTaskAttempt> for ProspectiveAttemptIdentity {
    fn from(attempt: &ProspectiveTaskAttempt) -> Self {
        Self {
            attempt_id: attempt.attempt_id,
            trial_id: attempt.trial_id,
            issued_at_ns: attempt.issued_at_ns,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProspectiveTaskComparison {
    pub trial_id: u64,
    pub exploratory_manual: ArmSummary,
    pub exploratory_advisory: ArmSummary,
    pub heldout_manual: ArmSummary,
    pub heldout_advisory: ArmSummary,
    pub heldout_gain: Option<f64>,
    /// IID SEM is merely descriptive; serial dependence is uncorrected.
    pub heldout_descriptive_standard_error: Option<f64>,
    pub verdict: TrialVerdict,
    pub attempts: u16,
    pub censored: u16,
    pub awaiting_terminal: u16,
    pub arm_frozen_before_outcome: bool,
    pub cohort_frozen_before_outcome: bool,
    pub broker_clock_boundaries: bool,
    pub independently_verified_tasks: bool,
    pub causal_verified: bool,
    pub net_benefit_verified: bool,
    pub action_authorized: bool,
    pub promoted_to_core: bool,
}

/// Non-user data is explicitly representable so it can be rejected, not
/// silently counted as evidence of a person's independent performance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutcomeOrigin {
    UserReported,
    Simulated,
    ApolloInduced,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialContract {
    pub trial_id: u64,
    pub source_id: String,
    pub source_revision: u64,
    pub task: WorkTask,
    pub context: WorkContext,
    pub metric: OutcomeMetric,
    pub direction: MetricDirection,
    /// Minimum meaningful signed difference, in the predeclared metric units.
    pub minimum_practical_gain: f64,
    /// User-declared monotonic clock. Its provenance is not authenticated here.
    pub registered_at_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialOutcome {
    pub outcome_id: u64,
    /// Each episode can supply at most one observed result across the ledger.
    pub episode_id: u64,
    pub trial_id: u64,
    pub source_id: String,
    pub source_revision: u64,
    pub sequence: u64,
    pub observed_at_ns: u64,
    pub task: WorkTask,
    pub context: WorkContext,
    pub arm: ObservedArm,
    pub origin: OutcomeOrigin,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrialError {
    InvalidContract,
    InvalidOutcome,
    UnknownTrial,
    DuplicateTrial,
    ReplayedOutcome,
    SourceMismatch,
    CapacityExceeded,
    UnsupportedSchema,
    InvalidState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrialVerdict {
    UnknownTrial,
    InsufficientEvidence,
    DescriptivePracticalGain,
    PotentialHarm,
    Inconclusive,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmSummary {
    pub count: u16,
    pub mean: Option<f64>,
    pub minimum: Option<f64>,
    pub maximum: Option<f64>,
    pub sample_standard_deviation: Option<f64>,
    pub mean_standard_error: Option<f64>,
    pub evidence_outcome_ids: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescriptiveUncertainty {
    /// Standard error of the difference of two observed means, not a causal
    /// confidence interval or an adjustment for confounders/autocorrelation.
    pub standard_error_of_difference: f64,
    pub observed_ranges_overlap: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialEvaluation {
    pub trial_id: u64,
    pub task: Option<WorkTask>,
    pub context: Option<WorkContext>,
    pub metric: Option<OutcomeMetric>,
    pub direction: Option<MetricDirection>,
    pub minimum_practical_gain: Option<f64>,
    pub verdict: TrialVerdict,
    pub manual: ArmSummary,
    pub advisory: ArmSummary,
    /// Positive is better for advisory, negative is worse; descriptive only.
    pub descriptive_gain: Option<f64>,
    pub uncertainty: Option<DescriptiveUncertainty>,
    pub insufficient_support: bool,
    pub potential_harm: bool,
    /// Always false. Only independently designed experiments can address
    /// causation; this ledger only contains correlated user reports.
    pub causal_proof: bool,
    /// Always false. A trial or report never authorizes any action.
    pub action_authorized: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialLedger {
    schema_version: u16,
    trials: Vec<TrialContract>,
    outcomes: Vec<TrialOutcome>,
    #[serde(default)]
    prospective_attempts: Vec<ProspectiveTaskAttempt>,
    #[serde(default)]
    next_attempt_id: u64,
}

impl Default for TrialLedger {
    fn default() -> Self {
        Self {
            schema_version: TRIAL_SCHEMA_VERSION,
            trials: Vec::new(),
            outcomes: Vec::new(),
            prospective_attempts: Vec::new(),
            next_attempt_id: 0,
        }
    }
}

impl TrialLedger {
    /// The broker must check an in-memory Recommend grant for the exact source
    /// before disclosing evaluation statistics. Stored trial IDs are not grants.
    pub fn trial_scope(&self, trial_id: u64) -> Option<(&str, u64)> {
        self.trials
            .iter()
            .find(|trial| trial.trial_id == trial_id)
            .map(|trial| (trial.source_id.as_str(), trial.source_revision))
    }

    /// Recovers only the original currently Open broker-issued receipt.
    /// A caller MUST separately verify a current volatile Learn grant for the
    /// exact source/revision. Closed/censored attempts cannot be resurrected.
    pub fn open_prospective_task(
        &self,
        trial_id: u64,
        source_id: &str,
        source_revision: u64,
    ) -> Option<ProspectiveTaskAttempt> {
        let (registered_source, registered_revision) = self.trial_scope(trial_id)?;
        if registered_source != source_id || registered_revision != source_revision {
            return None;
        }
        self.prospective_attempts
            .iter()
            .find(|attempt| {
                attempt.trial_id == trial_id
                    && attempt.source_id == source_id
                    && attempt.source_revision == source_revision
                    && attempt.terminal == TaskTerminal::Open
                    && attempt.terminal_at_ns.is_none()
                    && attempt.reported_value.is_none()
            })
            .cloned()
    }

    /// Only the registered immutable task/context/unit can label an Open
    /// native receipt. Editable UI selectors are NOT a trial contract.
    pub fn prospective_trial_contract_scope(
        &self,
        trial_id: u64,
        source_id: &str,
        source_revision: u64,
    ) -> Option<(WorkTask, WorkContext, OutcomeMetric)> {
        self.trials
            .iter()
            .find(|trial| {
                trial.trial_id == trial_id
                    && trial.source_id == source_id
                    && trial.source_revision == source_revision
            })
            .map(|trial| (trial.task, trial.context, trial.metric))
    }

    /// Register the user-chosen goal and criterion before recording outcomes.
    /// Callers must verify consent, session ownership and clock provenance.
    pub fn register(&mut self, contract: TrialContract) -> Result<(), TrialError> {
        validate_contract(&contract)?;
        if self
            .trials
            .iter()
            .any(|trial| trial.trial_id == contract.trial_id)
        {
            return Err(TrialError::DuplicateTrial);
        }
        if self.trials.len() >= MAX_TRIAL_CONTRACTS {
            return Err(TrialError::CapacityExceeded);
        }
        if self
            .trials
            .last()
            .is_some_and(|last| contract.registered_at_ns <= last.registered_at_ns)
        {
            return Err(TrialError::InvalidContract);
        }
        self.trials.push(contract);
        Ok(())
    }

    /// Admit only reported actual outcomes for exactly the registered scope.
    /// Simulated and machine-attributed reports fail without mutation.
    pub fn record(&mut self, outcome: TrialOutcome) -> Result<(), TrialError> {
        let trial = self
            .trials
            .iter()
            .find(|trial| trial.trial_id == outcome.trial_id)
            .ok_or(TrialError::UnknownTrial)?;
        validate_outcome(&outcome, trial)?;
        if self.outcomes.iter().any(|prior| {
            prior.outcome_id == outcome.outcome_id || prior.episode_id == outcome.episode_id
        }) {
            return Err(TrialError::ReplayedOutcome);
        }
        if let Some(previous) = self
            .outcomes
            .iter()
            .rev()
            .find(|prior| prior.trial_id == outcome.trial_id)
        {
            if outcome.sequence <= previous.sequence
                || outcome.observed_at_ns <= previous.observed_at_ns
            {
                return Err(TrialError::ReplayedOutcome);
            }
        }
        if self.outcomes.len() >= MAX_TRIAL_OUTCOMES {
            return Err(TrialError::CapacityExceeded);
        }
        self.outcomes.push(outcome);
        Ok(())
    }

    /// User opted in to the *registered* task. Only the broker supplies
    /// `issued_at_ns` from its monotonic host clock. There is no TaskId,
    /// external observer, random assignment or execution privilege here.
    pub fn start_prospective_task(
        &mut self,
        trial_id: u64,
        source_id: &str,
        source_revision: u64,
        issued_at_ns: u64,
    ) -> Result<ProspectiveTaskAttempt, TrialError> {
        let trial = self
            .trials
            .iter()
            .find(|trial| trial.trial_id == trial_id)
            .ok_or(TrialError::UnknownTrial)?;
        if trial.source_id != source_id || trial.source_revision != source_revision {
            return Err(TrialError::SourceMismatch);
        }
        let total = self
            .prospective_attempts
            .iter()
            .filter(|attempt| attempt.trial_id == trial_id)
            .count();
        if total >= MAX_ATTEMPTS_PER_TRIAL
            || self.prospective_attempts.len() >= MAX_PROSPECTIVE_ATTEMPTS
        {
            return Err(TrialError::CapacityExceeded);
        }
        if issued_at_ns <= trial.registered_at_ns
            || self.prospective_attempts.iter().any(|attempt| {
                attempt.terminal == TaskTerminal::Open
                    || issued_at_ns <= attempt.terminal_at_ns.unwrap_or(attempt.issued_at_ns)
            })
        {
            return Err(TrialError::InvalidOutcome);
        }
        let attempt_id = self
            .next_attempt_id
            .checked_add(1)
            .ok_or(TrialError::CapacityExceeded)?;
        // ABBA, repeated, frozen on START. This limits deterministic position
        // imbalance but is not randomization and cannot prove causality.
        let arm = if total % 4 == 0 || total % 4 == 3 {
            ObservedArm::Manual
        } else {
            ObservedArm::Advisory
        };
        let attempt = ProspectiveTaskAttempt {
            attempt_id,
            trial_id,
            source_id: source_id.to_string(),
            source_revision,
            arm,
            cohort: if total < 8 {
                TaskCohort::Exploratory
            } else {
                TaskCohort::Heldout
            },
            issued_at_ns,
            terminal_at_ns: None,
            terminal: TaskTerminal::Open,
            reported_value: None,
        };
        self.prospective_attempts.push(attempt.clone());
        self.next_attempt_id = attempt_id;
        Ok(attempt)
    }

    /// The arm was fixed at START, never supplied by this terminal message.
    /// The numeric outcome is explicitly a user report, NOT a measured task
    /// completion, cost observation, independent task, or causal effect.
    pub fn finish_prospective_task(
        &mut self,
        identity: ProspectiveAttemptIdentity,
        source_id: &str,
        source_revision: u64,
        reported_value: Option<f64>,
        terminal_at_ns: u64,
    ) -> Result<ProspectiveTaskAttempt, TrialError> {
        let attempt = self
            .prospective_attempts
            .iter()
            .find(|attempt| attempt.attempt_id == identity.attempt_id)
            .ok_or(TrialError::InvalidOutcome)?;
        // A forget-all/delete can reset the numeric ID allocator. Never let a
        // stale client mutate another user's newly registered trial attempt
        // with the same recycled number; validate ORIGINAL broker clock/ID
        // before any mutation or save.
        if attempt.trial_id != identity.trial_id || attempt.issued_at_ns != identity.issued_at_ns {
            return Err(TrialError::InvalidOutcome);
        }
        let trial = self
            .trials
            .iter()
            .find(|trial| trial.trial_id == attempt.trial_id)
            .ok_or(TrialError::UnknownTrial)?;
        if attempt.source_id != source_id || attempt.source_revision != source_revision {
            return Err(TrialError::SourceMismatch);
        }
        if attempt.terminal != TaskTerminal::Open
            || terminal_at_ns <= attempt.issued_at_ns
            || reported_value.is_some_and(|value| {
                !value.is_finite()
                    || !(0.0..=max_for(trial.metric)).contains(&value)
                    || (matches!(
                        trial.metric,
                        OutcomeMetric::ErrorCount | OutcomeMetric::Interruptions
                    ) && value.fract() != 0.0)
            })
        {
            return Err(TrialError::InvalidOutcome);
        }
        let attempt = self
            .prospective_attempts
            .iter_mut()
            .find(|attempt| attempt.attempt_id == identity.attempt_id)
            .expect("validated attempt still present");
        attempt.terminal_at_ns = Some(terminal_at_ns);
        // Timeouts consume the precommitted assignment rather than allowing
        // a successful future label to fill an expired slot.
        if terminal_at_ns - attempt.issued_at_ns > 24 * 60 * 60 * 1_000_000_000 {
            attempt.terminal = TaskTerminal::Censored;
        } else if let Some(value) = reported_value {
            attempt.terminal = TaskTerminal::Completed;
            attempt.reported_value = Some(value);
        } else {
            attempt.terminal = TaskTerminal::Censored;
        }
        Ok(attempt.clone())
    }

    pub fn evaluate_prospective_task(&self, trial_id: u64) -> Option<ProspectiveTaskComparison> {
        let trial = self
            .trials
            .iter()
            .find(|trial| trial.trial_id == trial_id)?;
        let outcome_summary = |cohort: TaskCohort, arm: ObservedArm| {
            summarize_values(self.prospective_attempts.iter().filter_map(|attempt| {
                (attempt.trial_id == trial_id
                    && attempt.cohort == cohort
                    && attempt.arm == arm
                    && attempt.terminal == TaskTerminal::Completed)
                    .then(|| {
                        attempt
                            .reported_value
                            .map(|value| (attempt.attempt_id, value))
                    })
                    .flatten()
            }))
        };
        let exploratory_manual = outcome_summary(TaskCohort::Exploratory, ObservedArm::Manual);
        let exploratory_advisory = outcome_summary(TaskCohort::Exploratory, ObservedArm::Advisory);
        let heldout_manual = outcome_summary(TaskCohort::Heldout, ObservedArm::Manual);
        let heldout_advisory = outcome_summary(TaskCohort::Heldout, ObservedArm::Advisory);
        let sufficient_per_arm = [
            &exploratory_manual,
            &exploratory_advisory,
            &heldout_manual,
            &heldout_advisory,
        ]
        .iter()
        .all(|arm| arm.count == 4);
        // Every one of the sixteen *precommitted* slots must be completed.
        // Never select only the successful completions from a censored arm.
        let owned: Vec<_> = self
            .prospective_attempts
            .iter()
            .filter(|attempt| attempt.trial_id == trial_id)
            .collect();
        let ready = sufficient_per_arm
            && owned.len() == MAX_ATTEMPTS_PER_TRIAL
            && owned
                .iter()
                .all(|attempt| attempt.terminal == TaskTerminal::Completed);
        let gain = ready.then(|| match trial.direction {
            MetricDirection::LowerIsBetter => {
                heldout_manual.mean.unwrap_or(0.0) - heldout_advisory.mean.unwrap_or(0.0)
            }
            MetricDirection::HigherIsBetter => {
                heldout_advisory.mean.unwrap_or(0.0) - heldout_manual.mean.unwrap_or(0.0)
            }
        });
        let verdict = match gain {
            None => TrialVerdict::InsufficientEvidence,
            Some(value) if value >= trial.minimum_practical_gain => {
                TrialVerdict::DescriptivePracticalGain
            }
            Some(value) if value <= -trial.minimum_practical_gain => TrialVerdict::PotentialHarm,
            Some(_) => TrialVerdict::Inconclusive,
        };
        let heldout_descriptive_standard_error = ready.then(|| {
            heldout_manual
                .mean_standard_error
                .unwrap_or(0.0)
                .hypot(heldout_advisory.mean_standard_error.unwrap_or(0.0))
        });
        Some(ProspectiveTaskComparison {
            trial_id,
            exploratory_manual,
            exploratory_advisory,
            heldout_manual,
            heldout_advisory,
            heldout_gain: gain,
            heldout_descriptive_standard_error,
            verdict,
            attempts: owned.len() as u16,
            censored: owned
                .iter()
                .filter(|a| {
                    matches!(
                        a.terminal,
                        TaskTerminal::Censored
                            | TaskTerminal::CensoredOnRestore
                            | TaskTerminal::CensoredOnGrantLoss
                    )
                })
                .count() as u16,
            awaiting_terminal: owned
                .iter()
                .filter(|a| a.terminal == TaskTerminal::Open)
                .count() as u16,
            arm_frozen_before_outcome: true,
            cohort_frozen_before_outcome: true,
            broker_clock_boundaries: true,
            independently_verified_tasks: false,
            causal_verified: false,
            net_benefit_verified: false,
            action_authorized: false,
            promoted_to_core: false,
        })
    }

    pub fn evaluate(&self, trial_id: u64) -> TrialEvaluation {
        let Some(trial) = self.trials.iter().find(|trial| trial.trial_id == trial_id) else {
            return TrialEvaluation {
                trial_id,
                task: None,
                context: None,
                metric: None,
                direction: None,
                minimum_practical_gain: None,
                verdict: TrialVerdict::UnknownTrial,
                manual: ArmSummary::default(),
                advisory: ArmSummary::default(),
                descriptive_gain: None,
                uncertainty: None,
                insufficient_support: true,
                potential_harm: false,
                causal_proof: false,
                action_authorized: false,
            };
        };

        let manual = summarize(
            self.outcomes
                .iter()
                .filter(|o| o.trial_id == trial_id && o.arm == ObservedArm::Manual),
        );
        let advisory = summarize(
            self.outcomes
                .iter()
                .filter(|o| o.trial_id == trial_id && o.arm == ObservedArm::Advisory),
        );
        // Single samples are descriptive anecdotes. Even two or more per arm
        // do not adjust for selection, confounding or repeated-person effects.
        let sufficient = manual.count >= 2 && advisory.count >= 2;
        let descriptive_gain = if sufficient {
            let manual_mean = manual.mean.unwrap_or(0.0);
            let advisory_mean = advisory.mean.unwrap_or(0.0);
            Some(match trial.direction {
                MetricDirection::LowerIsBetter => manual_mean - advisory_mean,
                MetricDirection::HigherIsBetter => advisory_mean - manual_mean,
            })
        } else {
            None
        };
        let uncertainty = if sufficient {
            let manual_se = manual.mean_standard_error.unwrap_or(0.0);
            let advisory_se = advisory.mean_standard_error.unwrap_or(0.0);
            Some(DescriptiveUncertainty {
                standard_error_of_difference: manual_se.hypot(advisory_se),
                observed_ranges_overlap: manual.minimum.unwrap_or(0.0)
                    <= advisory.maximum.unwrap_or(0.0)
                    && advisory.minimum.unwrap_or(0.0) <= manual.maximum.unwrap_or(0.0),
            })
        } else {
            None
        };
        let verdict = match descriptive_gain {
            None => TrialVerdict::InsufficientEvidence,
            Some(gain) if gain >= trial.minimum_practical_gain => {
                TrialVerdict::DescriptivePracticalGain
            }
            Some(gain) if gain <= -trial.minimum_practical_gain => TrialVerdict::PotentialHarm,
            Some(_) => TrialVerdict::Inconclusive,
        };
        TrialEvaluation {
            trial_id,
            task: Some(trial.task),
            context: Some(trial.context),
            metric: Some(trial.metric),
            direction: Some(trial.direction),
            minimum_practical_gain: Some(trial.minimum_practical_gain),
            potential_harm: verdict == TrialVerdict::PotentialHarm,
            insufficient_support: !sufficient,
            verdict,
            manual,
            advisory,
            descriptive_gain,
            uncertainty,
            causal_proof: false,
            action_authorized: false,
        }
    }

    /// Delete every trial and result with this owner source. A new trial needs
    /// explicit registration again. Manually archived snapshots are external.
    pub fn forget_source(&mut self, source_id: &str) -> usize {
        let previous = self.trials.len();
        self.trials.retain(|trial| trial.source_id != source_id);
        self.outcomes
            .retain(|outcome| outcome.source_id != source_id);
        self.prospective_attempts
            .retain(|attempt| attempt.source_id != source_id);
        previous - self.trials.len()
    }

    /// A revoked scope or retired console destroys pending user permission.
    /// No observation, value or fake terminal time is emitted; this slot
    /// remains an assigned negative/censored denominator on any regrant.
    pub fn censor_open_on_grant_loss(&mut self, source: Option<&str>) -> usize {
        let mut retired = 0;
        for attempt in &mut self.prospective_attempts {
            if attempt.terminal == TaskTerminal::Open
                && source.is_none_or(|id| attempt.source_id == id)
            {
                attempt.terminal = TaskTerminal::CensoredOnGrantLoss;
                attempt.terminal_at_ns = None;
                attempt.reported_value = None;
                retired += 1;
            }
        }
        retired
    }

    pub fn forget_all(&mut self) {
        *self = Self::default();
    }

    /// Cross-check persisted trial ownership against the registered behavior
    /// source registry, not runtime permissions (which never survive restart).
    pub fn scopes_registered_in(&self, model: &BehaviorModel) -> bool {
        self.trials
            .iter()
            .all(|trial| model.has_registered_source(&trial.source_id, trial.source_revision))
    }

    /// Used when the explicit Behavior Lab imports/replaces/forgets sources.
    /// Delete both trial metadata and its outcomes before the ONE joint commit.
    pub fn retain_registered_sources(&mut self, model: &BehaviorModel) -> usize {
        let previous = self.trials.len();
        self.trials
            .retain(|trial| model.has_registered_source(&trial.source_id, trial.source_revision));
        let surviving: HashSet<u64> = self.trials.iter().map(|trial| trial.trial_id).collect();
        self.outcomes
            .retain(|outcome| surviving.contains(&outcome.trial_id));
        self.prospective_attempts
            .retain(|attempt| surviving.contains(&attempt.trial_id));
        previous - self.trials.len()
    }

    /// Health may summarize only currently recommend-authorized scopes. A
    /// global trial count after revoke would disclose retained private stats.
    pub fn recommend_visible_counts(&self, model: &BehaviorModel) -> (usize, usize) {
        let visible: HashSet<u64> = self
            .trials
            .iter()
            .filter(|trial| model.permits_recommending(&trial.source_id, trial.source_revision))
            .map(|trial| trial.trial_id)
            .collect();
        let outcomes = self
            .outcomes
            .iter()
            .filter(|outcome| visible.contains(&outcome.trial_id))
            .count();
        (visible.len(), outcomes)
    }

    pub fn trial_count(&self) -> usize {
        self.trials.len()
    }

    pub fn outcome_count(&self) -> usize {
        self.outcomes.len()
    }

    pub fn to_json(&self) -> Result<String, TrialError> {
        self.validate_restored()?;
        let encoded = serde_json::to_string(self).map_err(|_| TrialError::InvalidState)?;
        if encoded.len() > MAX_TRIAL_STATE_BYTES {
            return Err(TrialError::CapacityExceeded);
        }
        Ok(encoded)
    }

    pub fn from_json(input: &str) -> Result<Self, TrialError> {
        if input.len() > MAX_TRIAL_STATE_BYTES {
            return Err(TrialError::CapacityExceeded);
        }
        let mut ledger: Self = serde_json::from_str(input).map_err(|_| TrialError::InvalidState)?;
        if ledger.schema_version != TRIAL_SCHEMA_VERSION {
            return Err(TrialError::UnsupportedSchema);
        }
        ledger.validate_restored()?;
        // All user grants are volatile. A pending task cannot be completed
        // after restart by regranting an unrelated session later; convert it
        // to a permanent censored attempt without a fabricated observation.
        for attempt in &mut ledger.prospective_attempts {
            if attempt.terminal == TaskTerminal::Open {
                attempt.terminal = TaskTerminal::CensoredOnRestore;
                attempt.terminal_at_ns = None;
                attempt.reported_value = None;
            }
        }
        ledger.validate_restored()?;
        Ok(ledger)
    }

    fn validate_restored(&self) -> Result<(), TrialError> {
        if self.schema_version != TRIAL_SCHEMA_VERSION {
            return Err(TrialError::UnsupportedSchema);
        }
        if self.trials.len() > MAX_TRIAL_CONTRACTS || self.outcomes.len() > MAX_TRIAL_OUTCOMES {
            return Err(TrialError::CapacityExceeded);
        }
        if self.prospective_attempts.len() > MAX_PROSPECTIVE_ATTEMPTS {
            return Err(TrialError::CapacityExceeded);
        }
        let mut trial_ids = HashSet::new();
        let mut registration_time = 0;
        for trial in &self.trials {
            validate_contract(trial).map_err(|_| TrialError::InvalidState)?;
            if !trial_ids.insert(trial.trial_id) || trial.registered_at_ns <= registration_time {
                return Err(TrialError::InvalidState);
            }
            registration_time = trial.registered_at_ns;
        }
        let lookup: HashMap<u64, &TrialContract> = self
            .trials
            .iter()
            .map(|trial| (trial.trial_id, trial))
            .collect();
        let mut outcome_ids = HashSet::new();
        let mut episode_ids = HashSet::new();
        let mut last_observation: HashMap<u64, (u64, u64)> = HashMap::new();
        for outcome in &self.outcomes {
            let trial = lookup
                .get(&outcome.trial_id)
                .ok_or(TrialError::InvalidState)?;
            validate_outcome(outcome, trial).map_err(|_| TrialError::InvalidState)?;
            if !outcome_ids.insert(outcome.outcome_id) || !episode_ids.insert(outcome.episode_id) {
                return Err(TrialError::InvalidState);
            }
            if let Some((sequence, time)) = last_observation.get(&outcome.trial_id) {
                if outcome.sequence <= *sequence || outcome.observed_at_ns <= *time {
                    return Err(TrialError::InvalidState);
                }
            }
            last_observation.insert(outcome.trial_id, (outcome.sequence, outcome.observed_at_ns));
        }
        let mut last_id = 0_u64;
        let mut last_clock = 0_u64;
        let mut last_terminal = 0_u64;
        let mut slots: HashMap<u64, usize> = HashMap::new();
        let mut open = false;
        for attempt in &self.prospective_attempts {
            let trial = lookup
                .get(&attempt.trial_id)
                .ok_or(TrialError::InvalidState)?;
            let slot = slots.entry(attempt.trial_id).or_default();
            if *slot >= MAX_ATTEMPTS_PER_TRIAL
                || attempt.source_id != trial.source_id
                || attempt.source_revision != trial.source_revision
                || attempt.attempt_id <= last_id
                || attempt.issued_at_ns <= trial.registered_at_ns
                || attempt.issued_at_ns <= last_clock
                || attempt.issued_at_ns <= last_terminal
                || open
                || attempt.arm
                    != if *slot % 4 == 0 || *slot % 4 == 3 {
                        ObservedArm::Manual
                    } else {
                        ObservedArm::Advisory
                    }
                || attempt.cohort
                    != if *slot < 8 {
                        TaskCohort::Exploratory
                    } else {
                        TaskCohort::Heldout
                    }
            {
                return Err(TrialError::InvalidState);
            }
            match attempt.terminal {
                TaskTerminal::Open
                | TaskTerminal::CensoredOnRestore
                | TaskTerminal::CensoredOnGrantLoss => {
                    if attempt.terminal_at_ns.is_some() || attempt.reported_value.is_some() {
                        return Err(TrialError::InvalidState);
                    }
                    open = attempt.terminal == TaskTerminal::Open;
                }
                TaskTerminal::Completed | TaskTerminal::Censored => {
                    let at = attempt.terminal_at_ns.ok_or(TrialError::InvalidState)?;
                    if at <= attempt.issued_at_ns {
                        return Err(TrialError::InvalidState);
                    }
                    if attempt.terminal == TaskTerminal::Completed {
                        let value = attempt.reported_value.ok_or(TrialError::InvalidState)?;
                        if !value.is_finite()
                            || !(0.0..=max_for(trial.metric)).contains(&value)
                            || (matches!(
                                trial.metric,
                                OutcomeMetric::ErrorCount | OutcomeMetric::Interruptions
                            ) && value.fract() != 0.0)
                            || at - attempt.issued_at_ns > 24 * 60 * 60 * 1_000_000_000
                        {
                            return Err(TrialError::InvalidState);
                        }
                    } else if attempt.reported_value.is_some() {
                        return Err(TrialError::InvalidState);
                    }
                    last_terminal = at;
                }
            }
            last_id = attempt.attempt_id;
            last_clock = attempt.issued_at_ns;
            *slot += 1;
        }
        if self.next_attempt_id < last_id {
            return Err(TrialError::InvalidState);
        }
        Ok(())
    }
}

fn validate_source(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SOURCE_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn validate_contract(trial: &TrialContract) -> Result<(), TrialError> {
    if trial.trial_id == 0
        || !validate_source(&trial.source_id)
        || trial.source_revision == 0
        || trial.registered_at_ns == 0
        || !trial.minimum_practical_gain.is_finite()
        || trial.minimum_practical_gain <= 0.0
        || trial.minimum_practical_gain > max_for(trial.metric)
    {
        return Err(TrialError::InvalidContract);
    }
    let expected_direction = match trial.metric {
        OutcomeMetric::QualityPercent => MetricDirection::HigherIsBetter,
        OutcomeMetric::DurationMs | OutcomeMetric::ErrorCount | OutcomeMetric::Interruptions => {
            MetricDirection::LowerIsBetter
        }
    };
    if trial.direction != expected_direction {
        return Err(TrialError::InvalidContract);
    }
    Ok(())
}

fn validate_outcome(outcome: &TrialOutcome, trial: &TrialContract) -> Result<(), TrialError> {
    if outcome.source_id != trial.source_id
        || outcome.source_revision != trial.source_revision
        || outcome.task != trial.task
        || outcome.context != trial.context
    {
        return Err(TrialError::SourceMismatch);
    }
    if outcome.origin != OutcomeOrigin::UserReported
        || outcome.outcome_id == 0
        || outcome.episode_id == 0
        || outcome.sequence == 0
        || outcome.observed_at_ns <= trial.registered_at_ns
        || !outcome.value.is_finite()
        || !(0.0..=max_for(trial.metric)).contains(&outcome.value)
        || (matches!(
            trial.metric,
            OutcomeMetric::ErrorCount | OutcomeMetric::Interruptions
        ) && outcome.value.fract() != 0.0)
    {
        return Err(TrialError::InvalidOutcome);
    }
    Ok(())
}

fn max_for(metric: OutcomeMetric) -> f64 {
    match metric {
        OutcomeMetric::QualityPercent => 100.0,
        OutcomeMetric::DurationMs | OutcomeMetric::ErrorCount | OutcomeMetric::Interruptions => {
            MAX_SCALAR
        }
    }
}

fn summarize<'a>(outcomes: impl Iterator<Item = &'a TrialOutcome>) -> ArmSummary {
    summarize_values(outcomes.map(|outcome| (outcome.outcome_id, outcome.value)))
}

fn summarize_values(outcomes: impl Iterator<Item = (u64, f64)>) -> ArmSummary {
    let mut summary = ArmSummary::default();
    let mut mean = 0.0_f64;
    let mut squared_deviations = 0.0_f64;
    for (outcome_id, value) in outcomes {
        let n = f64::from(summary.count + 1);
        let delta = value - mean;
        mean += delta / n;
        squared_deviations += delta * (value - mean);
        summary.count += 1;
        summary.minimum = Some(summary.minimum.map_or(value, |prior| prior.min(value)));
        summary.maximum = Some(summary.maximum.map_or(value, |prior| prior.max(value)));
        if summary.evidence_outcome_ids.len() < MAX_EVIDENCE_IDS {
            summary.evidence_outcome_ids.push(outcome_id);
        }
    }
    if summary.count > 0 {
        summary.mean = Some(mean);
    }
    if summary.count > 1 {
        let standard_deviation = (squared_deviations / (f64::from(summary.count) - 1.0)).sqrt();
        summary.sample_standard_deviation = Some(standard_deviation);
        summary.mean_standard_error = Some(standard_deviation / f64::from(summary.count).sqrt());
    }
    summary
}

#[cfg(test)]
mod prospective_tests {
    use super::*;

    fn contract() -> TrialContract {
        TrialContract {
            trial_id: 42,
            source_id: "manual".into(),
            source_revision: 1,
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            metric: OutcomeMetric::DurationMs,
            direction: MetricDirection::LowerIsBetter,
            minimum_practical_gain: 10.0,
            registered_at_ns: 100,
        }
    }

    #[test]
    fn p01_p03_all_sixteen_fixed_cohort_receipts_score_only_final_heldout_reports() {
        let mut ledger = TrialLedger::default();
        ledger.register(contract()).unwrap();
        for slot in 0..16_u64 {
            let start = 1_000 + slot * 100;
            let receipt = ledger
                .start_prospective_task(42, "manual", 1, start)
                .unwrap();
            assert_eq!(receipt.attempt_id, slot + 1);
            assert_eq!(
                receipt.cohort,
                if slot < 8 {
                    TaskCohort::Exploratory
                } else {
                    TaskCohort::Heldout
                }
            );
            assert_eq!(
                receipt.arm,
                if slot % 4 == 0 || slot % 4 == 3 {
                    ObservedArm::Manual
                } else {
                    ObservedArm::Advisory
                }
            );
            assert_eq!(receipt.terminal, TaskTerminal::Open);
            let before_terminal = ledger.evaluate_prospective_task(42).unwrap();
            assert_eq!(before_terminal.heldout_gain, None);
            let value = if receipt.arm == ObservedArm::Manual {
                190.0
            } else {
                120.0
            };
            ledger
                .finish_prospective_task((&receipt).into(), "manual", 1, Some(value), start + 5)
                .unwrap();
            assert!(ledger
                .finish_prospective_task((&receipt).into(), "manual", 1, Some(1.0), start + 6)
                .is_err());
        }
        let result = ledger.evaluate_prospective_task(42).unwrap();
        assert_eq!(result.exploratory_manual.count, 4);
        assert_eq!(result.exploratory_advisory.count, 4);
        assert_eq!(result.heldout_manual.count, 4);
        assert_eq!(result.heldout_advisory.count, 4);
        assert_eq!(result.heldout_gain, Some(70.0));
        assert_eq!(result.verdict, TrialVerdict::DescriptivePracticalGain);
        assert_eq!(result.censored, 0);
        assert!(!result.causal_verified && !result.independently_verified_tasks);
        assert!(
            !result.net_benefit_verified && !result.action_authorized && !result.promoted_to_core
        );
        let restored = TrialLedger::from_json(&ledger.to_json().unwrap()).unwrap();
        assert_eq!(restored.evaluate_prospective_task(42), Some(result));
    }

    #[test]
    fn p04_censored_slot_cannot_be_replaced_or_selected_out_of_heldout() {
        let mut ledger = TrialLedger::default();
        ledger.register(contract()).unwrap();
        for slot in 0..16_u64 {
            let at = 1_000 + slot * 100;
            let attempt = ledger.start_prospective_task(42, "manual", 1, at).unwrap();
            let report = if slot == 8 {
                None
            } else {
                Some(if attempt.arm == ObservedArm::Manual {
                    200.0
                } else {
                    50.0
                })
            };
            ledger
                .finish_prospective_task((&attempt).into(), "manual", 1, report, at + 5)
                .unwrap();
        }
        let result = ledger.evaluate_prospective_task(42).unwrap();
        assert_eq!(result.attempts, 16);
        assert_eq!(result.censored, 1);
        assert_eq!(result.heldout_manual.count, 3);
        assert_eq!(result.heldout_gain, None);
        assert_eq!(result.verdict, TrialVerdict::InsufficientEvidence);
        assert_eq!(
            ledger.start_prospective_task(42, "manual", 1, 3000),
            Err(TrialError::CapacityExceeded)
        );
    }

    #[test]
    fn p05_p06_clocks_scope_replay_restart_and_legacy_state_fail_closed() {
        let mut ledger = TrialLedger::default();
        ledger.register(contract()).unwrap();
        assert_eq!(
            ledger.start_prospective_task(42, "other", 1, 1000),
            Err(TrialError::SourceMismatch)
        );
        let attempt = ledger
            .start_prospective_task(42, "manual", 1, 1_000)
            .unwrap();
        assert!(ledger
            .start_prospective_task(42, "manual", 1, 1001)
            .is_err());
        assert!(ledger
            .finish_prospective_task((&attempt).into(), "manual", 2, Some(10.0), 1001)
            .is_err());
        assert!(ledger
            .finish_prospective_task((&attempt).into(), "manual", 1, Some(f64::INFINITY), 1001)
            .is_err());
        assert!(ledger
            .finish_prospective_task((&attempt).into(), "manual", 1, Some(10.0), 1000)
            .is_err());
        let restored = TrialLedger::from_json(&ledger.to_json().unwrap()).unwrap();
        assert_eq!(restored.evaluate_prospective_task(42).unwrap().censored, 1);
        let attempt_id = restored.prospective_attempts[0].attempt_id;
        assert_eq!(
            restored.prospective_attempts[0].terminal,
            TaskTerminal::CensoredOnRestore
        );
        let mut restored = restored;
        assert!(restored
            .finish_prospective_task(
                ProspectiveAttemptIdentity {
                    attempt_id,
                    trial_id: 42,
                    issued_at_ns: 1_000
                },
                "manual",
                1,
                Some(5.0),
                2000
            )
            .is_err());
        let mut corrupted: serde_json::Value =
            serde_json::from_str(&restored.to_json().unwrap()).unwrap();
        corrupted["prospective_attempts"][0]["cohort"] = serde_json::json!("heldout");
        assert_eq!(
            TrialLedger::from_json(&corrupted.to_string()),
            Err(TrialError::InvalidState)
        );
        let mut legacy: serde_json::Value =
            serde_json::from_str(&TrialLedger::default().to_json().unwrap()).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("prospective_attempts");
        legacy.as_object_mut().unwrap().remove("next_attempt_id");
        assert_eq!(
            TrialLedger::from_json(&legacy.to_string())
                .unwrap()
                .prospective_attempts
                .len(),
            0
        );
    }

    #[test]
    fn p07_p08_grant_loss_and_forget_never_complete_old_attempt() {
        let mut ledger = TrialLedger::default();
        ledger.register(contract()).unwrap();
        let attempt = ledger
            .start_prospective_task(42, "manual", 1, 1_000)
            .unwrap();
        assert_eq!(ledger.censor_open_on_grant_loss(Some("unrelated")), 0);
        assert_eq!(ledger.censor_open_on_grant_loss(Some("manual")), 1);
        assert_eq!(ledger.censor_open_on_grant_loss(Some("manual")), 0);
        assert_eq!(
            ledger.prospective_attempts[0].terminal,
            TaskTerminal::CensoredOnGrantLoss
        );
        assert!(ledger
            .finish_prospective_task((&attempt).into(), "manual", 1, Some(1.0), 1001)
            .is_err());
        let restored = TrialLedger::from_json(&ledger.to_json().unwrap()).unwrap();
        assert_eq!(
            restored.prospective_attempts[0].terminal,
            TaskTerminal::CensoredOnGrantLoss
        );
        assert_eq!(restored.evaluate_prospective_task(42).unwrap().censored, 1);
        assert_eq!(ledger.forget_source("manual"), 1);
        assert!(ledger.evaluate_prospective_task(42).is_none());
        assert!(ledger.prospective_attempts.is_empty());
    }

    #[test]
    fn r86f_recycled_numeric_attempt_after_forget_cannot_accept_stale_original_stamp() {
        let mut ledger = TrialLedger::default();
        ledger.register(contract()).unwrap();
        let old = ledger
            .start_prospective_task(42, "manual", 1, 1_000)
            .unwrap();
        ledger.forget_all();
        ledger.register(contract()).unwrap();
        let current = ledger
            .start_prospective_task(42, "manual", 1, 2_000)
            .unwrap();
        assert_eq!(
            old.attempt_id, current.attempt_id,
            "recycled IDs are realistic after forget-all"
        );
        assert_ne!(old.issued_at_ns, current.issued_at_ns);
        assert_eq!(
            ledger.finish_prospective_task((&old).into(), "manual", 1, Some(20.0), 2_001,),
            Err(TrialError::InvalidOutcome),
            "obsolete same-numeric source+revision receipt never commits a replacement attempt",
        );
        assert_eq!(ledger.prospective_attempts[0].terminal, TaskTerminal::Open);
        assert_eq!(ledger.prospective_attempts[0].reported_value, None);
        assert!(ledger
            .finish_prospective_task((&current).into(), "manual", 1, Some(20.0), 2_002,)
            .is_ok());
    }
}

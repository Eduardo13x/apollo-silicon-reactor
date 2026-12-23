//! Bounded *synthetic* evaluation of investigation-method selection policy.
//! No host sensors, no OS actions and no claims of causal or deployed benefit.
//! A policy never gets access to the future holdout values when choosing the
//! method, and every task/episode is counted only once.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::investigation::ExploratoryMethod;
use super::types::{
    DescriptorId, EntityId, SourceId, WorkloadClass, DESC_APOLLO_CYCLE, DESC_NETWORK_BYTES_PER_SEC,
    DESC_PRESSURE, DESC_PROCESS_CPU, DESC_PROCESS_MEMORY,
};

const MIN_HOLDOUT_TASKS: usize = 4;
const MIN_TOTAL_TASKS: usize = 8;
const MAX_TASKS: usize = 16;
const MIN_FAMILIES: usize = 3;
const MIN_PROSPECTIVE_BUCKETS: u16 = 12;
// Pure synthetic discovery tasks, bounded strictly so accumulation cannot
// produce inf even if every admissible input has the maximum magnitude.
const MAX_SYNTHETIC_ERROR: f64 = 1e12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetaSourceFamily {
    HostResourceDynamics,
    ProcessResourceDynamics,
    NetworkTrafficDynamics,
}

/// Policy parameters are FIXED in source. Neither a candidate model nor a
/// task fixture can modify the budget, model metrics, holdout partition or
/// safety threshold. The output is not a trusted policy update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MethodSelectionPolicy {
    LowestExploratoryMae,
    ConservativePositiveBound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetaTaskPartition {
    Training,
    Heldout,
}

/// Only a typed synthetic test fixture. The separately-recorded future MAEs
/// MUST be evaluated after selection; they are never used as a selector input.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MetaTaskFixture {
    pub task_id: u64,
    pub source: SourceId,
    pub source_generation: u64,
    pub entity: EntityId,
    pub descriptor: DescriptorId,
    /// A genuine source-family axis independent of workload classification;
    /// three browsing contexts alone cannot count as three research families.
    pub source_family: MetaSourceFamily,
    pub family: WorkloadClass,
    pub partition: MetaTaskPartition,
    pub training_episode: u64,
    pub holdout_episode: u64,
    pub training_ended_ns: u64,
    pub holdout_began_ns: u64,
    /// Completion of the task outcome used by the meta-policy score.
    /// Required to prevent training-label knowledge from a future task.
    pub holdout_ended_ns: u64,
    pub independent_buckets: u16,
    pub exploratory_baseline_mae: f64,
    pub exploratory_trend_mae: f64,
    pub exploratory_two_point_mae: f64,
    pub exploratory_trend_lower_95: f64,
    pub exploratory_two_point_lower_95: f64,
    pub heldout_baseline_mae: f64,
    pub heldout_trend_mae: f64,
    pub heldout_two_point_mae: f64,
}

impl MetaTaskFixture {
    fn valid(&self) -> bool {
        self.task_id > 0
            && self.source.0 > 0
            && self.source_generation > 0
            && self.entity.0 > 0
            && self.descriptor.0 > 0
            && match self.source_family {
                MetaSourceFamily::HostResourceDynamics => {
                    self.source == SourceId(6)
                        && matches!(self.descriptor, DESC_PRESSURE | DESC_APOLLO_CYCLE)
                }
                MetaSourceFamily::ProcessResourceDynamics => {
                    self.source == SourceId(1)
                        && matches!(self.descriptor, DESC_PROCESS_CPU | DESC_PROCESS_MEMORY)
                }
                MetaSourceFamily::NetworkTrafficDynamics => {
                    self.source == SourceId(8) && self.descriptor == DESC_NETWORK_BYTES_PER_SEC
                }
            }
            && self.family != WorkloadClass::Unknown
            && self.training_episode > 0
            && self.holdout_episode > 0
            && self.training_episode != self.holdout_episode
            && self.training_ended_ns > 0
            && self.holdout_began_ns > self.training_ended_ns
            && self.holdout_ended_ns > self.holdout_began_ns
            && self.holdout_ended_ns.saturating_sub(self.holdout_began_ns)
                >= (u64::from(self.independent_buckets).saturating_sub(1))
                    .saturating_mul(5_000_000_000)
            && self.independent_buckets >= MIN_PROSPECTIVE_BUCKETS
            && self.independent_buckets <= 64
            && self.holdout_ended_ns.saturating_sub(self.holdout_began_ns) <= 900_000_000_000
            && [
                self.exploratory_baseline_mae,
                self.exploratory_trend_mae,
                self.exploratory_two_point_mae,
                self.heldout_baseline_mae,
                self.heldout_trend_mae,
                self.heldout_two_point_mae,
            ]
            .iter()
            .all(|v| v.is_finite() && *v >= 0.0 && *v <= MAX_SYNTHETIC_ERROR)
            && [
                self.exploratory_trend_lower_95,
                self.exploratory_two_point_lower_95,
            ]
            .iter()
            .all(|v| v.is_finite() && v.abs() <= MAX_SYNTHETIC_ERROR)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MetaEvaluationError {
    InsufficientTasks,
    InsufficientFamilies,
    InvalidTask,
    DuplicateOrLeakingEpisode,
    UnequalBudget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetaPolicyScore {
    pub policy: MethodSelectionPolicy,
    /// A synthetic task is the unit, NEVER an individual sample in an event.
    pub heldout_tasks: u16,
    pub attempts: u16,
    pub abstentions: u16,
    pub better_than_persistence: u16,
    pub worse_or_equal_to_persistence: u16,
    /// Charged for every heldout task, even when one policy abstains; both
    /// policies have an identical granted computational budget.
    pub charged_budget_units: u32,
    pub heldout_model_error: f64,
    pub heldout_baseline_error: f64,
    pub observed_task_families: u8,
    pub evidence_kind: String,
    pub causal_verified: bool,
    pub promoted_to_core: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetaPolicyComparison {
    pub training_tasks: u16,
    pub heldout_tasks: u16,
    pub heldout_families: u8,
    pub equal_budget_per_policy: u32,
    /// Selection uses ONLY training-task futures, before any heldout task is
    /// scored. It is a synthetic method-policy proposal, never Core authority.
    pub proposed_policy_from_training: Option<MethodSelectionPolicy>,
    pub training_policies: [MetaPolicyScore; 2],
    pub policies: [MetaPolicyScore; 2],
    pub synthetic_fixture_only: bool,
    pub more_field_evidence_required: bool,
}

/// Predeclaration of same budget and task partition across two fixed policies.
/// `training_tasks` checks independence/coverage. It CANNOT be used to tune
/// either policy on a heldout outcome; selectors only see exploratory fields.
pub fn evaluate_synthetic_meta_policies(
    cases: &[MetaTaskFixture],
    budget_per_policy: u32,
) -> Result<MetaPolicyComparison, MetaEvaluationError> {
    if cases.len() < MIN_TOTAL_TASKS || cases.len() > MAX_TASKS {
        return Err(MetaEvaluationError::InsufficientTasks);
    }
    if budget_per_policy == 0 || budget_per_policy != cases.len() as u32 {
        return Err(MetaEvaluationError::UnequalBudget);
    }
    let mut ids = BTreeSet::new();
    let mut episodes = BTreeSet::new();
    let mut exact_series = BTreeSet::new();
    let mut families = BTreeSet::new();
    let mut heldout_families = BTreeSet::new();
    let mut training = 0_u16;
    let mut heldout = 0_u16;
    let mut latest_training_outcome = 0_u64;
    let mut earliest_meta_holdout_training = u64::MAX;
    for task in cases {
        if !task.valid() {
            return Err(MetaEvaluationError::InvalidTask);
        }
        if !ids.insert(task.task_id)
            || !exact_series.insert((
                task.source,
                task.source_generation,
                task.entity,
                task.descriptor,
            ))
            || !episodes.insert(task.training_episode)
            || !episodes.insert(task.holdout_episode)
        {
            return Err(MetaEvaluationError::DuplicateOrLeakingEpisode);
        }
        families.insert(task.source_family);
        match task.partition {
            MetaTaskPartition::Training => {
                training += 1;
                latest_training_outcome = latest_training_outcome.max(task.holdout_ended_ns);
            }
            MetaTaskPartition::Heldout => {
                heldout += 1;
                earliest_meta_holdout_training =
                    earliest_meta_holdout_training.min(task.training_ended_ns);
                heldout_families.insert(task.source_family);
            }
        }
    }
    if families.len() < MIN_FAMILIES || heldout_families.len() < MIN_FAMILIES {
        return Err(MetaEvaluationError::InsufficientFamilies);
    }
    if (heldout as usize) < MIN_HOLDOUT_TASKS || (training as usize) < MIN_HOLDOUT_TASKS {
        return Err(MetaEvaluationError::InsufficientTasks);
    }
    // All labels used to SELECT the policy must predate ALL meta-heldout
    // tasks, not merely the internal train/holdout split of each task.
    if latest_training_outcome >= earliest_meta_holdout_training {
        return Err(MetaEvaluationError::DuplicateOrLeakingEpisode);
    }
    let mut training_scores = [
        empty_score(
            MethodSelectionPolicy::LowestExploratoryMae,
            training,
            families.len(),
        ),
        empty_score(
            MethodSelectionPolicy::ConservativePositiveBound,
            training,
            families.len(),
        ),
    ];
    // The *learning method* itself is chosen on the task-training partition.
    // Never look at a task whose partition is Heldout in this loop.
    for task in cases
        .iter()
        .filter(|case| case.partition == MetaTaskPartition::Training)
    {
        for score in &mut training_scores {
            accumulate_task_score(score, task);
        }
    }
    let proposed_policy_from_training = match (
        training_scores[0].worse_or_equal_to_persistence,
        training_scores[1].worse_or_equal_to_persistence,
    ) {
        (a, b) if a < b => Some(MethodSelectionPolicy::LowestExploratoryMae),
        (a, b) if b < a => Some(MethodSelectionPolicy::ConservativePositiveBound),
        _ => {
            let a = training_scores[0].heldout_model_error;
            let b = training_scores[1].heldout_model_error;
            if a + 1e-9 < b {
                Some(MethodSelectionPolicy::LowestExploratoryMae)
            } else if b + 1e-9 < a {
                Some(MethodSelectionPolicy::ConservativePositiveBound)
            } else {
                None // ties remain unknown, never pick a lucky policy
            }
        }
    };
    let mut scores = [
        empty_score(
            MethodSelectionPolicy::LowestExploratoryMae,
            heldout,
            heldout_families.len(),
        ),
        empty_score(
            MethodSelectionPolicy::ConservativePositiveBound,
            heldout,
            heldout_families.len(),
        ),
    ];
    for score in &mut scores {
        // Same reserved training-task budget, independently of heldout data.
        score.charged_budget_units = u32::from(training);
    }
    // No shared mutable model or adaptive policy parameters: the two
    // selectors see each task's earlier metrics, then only score the later
    // completely distinct holdout task episode.
    let mut heldout_by_family = BTreeMap::<MetaSourceFamily, u16>::new();
    for task in cases
        .iter()
        .filter(|case| case.partition == MetaTaskPartition::Heldout)
    {
        *heldout_by_family.entry(task.source_family).or_default() += 1;
        for score in &mut scores {
            accumulate_task_score(score, task);
        }
    }
    debug_assert_eq!(heldout_by_family.len(), heldout_families.len());
    Ok(MetaPolicyComparison {
        training_tasks: training,
        heldout_tasks: heldout,
        heldout_families: heldout_families.len() as u8,
        equal_budget_per_policy: budget_per_policy,
        proposed_policy_from_training,
        training_policies: training_scores,
        policies: scores,
        synthetic_fixture_only: true,
        more_field_evidence_required: true,
    })
}

fn accumulate_task_score(score: &mut MetaPolicyScore, task: &MetaTaskFixture) {
    score.charged_budget_units += 1;
    score.heldout_baseline_error += task.heldout_baseline_mae;
    let Some(method) = predeclared_choice(score.policy, task) else {
        score.abstentions += 1;
        score.heldout_model_error += task.heldout_baseline_mae;
        return;
    };
    score.attempts += 1;
    let error = match method {
        ExploratoryMethod::OneStepTrend => task.heldout_trend_mae,
        ExploratoryMethod::TwoPointMean => task.heldout_two_point_mae,
    };
    score.heldout_model_error += error;
    if error <= task.heldout_baseline_mae * 0.90 {
        score.better_than_persistence += 1;
    } else {
        score.worse_or_equal_to_persistence += 1;
    }
}

fn empty_score(policy: MethodSelectionPolicy, heldout: u16, families: usize) -> MetaPolicyScore {
    MetaPolicyScore {
        policy,
        heldout_tasks: heldout,
        attempts: 0,
        abstentions: 0,
        better_than_persistence: 0,
        worse_or_equal_to_persistence: 0,
        charged_budget_units: 0,
        heldout_model_error: 0.0,
        heldout_baseline_error: 0.0,
        observed_task_families: families as u8,
        evidence_kind: "synthetic-independent-task-fixture".into(),
        causal_verified: false,
        promoted_to_core: false,
    }
}

fn predeclared_choice(
    policy: MethodSelectionPolicy,
    task: &MetaTaskFixture,
) -> Option<ExploratoryMethod> {
    let cheapest = if task.exploratory_trend_mae <= task.exploratory_two_point_mae {
        ExploratoryMethod::OneStepTrend
    } else {
        ExploratoryMethod::TwoPointMean
    };
    match policy {
        MethodSelectionPolicy::LowestExploratoryMae => {
            let mae = match cheapest {
                ExploratoryMethod::OneStepTrend => task.exploratory_trend_mae,
                ExploratoryMethod::TwoPointMean => task.exploratory_two_point_mae,
            };
            (mae < task.exploratory_baseline_mae).then_some(cheapest)
        }
        MethodSelectionPolicy::ConservativePositiveBound => {
            let trend_supported = task.exploratory_baseline_mae > 1e-9
                && task.exploratory_trend_mae <= task.exploratory_baseline_mae * 0.90
                && task.exploratory_trend_lower_95 > 0.0;
            let mean_supported = task.exploratory_baseline_mae > 1e-9
                && task.exploratory_two_point_mae <= task.exploratory_baseline_mae * 0.90
                && task.exploratory_two_point_lower_95 > 0.0;
            match (trend_supported, mean_supported) {
                (true, true) => Some(cheapest),
                (true, false) => Some(ExploratoryMethod::OneStepTrend),
                (false, true) => Some(ExploratoryMethod::TwoPointMean),
                _ => None,
            }
        }
    }
}

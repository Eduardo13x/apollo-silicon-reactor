//! Real technical-series portfolio, NOT an independent-task experiment.
//! Every input must originate from the owner-only prospective Direct ingress.
//! Distinct series and workload hashes still cannot certify task independence.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::investigation::{
    ExploratoryMethod, InvestigationSummary, InvestigationVerdict, TransferVerdict,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PortfolioState {
    InsufficientRealSeries,
    ContaminatedOrUnverifiable,
    DiagnosticOnly,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchPortfolio {
    pub state: PortfolioState,
    pub real_series: u8,
    pub unscored_or_negative_series: u8,
    pub training_series: u8,
    pub heldout_series: u8,
    pub preferred_training_policy: Option<String>,
    pub training_policy_losses: [u8; 2],
    pub heldout_policy_losses: [u8; 2],
    pub heldout_policy_abstentions: [u8; 2],
    pub fixed_budget_per_policy: u8,
    pub task_independence_verified: bool,
    pub field_generalization_verified: bool,
    pub causal_verified: bool,
    pub promoted_to_core: bool,
}

impl Default for ResearchPortfolio {
    fn default() -> Self {
        Self {
            state: PortfolioState::InsufficientRealSeries,
            real_series: 0,
            unscored_or_negative_series: 0,
            training_series: 0,
            heldout_series: 0,
            preferred_training_policy: None,
            training_policy_losses: [0; 2],
            heldout_policy_losses: [0; 2],
            heldout_policy_abstentions: [0; 2],
            fixed_budget_per_policy: 0,
            task_independence_verified: false,
            field_generalization_verified: false,
            causal_verified: false,
            promoted_to_core: false,
        }
    }
}

fn choose(report: &InvestigationSummary, conservative: bool) -> Option<ExploratoryMethod> {
    let baseline = report.persistence_mae?;
    let trend = report.trend_mae?;
    let mean = report.two_point_mean_mae?;
    let cheapest = if trend <= mean {
        ExploratoryMethod::OneStepTrend
    } else {
        ExploratoryMethod::TwoPointMean
    };
    if !conservative {
        return (trend.min(mean) < baseline).then_some(cheapest);
    }
    let trend_ok = baseline > 1e-9
        && trend <= baseline * 0.9
        && report.improvement_lower_95.is_some_and(|v| v > 0.0);
    let mean_ok = baseline > 1e-9
        && mean <= baseline * 0.9
        && report
            .two_point_improvement_lower_95
            .is_some_and(|v| v > 0.0);
    match (trend_ok, mean_ok) {
        (true, true) => Some(cheapest),
        (true, false) => Some(ExploratoryMethod::OneStepTrend),
        (false, true) => Some(ExploratoryMethod::TwoPointMean),
        _ => None,
    }
}

fn score(reports: &[&InvestigationSummary], conservative: bool) -> (u8, u8) {
    let mut losses = 0;
    let mut abstentions = 0;
    for report in reports {
        let Some(method) = choose(report, conservative) else {
            abstentions += 1;
            continue;
        };
        let error = match method {
            ExploratoryMethod::OneStepTrend => report.transfer_trend_mae,
            ExploratoryMethod::TwoPointMean => report.transfer_mean_mae,
        };
        if error
            .zip(report.transfer_persistence_mae)
            .is_none_or(|(actual, baseline)| actual > 0.9 * baseline)
        {
            losses += 1;
        }
    }
    (losses, abstentions)
}

/// Only owner-supplied completed prospective reports carrying still-live
/// receipts are eligible. A checkpoint does not contain such receipts.
pub(crate) fn evaluate_real_series_portfolio(
    reports: &[InvestigationSummary],
) -> ResearchPortfolio {
    let mut result = ResearchPortfolio::default();
    if reports.len() > 16 {
        result.state = PortfolioState::ContaminatedOrUnverifiable;
        return result;
    }
    // Predeclare a fixed chronological window BEFORE inspecting outcomes:
    // filtering to eight successes would make negative/inconclusive trials
    // disappear and silently introduce a selection-biased meta holdout.
    let mut selected = reports.iter().collect::<Vec<_>>();
    selected.sort_by_key(|r| r.started_ns);
    let selected = &selected[..selected.len().min(8)];
    result.real_series = selected.len() as u8;
    if selected.len() < 8 {
        return result;
    }
    let fully_scored = selected
        .iter()
        .filter(|r| {
            let mut historical = (***r).clone();
            historical.outcome_receipts.clear();
            historical.well_formed_historical()
                && r.status == InvestigationVerdict::BetterThanPersistence
                && matches!(
                    r.transfer_status,
                    Some(
                        TransferVerdict::Supported
                            | TransferVerdict::Rejected
                            | TransferVerdict::Inconclusive
                    )
                )
                && r.transfer_trend_mae.is_some()
                && r.transfer_mean_mae.is_some()
                && r.transfer_independent_outcomes >= 12
                && r.outcome_receipts
                    .iter()
                    .filter(|receipt| receipt.transfer)
                    .count()
                    == usize::from(r.transfer_independent_outcomes)
                && r.outcome_receipts
                    .first()
                    .is_some_and(|receipt| receipt.daemon_epoch > 0)
                && r.outcome_receipts.iter().all(|receipt| {
                    receipt.source == r.source
                        && receipt.source_generation == r.source_generation
                        && receipt.entity == r.entity
                        && receipt.descriptor == r.descriptor
                        && receipt.daemon_epoch == r.outcome_receipts[0].daemon_epoch
                        && receipt.resolved_fact.0 != 0
                        && receipt.issued_sequence < receipt.resolved_sequence
                        && receipt.issued_ns < receipt.resolved_ns
                        && receipt.issued_ns >= r.started_ns
                        && receipt.ingested_ns <= r.updated_ns
                        && receipt.resolved_ns <= receipt.ingested_ns
                        && receipt.baseline_abs_error.is_finite()
                        && receipt.trend_abs_error.is_finite()
                        && receipt.mean_abs_error.is_finite()
                        && receipt.workload_id > 0
                        && if receipt.transfer {
                            r.transfer_workload_id == Some(receipt.workload_id)
                                && r.transfer_context == Some(receipt.workload)
                        } else {
                            r.explored_workload_ids.contains(&receipt.workload_id)
                                && r.explored_contexts.contains(&receipt.workload)
                        }
                })
        })
        .count();
    result.unscored_or_negative_series = (8 - fully_scored) as u8;
    if fully_scored != 8 {
        return result;
    }
    let mut exact_series = BTreeSet::new();
    let mut context_ids = BTreeSet::new();
    let mut resolved_outcomes = BTreeSet::new();
    let origin_epoch = selected[0].outcome_receipts[0].daemon_epoch;
    for r in selected {
        if !exact_series.insert((r.source, r.source_generation, r.entity, r.descriptor))
            || !r
                .explored_workload_ids
                .iter()
                .chain(r.transfer_workload_id.iter())
                .all(|id| context_ids.insert(*id))
            || r.outcome_receipts.iter().any(|receipt| {
                receipt.daemon_epoch != origin_epoch
                    || !resolved_outcomes.insert((
                        receipt.source,
                        receipt.source_generation,
                        receipt.resolved_sequence,
                    ))
            })
        {
            result.state = PortfolioState::ContaminatedOrUnverifiable;
            return result;
        }
    }
    // No task selection from the future: every training outcome must already
    // be complete before any reserved meta-heldout study begins.
    let training = &selected[..4];
    let heldout = &selected[4..8];
    if training
        .iter()
        .map(|r| r.updated_ns)
        .max()
        .unwrap_or(u64::MAX)
        >= heldout.iter().map(|r| r.started_ns).min().unwrap_or(0)
    {
        result.state = PortfolioState::ContaminatedOrUnverifiable;
        return result;
    }
    result.training_series = 4;
    result.heldout_series = 4;
    result.fixed_budget_per_policy = 8;
    let (train_greedy, greedy_abstentions) = score(training, false);
    let (train_conservative, conservative_abstentions) = score(training, true);
    result.training_policy_losses = [train_greedy, train_conservative];
    result.preferred_training_policy = if train_greedy + greedy_abstentions
        < train_conservative + conservative_abstentions
    {
        Some("lowest-exploratory-mae".into())
    } else if train_conservative + conservative_abstentions < train_greedy + greedy_abstentions {
        Some("conservative-positive-bound".into())
    } else {
        None
    };
    let greedy = score(heldout, false);
    let conservative = score(heldout, true);
    result.heldout_policy_losses = [greedy.0, conservative.0];
    result.heldout_policy_abstentions = [greedy.1, conservative.1];
    result.state = PortfolioState::DiagnosticOnly;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::machine_understanding::{
        DescriptorId, EntityId, FactId, ResearchOutcomeReceipt, SourceId, Unit, WorkloadClass,
    };

    // Structural fixtures exercise selection/temporal isolation only. They
    // are NOT field evidence: runtime itself accepts reports exclusively
    // from the authenticated in-process Direct observation pipeline.
    fn synthetic_terminal_series(id: u64) -> InvestigationSummary {
        let started = id * 120_000_000_000;
        let source = SourceId(6);
        let entity = EntityId(id);
        let descriptor = DescriptorId(1);
        let receipts = (0..12_u64)
            .map(|n| {
                let issued_ns = started + 12_000_000_000 + n * 5_000_000_000;
                ResearchOutcomeReceipt {
                    transfer: true,
                    source,
                    source_generation: 1,
                    entity,
                    descriptor,
                    daemon_epoch: 77,
                    workload_id: id * 2,
                    workload: WorkloadClass::Media,
                    issued_sequence: id * 1000 + 100 + n,
                    resolved_sequence: id * 1000 + 101 + n,
                    resolved_fact: FactId(id * 1000 + 101 + n),
                    issued_ns,
                    resolved_ns: issued_ns + 1_000_000_000,
                    ingested_ns: issued_ns + 1_000_000_000,
                    baseline_abs_error: 1.0,
                    trend_abs_error: 0.5,
                    mean_abs_error: 0.7,
                }
            })
            .collect();
        InvestigationSummary {
            id,
            source,
            source_generation: 1,
            entity,
            descriptor,
            unit: Unit::Fraction,
            started_ns: started,
            updated_ns: started + 80_000_000_000,
            issue_context: WorkloadClass::Compiling,
            explored_contexts: vec![WorkloadClass::Compiling],
            explored_workload_ids: vec![id * 2 - 1],
            status: InvestigationVerdict::BetterThanPersistence,
            observations: 13,
            independent_outcomes: 12,
            censored_outcomes: 0,
            contexts_evaluated: 1,
            different_context_outcomes: 0,
            trend_mae: Some(0.5),
            two_point_mean_mae: Some(0.7),
            persistence_mae: Some(1.0),
            improvement_lower_95: Some(0.2),
            improvement_upper_95: Some(0.8),
            two_point_improvement_lower_95: Some(0.1),
            two_point_improvement_upper_95: Some(0.5),
            exploratory_method: Some(ExploratoryMethod::OneStepTrend),
            transfer_status: Some(TransferVerdict::Supported),
            transfer_context: Some(WorkloadClass::Media),
            transfer_workload_id: Some(id * 2),
            transfer_observations: 13,
            transfer_independent_outcomes: 12,
            transfer_censored_outcomes: 0,
            transfer_method_mae: Some(0.5),
            transfer_persistence_mae: Some(1.0),
            transfer_improvement_lower_95: Some(0.2),
            transfer_improvement_upper_95: Some(0.8),
            causal_verified: false,
            admitted: false,
            outcome_receipts: receipts,
            transfer_trend_mae: Some(0.5),
            transfer_mean_mae: Some(0.7),
            transfer_trend_lower: Some(0.2),
            transfer_mean_lower: Some(0.1),
        }
    }

    #[test]
    fn r31_eight_structurally_distinct_series_stay_diagnostic_not_task_verified() {
        let tasks = (1..=8).map(synthetic_terminal_series).collect::<Vec<_>>();
        let score = evaluate_real_series_portfolio(&tasks);
        assert_eq!(score.state, PortfolioState::DiagnosticOnly);
        assert_eq!(score.training_series, 4);
        assert_eq!(score.heldout_series, 4);
        assert_eq!(score.fixed_budget_per_policy, 8);
        assert!(!score.task_independence_verified);
        assert!(!score.field_generalization_verified);
        assert!(!score.causal_verified && !score.promoted_to_core);
    }

    #[test]
    fn r31_no_cherry_picking_negatives_duplicate_series_or_future_training_labels() {
        let mut tasks = (1..=9).map(synthetic_terminal_series).collect::<Vec<_>>();
        tasks[0].outcome_receipts.clear();
        let missing = evaluate_real_series_portfolio(&tasks);
        assert_eq!(missing.state, PortfolioState::InsufficientRealSeries);
        assert_eq!(missing.unscored_or_negative_series, 1);
        assert_eq!(missing.training_series, 0);

        tasks[0] = synthetic_terminal_series(1);
        tasks[1].entity = tasks[0].entity;
        let duplicated_entity = tasks[0].entity;
        for receipt in &mut tasks[1].outcome_receipts {
            receipt.entity = duplicated_entity;
        }
        assert_eq!(
            evaluate_real_series_portfolio(&tasks).state,
            PortfolioState::ContaminatedOrUnverifiable
        );

        tasks[1] = synthetic_terminal_series(2);
        tasks[3].updated_ns = tasks[4].started_ns;
        assert_eq!(
            evaluate_real_series_portfolio(&tasks).state,
            PortfolioState::ContaminatedOrUnverifiable
        );
    }

    #[test]
    fn r40a_receipts_cannot_claim_wrong_workload_epoch_or_reused_future_label() {
        let legitimate = (1..=8).map(synthetic_terminal_series).collect::<Vec<_>>();
        assert_eq!(
            evaluate_real_series_portfolio(&legitimate).state,
            PortfolioState::DiagnosticOnly
        );
        let mut forged = legitimate.clone();
        forged[4].outcome_receipts[0].workload_id = 7777;
        assert_eq!(
            evaluate_real_series_portfolio(&forged).state,
            PortfolioState::InsufficientRealSeries,
            "a transfer receipt cannot inherit the success of a different workload"
        );
        forged = legitimate.clone();
        forged[4].outcome_receipts[0].workload = WorkloadClass::Idle;
        assert_eq!(
            evaluate_real_series_portfolio(&forged).state,
            PortfolioState::InsufficientRealSeries
        );
        forged = legitimate.clone();
        forged[4].outcome_receipts[0].daemon_epoch = 0;
        assert_eq!(
            evaluate_real_series_portfolio(&forged).state,
            PortfolioState::InsufficientRealSeries
        );
        forged = legitimate.clone();
        for receipt in &mut forged[7].outcome_receipts {
            receipt.daemon_epoch = 78;
        }
        assert_eq!(
            evaluate_real_series_portfolio(&forged).state,
            PortfolioState::ContaminatedOrUnverifiable,
            "different daemon epochs are NOT automatically distinct, attested hosts"
        );
        forged = legitimate.clone();
        let reused_sequence = forged[6].outcome_receipts[0].resolved_sequence;
        forged[7].outcome_receipts[0].issued_sequence = reused_sequence - 1;
        forged[7].outcome_receipts[0].resolved_sequence = reused_sequence;
        assert_eq!(
            evaluate_real_series_portfolio(&forged).state,
            PortfolioState::ContaminatedOrUnverifiable,
            "same source/generation future label cannot be scored in two trials"
        );
        forged = legitimate.clone();
        forged[3].outcome_receipts[0].ingested_ns = forged[3].updated_ns + 1;
        assert_eq!(
            evaluate_real_series_portfolio(&forged).state,
            PortfolioState::InsufficientRealSeries,
            "the answer cannot be ingested after the report was marked terminal"
        );
    }
}

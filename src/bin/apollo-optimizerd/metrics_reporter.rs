//! # Metrics Reporter
//!
//! Per-cycle observability and dispatch work extracted from the daemon main loop.
//!
//! ## What this module does
//!
//! Every cycle, after the learning tick completes, the daemon performs three
//! distinct observability/dispatch operations:
//!
//! 1. **`update_learning_metrics`** — Write predictive agent + signal intelligence
//!    fields into the shared `MetricsState` for `GetStatus` consumption.
//!
//! 2. **`merge_cycle_metrics`** — Phase 3: merge `ExecuteOutcomes` into
//!    `MetricsState` and prepare a rate-limited snapshot for the caller.

#![allow(clippy::too_many_arguments)]

use apollo_engine::engine::staleness_ceiling::StalenessCeiling;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::time::{Duration, Instant};

use chrono::Utc;

use apollo_engine::engine::cognitive_runtime::PerformanceAwareness;
use apollo_engine::engine::daemon_helpers::{append_timeline, compute_p95};
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decision_ledger::{DecisionLedger, DecisionLifecycle};
use apollo_engine::engine::execute_actions::ExecuteOutcomes;
use apollo_engine::engine::exploration_scheduler::ExplorationScheduler;
use apollo_engine::engine::intelligence_score::RuntimeAisSnapshot;
use apollo_engine::engine::learning_pipeline::LearningPipeline;
use apollo_engine::engine::local_consolidation::LocalConsolidator;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::model_calibration::{same_prediction_producer, CalibrationProvenance};
use apollo_engine::engine::nars_belief::ArousalState;
use apollo_engine::engine::network_monitor::NetworkMonitor;
use apollo_engine::engine::overflow_guard::OverflowThresholds;
use apollo_engine::engine::pipeline::learning_context::LearningContext;
use apollo_engine::engine::predictive_agent::Intervention;
use apollo_engine::engine::profile_governor::GovernorDecision;
use apollo_engine::engine::signal_intelligence::SignalDigest;
use apollo_engine::engine::telemetry_medallion::{
    EvidenceTier, TelemetryMedallion, WorldModelDecisionForecast, WorldStateDelta,
};
use apollo_engine::engine::types::{BlockerScore, OptimizationProfile, RuntimeMetrics};
use apollo_engine::engine::unified_learning_health::{
    AdviceRecord, ClosureObservation, ClosureOutcome, ExplorationLearningSnapshot,
    HorizonCalibrationInput, LatestResolvedEpisodeSnapshot, UnifiedLearningHealth,
    UnifiedLearningHealthCache, UnifiedLearningInput, UnifiedLearningRevision,
};
use apollo_engine::engine::world_model::WorldModel;

pub fn unified_learning_revision(
    ledger: &DecisionLedger,
    telemetry: &TelemetryMedallion,
    hierarchy: &LocalConsolidator,
    scheduler: &ExplorationScheduler,
) -> UnifiedLearningRevision {
    UnifiedLearningRevision {
        ledger: ledger.revision(),
        ledger_unattributed_applied_total: ledger.unattributed_applied_total(),
        calibration: telemetry.learning_revision(),
        hierarchy: hierarchy.revision(),
        exploration: scheduler.revision(),
        causal: telemetry.causal_dynamics().publication_revision(),
    }
}

pub fn refresh_unified_learning_health(
    cache: &mut UnifiedLearningHealthCache,
    ledger: &DecisionLedger,
    telemetry: &TelemetryMedallion,
    hierarchy: &LocalConsolidator,
    scheduler: &ExplorationScheduler,
) {
    let revision = unified_learning_revision(ledger, telemetry, hierarchy, scheduler);
    cache.refresh(revision, || {
        build_unified_learning_health(ledger, telemetry, hierarchy, scheduler)
    });
}

fn build_unified_learning_health(
    ledger: &DecisionLedger,
    telemetry: &TelemetryMedallion,
    hierarchy: &LocalConsolidator,
    scheduler: &ExplorationScheduler,
) -> UnifiedLearningHealth {
    let calibration = telemetry.model_calibration();
    let authoritative_gold_decision_ids = telemetry.authoritative_gold_decision_ids();
    let mut measured_decision_ids: HashSet<_> =
        authoritative_gold_decision_ids.iter().copied().collect();
    measured_decision_ids.extend(
        telemetry
            .current_machine_recent_evidence()
            .filter_map(|evidence| evidence.decision_id.map(|id| id.0)),
    );
    let mut horizons: BTreeMap<_, (u64, u64, f64, f64, Option<f64>)> = BTreeMap::new();
    let advice_records = calibration
        .records()
        .map(|record| {
            let entry = horizons
                .entry(record.key.horizon)
                .or_insert((0, 0, 0.0, 0.0, None));
            entry.0 = entry.0.saturating_add(record.authority_gold_count);
            entry.1 = entry.1.saturating_add(1);
            entry.2 += record.normalized_mae_ema;
            entry.3 += record.coverage_ema;
            if let Some(brier) = record.brier_ema.filter(|value| value.is_finite()) {
                entry.4 = Some(entry.4.unwrap_or(0.0) + brier);
            }
            AdviceRecord {
                key: record.key.clone(),
                trust: record.trust,
                signed_error: record.signed_error_ema,
                normalized_mae: record.normalized_mae_ema,
                coverage: (record.authority_gold_count > 0).then_some(record.coverage_ema),
                authority_gold_count: record.authority_gold_count,
                model_authority_gold_count: calibration
                    .model_for(&record.key)
                    .map_or(0, |model| model.authority_gold_count),
                current_epoch: true,
            }
        })
        .collect();
    let horizon_calibration = horizons
        .into_iter()
        .map(|(horizon, (count, records, mae, coverage, brier))| {
            let divisor = records.max(1) as f64;
            HorizonCalibrationInput::new(
                horizon,
                count,
                mae / divisor,
                coverage / divisor,
                brier.map(|value| value / divisor),
            )
        })
        .collect();
    let closure_observations = ledger
        .recent()
        .iter()
        .map(|episode| ClosureObservation {
            decision_id: episode.id.0,
            local: episode
                .envelope
                .receipt
                .as_ref()
                .and_then(|receipt| receipt.attribution.as_ref())
                .is_some_and(|attribution| attribution.grants_local_authority())
                || episode
                    .envelope
                    .terminal_attribution
                    .as_ref()
                    .is_some_and(|attribution| attribution.grants_local_authority()),
            outcome: closure_outcome(episode.envelope.lifecycle),
            issued_cycle: episode.envelope.proposed_cycle,
            horizon_cycles: episode
                .envelope
                .predictions
                .iter()
                .map(|prediction| prediction.horizon_cycles)
                .max()
                .unwrap_or(0),
            now_cycle: episode.settled_cycle,
            resolved_evidence: measured_decision_ids.contains(&episode.id.0),
            duplicate: false,
            synthetic_overflow: episode.envelope.action_key == "decision_events:overflow",
        })
        .collect();
    let mut latest_resolved_episodes: Vec<_> = ledger
        .recent()
        .iter()
        .map(|episode| LatestResolvedEpisodeSnapshot {
            present: true,
            id: episode.id.0,
            resolved_cycle: episode.settled_cycle,
            action: episode.envelope.action_key.clone(),
            tier: "ledger".to_string(),
            scope: "local".to_string(),
            authority: episode.authority_eligible,
            treatment: episode
                .envelope
                .exploration
                .as_ref()
                .is_some_and(|meta| meta.treatment),
            control: episode
                .envelope
                .exploration
                .as_ref()
                .is_some_and(|meta| !meta.treatment),
            reverted: episode.envelope.lifecycle == DecisionLifecycle::Reverted,
            expected_utility: episode
                .envelope
                .predictions
                .first()
                .map(|prediction| prediction.expected_utility),
            measured_utility: None,
            quality: None,
            causal_result: String::new(),
            calibration_result: String::new(),
            trust_transition: String::new(),
        })
        .collect();
    latest_resolved_episodes.extend(telemetry.current_machine_recent_evidence().filter_map(
        |evidence| {
            let id = evidence.decision_id?.0;
            let details = evidence.learning_details.as_ref();
            let expected_utility = details
                .map(|details| details.expected_utility)
                .or_else(|| proposer_expected_utility(&evidence.calibration_provenance));
            let authority = details.is_some_and(|details| details.is_authoritative());
            Some(LatestResolvedEpisodeSnapshot {
                present: true,
                id,
                resolved_cycle: evidence.resolved_cycle,
                action: evidence.action_key.clone(),
                tier: match evidence.tier {
                    EvidenceTier::Bronze => "bronze",
                    EvidenceTier::Silver => "silver",
                    EvidenceTier::Gold => "gold",
                }
                .to_string(),
                scope: if authority { "authority" } else { "observed" }.to_string(),
                authority,
                treatment: false,
                control: false,
                reverted: false,
                expected_utility,
                measured_utility: Some(evidence.utility.apollo_utility),
                quality: Some(evidence.quality),
                causal_result: String::new(),
                calibration_result: if authority { "accepted" } else { "observed" }.to_string(),
                trust_transition: String::new(),
            })
        },
    ));
    let view = hierarchy.view();
    let (committed, terminal) = scheduler.learning_counts();
    UnifiedLearningHealth::from_input(UnifiedLearningInput {
        decision_ledger_unattributed_applied_total: ledger.unattributed_applied_total(),
        local_gold_decisions: authoritative_gold_decision_ids.len() as u64,
        authoritative_gold_decision_ids,
        trusted_active_models: telemetry.model_calibration_summary().trusted_models as u64,
        active_models: telemetry.model_calibration_metrics().record_count as u64,
        closure_observations,
        horizon_calibration,
        advice_records,
        hierarchy: apollo_engine::engine::unified_learning_health::HierarchyLearningSnapshot {
            prototypes: view.families_with_evidence as u64,
            consolidations: view.total_consolidations,
            duplicates: 0,
        },
        exploration: ExplorationLearningSnapshot {
            committed,
            deduplicated: terminal.saturating_sub(committed),
            ..ExplorationLearningSnapshot::default()
        },
        latest_resolved_episodes,
        calibration_missing_forecast_total: telemetry
            .model_calibration_metrics()
            .missing_forecast_total,
        ..UnifiedLearningInput::default()
    })
}

fn proposer_expected_utility(provenance: &CalibrationProvenance) -> Option<f64> {
    provenance
        .predictions
        .iter()
        .find(|prediction| same_prediction_producer(&prediction.source, &provenance.proposer))
        .or_else(|| provenance.predictions.first())
        .map(|prediction| prediction.expected_utility)
}

fn closure_outcome(lifecycle: DecisionLifecycle) -> ClosureOutcome {
    match lifecycle {
        DecisionLifecycle::Applied => ClosureOutcome::Applied,
        DecisionLifecycle::Rejected => ClosureOutcome::Rejected,
        DecisionLifecycle::Vetoed => ClosureOutcome::Vetoed,
        DecisionLifecycle::Blocked => ClosureOutcome::Blocked,
        DecisionLifecycle::Failed => ClosureOutcome::Failed,
        DecisionLifecycle::NoOp => ClosureOutcome::NoOp,
        DecisionLifecycle::Reverted => ClosureOutcome::Reverted,
        DecisionLifecycle::Expired => ClosureOutcome::Expired,
        DecisionLifecycle::Proposed | DecisionLifecycle::Executing | DecisionLifecycle::Settled => {
            ClosureOutcome::Pending
        }
    }
}

fn project_resolved_world_trace(
    metrics: &mut RuntimeMetrics,
    observed: WorldStateDelta,
    forecast: Option<WorldModelDecisionForecast>,
    prediction_error: Option<WorldStateDelta>,
    bellman_target: Option<f64>,
) {
    metrics.last_episode_observed_state_vector = observed.values().to_vec();
    metrics.last_episode_observed_state_axes = observed.observed_axes;

    metrics.last_episode_world_forecast_available = false;
    metrics.last_episode_world_baseline_vector.clear();
    metrics.last_episode_world_baseline_axes = 0;
    metrics.last_episode_world_action_vector.clear();
    metrics.last_episode_world_action_axes = 0;
    metrics
        .last_episode_world_action_minus_baseline_vector
        .clear();
    metrics.last_episode_world_action_minus_baseline_axes = 0;
    metrics.last_episode_world_supported_axes = 0;
    metrics.last_episode_world_empirical_support = 0.0;
    metrics.last_episode_world_transition_calibration_risk = 0.0;
    metrics.last_episode_world_decision_value_support = 0.0;
    metrics.last_episode_world_decision_value_calibration_risk = 0.0;
    metrics.last_episode_world_decision_value_calibrated = false;
    metrics.last_episode_world_model_influence = 0.0;
    metrics.last_episode_world_out_of_support = false;
    metrics.last_episode_world_authoritative = false;
    if let Some(forecast) = forecast {
        metrics.last_episode_world_forecast_available = true;
        metrics.last_episode_world_baseline_vector = forecast.baseline_forecast.values().to_vec();
        metrics.last_episode_world_baseline_axes = forecast.baseline_forecast.observed_axes;
        metrics.last_episode_world_action_vector = forecast.action_forecast.values().to_vec();
        metrics.last_episode_world_action_axes = forecast.action_forecast.observed_axes;
        metrics.last_episode_world_action_minus_baseline_vector =
            forecast.action_minus_baseline.values().to_vec();
        metrics.last_episode_world_action_minus_baseline_axes =
            forecast.action_minus_baseline.observed_axes;
        metrics.last_episode_world_supported_axes = forecast.supported_axes;
        metrics.last_episode_world_empirical_support = forecast.empirical_support;
        metrics.last_episode_world_transition_calibration_risk =
            forecast.transition_calibration_risk;
        metrics.last_episode_world_decision_value_support = forecast.decision_value_support;
        metrics.last_episode_world_decision_value_calibration_risk =
            forecast.decision_value_calibration_risk;
        metrics.last_episode_world_decision_value_calibrated = forecast.decision_value_calibrated;
        metrics.last_episode_world_model_influence = forecast.model_influence;
        metrics.last_episode_world_out_of_support = forecast.out_of_support;
        metrics.last_episode_world_authoritative = forecast.authoritative;
    }

    metrics.last_episode_world_prediction_error_available = false;
    metrics.last_episode_world_prediction_error_vector.clear();
    metrics.last_episode_world_prediction_error_axes = 0;
    if let Some(error) = prediction_error {
        metrics.last_episode_world_prediction_error_available = true;
        metrics.last_episode_world_prediction_error_vector = error.values().to_vec();
        metrics.last_episode_world_prediction_error_axes = error.observed_axes;
    }
    metrics.last_episode_world_bellman_target_available = bellman_target.is_some();
    metrics.last_episode_world_bellman_target = bellman_target.unwrap_or(0.0);
}

fn publish_world_model_metrics(
    metrics: &mut RuntimeMetrics,
    telemetry_medallion: &TelemetryMedallion,
    world_model: &WorldModel,
) {
    let context = telemetry_medallion.metrics();
    metrics.world_model_context_bronze_total = context.bronze_total;
    metrics.world_model_context_silver_total = context.silver_total;
    metrics.world_model_context_gold_total = context.gold_total;
    metrics.world_model_context_rejected_total = context.rejected_total;
    metrics.world_model_context_non_finite_total = context.non_finite_total;
    metrics.world_model_context_range_total = context.range_total;
    metrics.world_model_context_stale_total = context.stale_total;
    metrics.world_model_context_temporal_total = context.temporal_total;
    metrics.world_model_context_foreign_total = context.foreign_total;
    metrics.world_model_context_coherence_total = context.coherence_total;
    metrics.world_model_context_top_rejected_field = context
        .top_rejected_field
        .map(|field| field.as_str().to_string())
        .unwrap_or_default();
    metrics.world_model_context_top_rejected_field_total = context.top_rejected_field_total;
    if let Some(violation) = context.last_field_violation {
        metrics.world_model_context_last_rejected_field = violation.field.as_str().to_string();
        metrics.world_model_context_last_rejected_reason = violation.reason.as_str().to_string();
        metrics.world_model_context_last_rejected_value =
            violation.value.is_finite().then_some(violation.value);
    }
    metrics.world_model_context_local_gold_total = context.local_gold_total;
    metrics.world_model_context_current_tier = context.current_tier.as_str().to_string();
    metrics.world_model_context_authority_phase =
        world_model.authority_phase().as_str().to_string();
    metrics.world_model_context_quality = context.mean_quality;
    metrics.world_model_actuator_issued_total = context.actuator_issued_total;
    metrics.world_model_actuator_pending_total = context.actuator_pending_total;
    metrics.world_model_actuator_bronze_total = context.actuator_bronze_total;
    metrics.world_model_actuator_silver_total = context.actuator_silver_total;
    metrics.world_model_actuator_gold_total = context.actuator_gold_total;
    metrics.world_model_actuator_gold_candidates_total = context.actuator_gold_candidates_total;
    metrics.world_model_actuator_gold_quality_pass_total = context.actuator_gold_quality_pass_total;
    metrics.world_model_actuator_gold_fail_non_finite =
        context.actuator_gold_quality_fail_by_reason.non_finite;
    metrics.world_model_actuator_gold_fail_no_counterfactual = context
        .actuator_gold_quality_fail_by_reason
        .unidentified_counterfactual;
    metrics.world_model_actuator_gold_fail_confounded =
        context.actuator_gold_quality_fail_by_reason.confounded;
    metrics.world_model_actuator_gold_fail_insufficient_quality = context
        .actuator_gold_quality_fail_by_reason
        .insufficient_quality;
    metrics.world_model_actuator_gold_fail_non_local = context
        .actuator_gold_quality_fail_by_reason
        .non_local_provenance;
    metrics.world_model_actuator_gold_fail_distill_confounded = context
        .actuator_gold_quality_fail_by_reason
        .distill_confounded;
    metrics.world_model_actuator_gold_fail_distill_idle_qos = context
        .actuator_gold_quality_fail_by_reason
        .distill_idle_qos;
    metrics.world_model_actuator_gold_fail_distill_unused =
        context.actuator_gold_quality_fail_by_reason.distill_unused;
    metrics.world_model_actuator_gold_fail_distill_failed =
        context.actuator_gold_quality_fail_by_reason.distill_failed;
    metrics.world_model_actuator_gold_fail_pending_capacity = context
        .actuator_gold_quality_fail_by_reason
        .pending_capacity;
    metrics.world_model_actuator_positive_outcomes_total = context.actuator_positive_outcomes_total;
    metrics.world_model_actuator_negative_outcomes_total = context.actuator_negative_outcomes_total;
    metrics.world_model_actuator_recovery_outcomes_total = context.actuator_recovery_outcomes_total;
    metrics.world_model_performance_samples_eligible_total =
        context.performance_samples_eligible_total;
    metrics.world_model_performance_samples_consumed_total =
        context.performance_samples_consumed_total;
    metrics.world_model_gold_distill_labeled_total =
        telemetry_medallion.gold_distill_labeled_total();
    metrics.world_model_gold_distill_demoted_total =
        telemetry_medallion.gold_distill_demoted_total();
    metrics.world_model_gold_distill_failed_total = telemetry_medallion.gold_distill_failed_total();
    metrics.world_model_gold_distill_unlabeled_stored =
        telemetry_medallion.unlabeled_stored_gold_len();
    metrics.world_model_gold_distill_pending = telemetry_medallion.pending_distill_len() as u64;
    metrics.world_model_actuator_effective_total = context.actuator_effective_total;
    metrics.world_model_actuator_rejected_total = context.actuator_rejected_total;
    metrics.world_model_actuator_expired_total = context.actuator_expired_total;
    metrics.observed_outcomes_dropped_total = context.observed_outcomes_dropped.lifetime;
    metrics.observed_outcomes_dropped_last_5m = context.observed_outcomes_dropped.last_5m;
    metrics.closed_loop = telemetry_medallion.closed_loop_snapshot();
    debug_assert!(
        metrics.closed_loop.lifetime_reconciles,
        "closed-loop funnel must reconcile wherever it is published"
    );
    metrics.world_model_actuator_quality = context.actuator_mean_quality;
    metrics.world_model_actuator_mean_utility = context.actuator_mean_utility;
    metrics.world_model_apollo_utility = context.apollo_utility_ema;
    metrics.world_model_decision_credit_sources = context.decision_credit_sources;
    metrics.world_model_decision_credit_leader = telemetry_medallion
        .decision_credit_leader()
        .map(|(source, _)| source.to_string())
        .unwrap_or_default();
    metrics.world_model_decision_credit_leader_score = context.decision_credit_leader_score;
    metrics.world_model_decision_credit_leader_accuracy = context.decision_credit_leader_accuracy;
    metrics.world_model_decision_credit_leader_observations =
        context.decision_credit_leader_observations;
    if let Some(evidence) = telemetry_medallion.recent_actuator_evidence().back() {
        metrics.suppress_foreign_generation_episode();
        if apollo_engine::engine::types::episode_belongs_to_current_generation(
            evidence.resolved_cycle,
            metrics.cycles,
        ) && evidence.resolved_cycle > metrics.last_episode_resolved_cycle
        {
            metrics.last_episode_id = evidence.id;
            metrics.last_episode_gain_decision_id =
                evidence.decision_id.map(|id| id.0).unwrap_or(0);
            metrics.last_episode_resolved_cycle = evidence.resolved_cycle;
            metrics.last_episode_action = evidence.action_key.clone();
            metrics.last_episode_target = evidence.target.clone();
            metrics.last_episode_tier = match evidence.tier {
                apollo_engine::engine::telemetry_medallion::EvidenceTier::Bronze => "bronze",
                apollo_engine::engine::telemetry_medallion::EvidenceTier::Silver => "silver",
                apollo_engine::engine::telemetry_medallion::EvidenceTier::Gold => "gold",
            }
            .to_string();
            metrics.last_episode_quality = evidence.quality;
            metrics.last_episode_utility = evidence.net_utility_delta;
            metrics.last_episode_latency_improvement = evidence.perceptual_latency_improvement;
            metrics.last_episode_system_gain = evidence.utility.system_gain;
            metrics.last_episode_human_gain = evidence.utility.human_gain;
            metrics.last_episode_intervention_cost = evidence.utility.intervention_cost;
            metrics.last_episode_apollo_utility = evidence.utility.apollo_utility;
            metrics.last_episode_proposer = evidence.attribution.proposer.clone();
            metrics.last_episode_supporters = evidence.attribution.supporters.clone();
            metrics.last_episode_vetoes = evidence.attribution.vetoes.clone();
            metrics.last_episode_predicted_gain = evidence.attribution.predicted_gain;
            metrics.last_episode_provenance = match evidence.provenance {
                apollo_engine::engine::telemetry_medallion::EvidenceProvenance::ObservedLocal => {
                    "observed_local"
                }
                apollo_engine::engine::telemetry_medallion::EvidenceProvenance::SyntheticCounter => {
                    "synthetic_counter"
                }
                apollo_engine::engine::telemetry_medallion::EvidenceProvenance::GpuImagined => {
                    "gpu_imagined"
                }
                apollo_engine::engine::telemetry_medallion::EvidenceProvenance::ModelCounterfactual => {
                    "model_counterfactual"
                }
                apollo_engine::engine::telemetry_medallion::EvidenceProvenance::Advisory => {
                    "advisory"
                }
                apollo_engine::engine::telemetry_medallion::EvidenceProvenance::LegacyUnknown => {
                    "legacy_unknown"
                }
            }
            .to_string();
            metrics.last_episode_effective = evidence.effective;
            metrics.last_episode_confounder_count = u32::from(evidence.confounder_count);
            project_resolved_world_trace(
                metrics,
                evidence.net_state_delta,
                evidence.attribution.world_model_forecast,
                evidence.world_model_state_prediction_error,
                evidence.world_model_bellman_target,
            );
        }
    }
    metrics.world_model_gpu_bronze_total = context.gpu_prediction_bronze_total;
    metrics.world_model_gpu_silver_total = context.gpu_prediction_silver_total;
    metrics.world_model_gpu_gold_total = context.gpu_prediction_gold_total;
    metrics.world_model_gpu_rejected_total = context.gpu_prediction_rejected_total;
    metrics.world_model_gpu_evicted_total = context.gpu_prediction_evicted_total;
    metrics.world_model_gpu_unused_total = context.gpu_prediction_unused_total;
    metrics.world_model_gpu_bronze_rejected_total = context.gpu_prediction_bronze_rejected_total;
    metrics.world_model_gpu_unclassified_rejections =
        context.gpu_prediction_unclassified_rejections;
    metrics.world_model_gpu_pending_total = context.gpu_prediction_pending_total;
    metrics.world_model_gpu_calibrated_models = context.gpu_prediction_calibrated_models;
    metrics.world_model_gpu_calibration_mae = context.gpu_prediction_mean_absolute_error;
    metrics.world_model_gpu_calibration_brier = context.gpu_prediction_mean_brier;
    metrics.world_model_gpu_calibration_quality = context.gpu_prediction_mean_quality;
    metrics.world_model_counterfactual_issued_total = context.controlled_holdout_issued_total;
    metrics.world_model_counterfactual_pending_total = context.controlled_holdout_pending_total;
    metrics.world_model_counterfactual_resolved_total = context.controlled_holdout_resolved_total;
    metrics.world_model_counterfactual_rejected_total = context.controlled_holdout_rejected_total;
    metrics.world_model_counterfactual_would_help_total =
        context.controlled_holdout_would_help_total;
    metrics.world_model_counterfactual_control_utility =
        context.controlled_holdout_mean_control_utility;
    metrics.world_model_actuator_known_models = world_model.utility_known_actions() as u64;
    metrics.world_model_actuator_ready_models = world_model.utility_ready_actions() as u64;
    let readiness = world_model.utility_readiness_breakdown();
    metrics.world_model_readiness_no_gold = readiness.no_current_gold;
    metrics.world_model_readiness_immature = readiness.immature;
    metrics.world_model_readiness_dormant = readiness.dormant;
    metrics.world_model_action_model_len = context.action_model_len;
    metrics.world_model_action_model_capacity = context.action_model_capacity;
    metrics.world_model_action_model_evictions_total = context.action_model_evictions_total;
    metrics.world_model_action_model_births_total = context.action_model_births_total;
    metrics.world_model_evidence_updates_total = context.action_model_evidence_updates_total;
    metrics.world_model_last_evidence_cycle = context.action_model_last_evidence_cycle;
    metrics.world_model_readiness_low_quality = readiness.low_quality;
    metrics.world_model_readiness_stale = readiness.stale;
    metrics.world_model_readiness_foreign = readiness.foreign_installation;
    metrics.world_model_readiness_hardware = readiness.hardware_mismatch;
    metrics.world_model_readiness_uncertain = readiness.uncertain_interval;
    metrics.world_model_family_known_models = world_model.utility_known_families() as u64;
    metrics.world_model_family_ready_models = world_model.utility_ready_families() as u64;
    metrics.world_model_actuator_families = telemetry_medallion
        .family_stats()
        .iter()
        .map(
            |(family, stats)| apollo_engine::engine::types::ActuatorEvidenceStatus {
                family: family.as_str().to_string(),
                issued: stats.issued_total,
                resolved: stats.resolved_total,
                gold: stats.gold_total,
                effective: stats.effective_total,
                rejected: stats.rejected_total,
                expired: stats.expired_total,
                mean_quality: if stats.resolved_total == 0 {
                    0.0
                } else {
                    (stats.quality_sum / stats.resolved_total as f64).clamp(0.0, 1.0)
                },
                mean_utility: if stats.resolved_total == 0 {
                    0.0
                } else {
                    (stats.utility_sum / stats.resolved_total as f64).clamp(-1.0, 1.0)
                },
            },
        )
        .collect();
    metrics.world_model_curated_actions = world_model.known_actions() as u64;
    metrics.experience_dynamics = world_model.experience_status();
    metrics.world_model_ready_actions = world_model.ready_actions() as u64;
    metrics.world_model_gold_evidence = world_model.curated_observations();
    metrics.world_model_contextual_actions = world_model.contextual_actions() as u64;
    metrics.world_model_data_quality = world_model.mean_data_quality();
    let (causal_refreshes, causal_hits, utility_refreshes, utility_hits) =
        world_model.cache_stats();
    metrics.world_model_causal_refreshes = causal_refreshes;
    metrics.world_model_causal_cache_hits = causal_hits;
    metrics.world_model_utility_refreshes = utility_refreshes;
    metrics.world_model_utility_cache_hits = utility_hits;
    metrics.world_model_episodic_memory_samples = world_model.episodic_memory_samples() as u64;
    metrics.world_model_episodic_memory_families = world_model.episodic_memory_families() as u64;
    let dynamics = world_model.causal_dynamics_metrics();
    metrics.world_model_dynamics_phase = dynamics.phase.as_str().to_string();
    metrics.world_model_dynamics_action_models = dynamics.action_models;
    metrics.world_model_dynamics_ready_models = dynamics.ready_models;
    metrics.world_model_dynamics_ranking_models = dynamics.ranking_eligible_models;
    metrics.world_model_dynamics_authoritative_models = dynamics.authoritative_models;
    metrics.world_model_dynamics_baseline_models = dynamics.baseline_models;
    metrics.world_model_dynamics_baseline_ready_models = dynamics.baseline_ready_models;
    metrics.world_model_dynamics_gold_updates = dynamics.gold_action_updates;
    metrics.world_model_dynamics_no_action_updates = dynamics.no_action_updates;
    metrics.world_model_dynamics_validation_samples = dynamics.validation_samples;
    metrics.world_model_dynamics_validation_mae = dynamics.validation_mae;
    metrics.world_model_dynamics_validation_coverage = dynamics.validation_coverage;
    metrics.world_model_dynamics_publication_revision = dynamics.publication_revision;
}

/// Update predictive agent + signal intelligence metrics for status reporting.
///
/// Locks `state.metrics` once, updates all learning-observable fields, then
/// releases the lock. The caller should not hold the lock when calling.
pub fn update_learning_metrics<'a>(
    state: &SharedState,
    lctx: &LearningContext<'a>,
    signal_digest: &SignalDigest,
    agent_intervention: &Intervention,
    arousal_state: &ArousalState,
    learning_pipeline: &LearningPipeline,
    telemetry_medallion: &TelemetryMedallion,
    world_model: &WorldModel,
    unified_learning_health: &UnifiedLearningHealth,
) {
    let mut m = state.metrics.lock_recover();
    m.metrics.predictive_agent_active = lctx.predictive_agent.is_active();
    m.metrics.predictive_agent_cycles = lctx.predictive_agent.total_cycles();
    m.metrics.predictive_agent_arm_pulls = lctx.predictive_agent.arm_pulls();
    m.metrics.predictive_agent_arm_avg_rewards = lctx.predictive_agent.arm_avg_rewards();
    m.metrics.predictive_agent_last_intervention = format!("{agent_intervention:?}");
    m.metrics.predictive_agent_pending_outcomes = lctx.predictive_agent.pending_outcome_count();
    m.metrics.predictive_agent_resolved_outcomes = lctx.predictive_agent.resolved_outcomes();
    let medallion = learning_pipeline.medallion_metrics();
    m.metrics.learning_bronze_total = medallion.bronze_total;
    m.metrics.learning_silver_total = medallion.silver_total;
    m.metrics.learning_gold_total = medallion.gold_total;
    m.metrics.learning_rejected_total = medallion.rejected_total;
    m.metrics.learning_invalid_total = medallion.invalid_total;
    m.metrics.learning_duplicate_total = medallion.duplicate_total;
    m.metrics.learning_data_quality = medallion.mean_quality;
    m.metrics.learning_gold_rate = medallion.gold_rate;
    publish_world_model_metrics(&mut m.metrics, telemetry_medallion, world_model);
    unified_learning_health.publish_to(&mut m.metrics);
    m.metrics.si_pressure_smooth = signal_digest.pressure_smooth;
    m.metrics.si_pressure_velocity = signal_digest.pressure_velocity;
    m.metrics.si_p_oom_30s = signal_digest.p_oom_30s;
    m.metrics.si_urgency = signal_digest.urgency;
    if signal_digest.regime_shift_up {
        m.metrics.si_regime_shifts += 1;
    }
    m.metrics.si_monopoly_risk = signal_digest.monopoly_risk;
    m.metrics.si_entropy_anomaly = signal_digest.entropy_anomaly;
    m.metrics.si_stability_regime = signal_digest.stability_regime as u8;
    // Cable 4: top_causal_pairs() → expose in metrics for observability.
    m.metrics.causal_pairs = lctx
        .outcome_tracker
        .top_causal_pairs(5)
        .iter()
        .map(|(a, b, c)| format!("{a} + {b} ({c})"))
        .collect();
    m.metrics.natural_drift = lctx.outcome_tracker.natural_drift();
    m.metrics.short_drift_velocity = lctx.outcome_tracker.pressure_velocity_short();
    m.metrics.nars_drift_score = lctx.outcome_tracker.nars_drift_score();
    m.metrics.nars_drifted_beliefs = lctx.outcome_tracker.drift_detector.drifted_count;
    m.metrics.nars_beliefs_total = lctx.outcome_tracker.drift_detector.len();
    m.metrics.arousal_level = arousal_state.level;
    m.metrics.arousal_zone = arousal_state.zone().to_string();
    m.metrics.experience_memory_size = lctx.outcome_tracker.experience.len();
    m.metrics.causal_slow_horizon_count = lctx.causal_graph.slow_horizon_count();
    m.metrics.causal_mechanism_count = lctx.causal_graph.mechanism_count();
    // Top mechanism summaries for observability.
    m.metrics.causal_mechanisms = lctx
        .causal_graph
        .solid_edges_by_impact()
        .iter()
        .take(5)
        .filter_map(|e| {
            if e.mechanism.observations >= 3 {
                let m_type = e.mechanism.primary();
                let detail = match m_type {
                    "rss" => format!("−{:.0}MB", e.mechanism.rss_delta_mb),
                    "cpu" => format!("−{:.0}%", e.mechanism.cpu_delta_pct),
                    "swap" => format!("−{:.0}MB", e.mechanism.swap_delta_mb),
                    _ => "?".to_string(),
                };
                Some(format!("{} via {} ({})", e.cause, m_type, detail))
            } else {
                None
            }
        })
        .collect();
    // Causal effect average: mean impact_score across solid causal edges.
    // This is a real signal (confidence × avg_delta from observed pressure drops)
    // instead of the previous synthetic (effectiveness × 0.05) heuristic.
    m.metrics.causal_effect_avg = {
        let solid = lctx.causal_graph.solid_edges();
        if solid.is_empty() {
            0.0
        } else {
            let sum: f64 = solid.iter().map(|e| e.impact_score() as f64).sum();
            sum / solid.len() as f64
        }
    };
    // HRPO / Dr. Zero metrics
    m.metrics.dr_zero_self_challenge = lctx.outcome_tracker.self_challenge_score();
    m.metrics.dr_zero_groups = lctx
        .outcome_tracker
        .hop_group_summary()
        .iter()
        .map(|(hop, eff, count, pred_err)| {
            format!(
                "{:?}(eff={:.0}% n={} err={:.2})",
                hop,
                eff * 100.0,
                count,
                pred_err
            )
        })
        .collect();
    m.metrics.dr_zero_exploration = lctx
        .outcome_tracker
        .exploration_needed()
        .iter()
        .map(|(hop, err)| format!("{hop:?}(err={err:.2})"))
        .collect();
}

/// How often to flush runtime_metrics.json to disk.
/// At 300ms/cycle the file would otherwise be written ~3/s (73KB/s with
/// atomic-write overhead), hitting macOS's daily 2GB write budget in ~8h.
/// Writing every 25 cycles (~7.5s) reduces disk I/O by 25x.
/// How stale `runtime_metrics.json` may get. The 11 KB atomic write at every
/// 300 ms cycle was 73 KB/s, past macOS's ~24.86 KB/s daily budget for a
/// background daemon, so it has always been rate-limited — but the limit used
/// to be a cycle count, which stopped meaning 7.5 s the moment the budget
/// stretched the cycle period, and before that the continuity budget could
/// revoke the write entirely. Both failures are the same shape, and
/// `StalenessCeiling` is the shape's name.
static METRICS_CEILING: StalenessCeiling = StalenessCeiling::new(7_500, 30_000);

/// How often to recompute the Apollo Intelligence Score. The computation reads
/// and parses several persisted learning files, so it runs on a dedicated
/// worker instead of extending the control-loop tail.
const AIS_COMPUTE_EVERY_N_CYCLES: u64 = 120;
/// Two missed normal refresh windows makes AIS diagnostic context stale. The
/// score remains visible in telemetry, but the Unified Core must not treat it
/// as current metacognition after this age.
pub const AIS_FRESHNESS_MAX_CYCLES: u64 = AIS_COMPUTE_EVERY_N_CYCLES * 2;

pub fn ais_snapshot_is_fresh(current_cycle: u64, updated_cycle: u64) -> bool {
    updated_cycle > 0
        && updated_cycle <= current_cycle
        && current_cycle.saturating_sub(updated_cycle) <= AIS_FRESHNESS_MAX_CYCLES
}

pub fn performance_awareness(metrics: &RuntimeMetrics) -> Option<PerformanceAwareness> {
    let positive_metric = |value: f64| {
        let value = value as f32;
        (value.is_finite() && value > 0.0).then_some(value)
    };
    let unit_metric = |value: f64| {
        let value = value as f32;
        (value.is_finite() && (0.0..=1.0).contains(&value)).then_some(value)
    };
    let benchmark_active = metrics.rsi.enabled
        && metrics.rsi.candidate_id != 0
        && (metrics.rsi.canary_windows > 0
            || matches!(
                metrics.rsi.lifecycle.as_str(),
                "canary-pending"
                    | "canary-running"
                    | "evidence-pending"
                    | "survival-pending"
                    | "promotion-pending"
            ));
    let completed_window_available = benchmark_active
        && metrics.rsi.canary_windows > 0
        && metrics.rsi.canary_control_cycles > 0
        && metrics.rsi.canary_treatment_cycles > 0;
    PerformanceAwareness::try_new(
        positive_metric(metrics.p95_cycle_ms)?,
        metrics.fluidity_degraded,
        benchmark_active,
        completed_window_available
            .then(|| positive_metric(metrics.rsi.canary_control_p95_ms))
            .flatten(),
        completed_window_available
            .then(|| positive_metric(metrics.rsi.canary_treatment_p95_ms))
            .flatten(),
        completed_window_available
            .then(|| unit_metric(metrics.rsi.canary_control_fluidity))
            .flatten(),
        completed_window_available
            .then(|| unit_metric(metrics.rsi.canary_treatment_fluidity))
            .flatten(),
        metrics.rsi.canary_control_cycles,
        metrics.rsi.canary_treatment_cycles,
        metrics.rsi.canary_windows,
        metrics.rsi.canary_windows_needed,
        metrics.rsi.canary_control_thermal,
        metrics.rsi.canary_treatment_thermal,
    )
    .ok()
}

fn ais_snapshot_matches_epoch(snapshot: &RuntimeAisSnapshot, daemon_epoch: u64) -> bool {
    snapshot.source_epoch != 0 && snapshot.source_epoch == daemon_epoch
}

pub struct AisRuntimeWorker {
    request_tx: SyncSender<()>,
    result_rx: Receiver<Option<RuntimeAisSnapshot>>,
    request_in_flight: bool,
}

impl AisRuntimeWorker {
    pub fn spawn() -> Self {
        Self::spawn_with(apollo_engine::engine::intelligence_score::compute_runtime_ais_snapshot)
    }

    fn spawn_with<F>(compute: F) -> Self
    where
        F: Fn() -> Option<RuntimeAisSnapshot> + Send + 'static,
    {
        let (request_tx, request_rx) = mpsc::sync_channel::<()>(1);
        let (result_tx, result_rx) = mpsc::channel::<Option<RuntimeAisSnapshot>>();
        std::thread::Builder::new()
            .name("apollo-ais".to_string())
            .spawn(move || {
                while request_rx.recv().is_ok() {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&compute))
                        .ok()
                        .flatten();
                    if result_tx.send(result).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn AIS runtime worker");

        Self {
            request_tx,
            result_rx,
            request_in_flight: false,
        }
    }

    /// Poll a completed score without blocking and schedule the next refresh.
    /// Cycle 1 gives the dashboard a fast warm start from persisted evidence.
    fn poll_and_schedule(
        &mut self,
        cycle_count: u64,
        allow_periodic_refresh: bool,
    ) -> Option<RuntimeAisSnapshot> {
        let mut latest = None;
        loop {
            match self.result_rx.try_recv() {
                Ok(result) => {
                    self.request_in_flight = false;
                    if result.is_some() {
                        latest = result;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.request_in_flight = false;
                    break;
                }
            }
        }

        // Status telemetry stays off-thread. Parking deep models must not
        // freeze AIS at the cycle-1 warm start: an idle host parks for
        // tens of thousands of cycles, and a deploy then looks like an
        // AIS crash when that first snapshot never refreshes. Cycle 5
        // rereads after the new process has written its own metrics.
        let _ = allow_periodic_refresh;
        let warm_start_due = cycle_count == 1 || cycle_count == 5;
        let periodic_refresh_due = cycle_count.is_multiple_of(AIS_COMPUTE_EVERY_N_CYCLES);
        let should_schedule = warm_start_due || periodic_refresh_due;
        if should_schedule && !self.request_in_flight {
            match self.request_tx.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => self.request_in_flight = true,
                Err(TrySendError::Disconnected(())) => self.request_in_flight = false,
            }
        }
        latest
    }
}

#[cfg(test)]
#[test]
fn completed_cycle_p95_keeps_the_tail_and_bounds_the_window() {
    let mut metrics = RuntimeMetrics::default();
    for _ in 0..120 {
        record_completed_cycle(&mut metrics, Duration::from_millis(40));
    }
    for _ in 0..12 {
        record_completed_cycle(&mut metrics, Duration::from_millis(90));
    }
    assert_eq!(metrics.cycle_durations_ms.len(), 120);
    assert_eq!(metrics.p95_cycle_ms, 90.0);
    assert_eq!(metrics.daemon_cycle_p95_ms, metrics.p95_cycle_ms);
}

pub(super) fn record_completed_cycle(metrics: &mut RuntimeMetrics, elapsed: Duration) {
    while metrics.cycle_durations_ms.len() >= 120 {
        metrics.cycle_durations_ms.pop_front();
    }
    metrics
        .cycle_durations_ms
        .push_back(elapsed.as_millis() as u64);
    let p95 = compute_p95(metrics.cycle_durations_ms.make_contiguous());
    metrics.p95_cycle_ms = p95;
    metrics.daemon_cycle_p95_ms = p95;
}

/// Phase 3: Merge execution outcomes into metrics and write to disk.
///
/// Acquires `state.metrics` once, merges all `exec_outcomes` counters, records
/// timing, profile transitions, and RL metrics, then writes the snapshot to disk.
///
/// # Mutated locals (via `&mut`)
/// - `override_was_active` — updated to reflect current override state
/// - `critical_failure_timestamps` — rolling 3-minute failure window
#[allow(clippy::too_many_arguments)]
pub fn merge_cycle_metrics<'a>(
    state: &SharedState,
    exec_outcomes: &ExecuteOutcomes,
    network_monitor: &NetworkMonitor,

    decision_blockers: &[BlockerScore],
    current_profile: OptimizationProfile,
    governor_decision: &GovernorDecision,
    lctx: &LearningContext<'a>,
    ais_worker: &mut AisRuntimeWorker,
    overflow_thresholds: &OverflowThresholds,

    reactor_weight: f64,
    override_was_active: &mut bool,
    critical_failure_timestamps: &mut Vec<Instant>,
    timeline_path: &Path,
    cycle_count: u64,
    daemon_epoch: u64,
    in_sleep: bool,
    optional_work_allowed: bool,
    persistence_allowed: bool,
) -> Option<RuntimeMetrics> {
    // File parsing happens on the AIS worker; this poll is non-blocking.
    let ais_snapshot = ais_worker.poll_and_schedule(cycle_count, optional_work_allowed);

    // Windowed alongside the lifetime totals. `throttles_applied = 0` could
    // not say whether throttling broke an hour ago or had never once worked,
    // and answering that took a day of journal forensics; `_last_2h` answers
    // it from the status socket.
    {
        use apollo_engine::engine::windowed_counter::WindowedCounter;
        use std::sync::Mutex;
        use std::time::{SystemTime, UNIX_EPOCH};
        static ACTUATION: Mutex<Option<[WindowedCounter; 3]>> = Mutex::new(None);
        let minute = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() / 60)
            .unwrap_or(0);
        let mut guard = ACTUATION.lock().unwrap_or_else(|e| e.into_inner());
        let counters = guard.get_or_insert_with(|| {
            [
                WindowedCounter::new(),
                WindowedCounter::new(),
                WindowedCounter::new(),
            ]
        });
        counters[0].record(minute, exec_outcomes.boosts_applied);
        counters[1].record(minute, exec_outcomes.throttles_applied);
        counters[2].record(minute, exec_outcomes.freezes_applied);
        let mut m = state.metrics.lock_recover();
        m.metrics.boosts_applied_last_5m = counters[0].in_last(5);
        m.metrics.boosts_applied_last_2h = counters[0].in_last(120);
        m.metrics.throttles_applied_last_5m = counters[1].in_last(5);
        m.metrics.throttles_applied_last_2h = counters[1].in_last(120);
        m.metrics.freezes_applied_last_5m = counters[2].in_last(5);
        m.metrics.freezes_applied_last_2h = counters[2].in_last(120);
    }

    let mut metrics = state.metrics.lock_recover();
    metrics.metrics.daemon_epoch = daemon_epoch;
    metrics.metrics.native_focus = super::native_focus::status();
    metrics.metrics.acceleration_exact_native_undo_ready =
        Some(super::daemon_cycle_tail::ACCEL_NATIVE_TASK_AND_IO_WAL_READY);
    metrics.metrics.boosts_applied += exec_outcomes.boosts_applied;
    metrics.metrics.throttles_applied += exec_outcomes.throttles_applied;
    metrics.metrics.freezes_applied += exec_outcomes.freezes_applied;
    metrics.metrics.unfreezes_applied += exec_outcomes.unfreezes_applied;
    metrics.metrics.paging_hints_applied += exec_outcomes.paging_hints_applied;
    metrics.metrics.sysctl_applied += exec_outcomes.sysctl_applied;
    metrics.metrics.failures += exec_outcomes.failures;
    if let Some(e) = exec_outcomes.last_error.clone() {
        metrics.metrics.last_error = Some(e);
    }
    metrics.metrics.critical_background_skips += exec_outcomes.critical_background_skips;
    metrics.metrics.invalid_sysctl_denied += exec_outcomes.invalid_sysctl_denied;
    for skip in exec_outcomes.top_skipped.iter() {
        let skip = skip.clone();
        if metrics.metrics.top_skipped_processes.len() < 12
            && !metrics.metrics.top_skipped_processes.contains(&skip)
        {
            metrics.metrics.top_skipped_processes.push(skip);
        }
    }
    metrics.metrics.top_skipped_processes.truncate(12);
    metrics.metrics.throttle_reverted += exec_outcomes.throttle_reverted;
    metrics.metrics.thread_qos_applied += exec_outcomes.thread_qos_applied;
    metrics.metrics.thread_qos_hot_routes += exec_outcomes.thread_qos_hot_routes;
    metrics.metrics.thread_qos_cold_routes += exec_outcomes.thread_qos_cold_routes;
    metrics.metrics.cognitive_execute_noop_total = metrics
        .metrics
        .cognitive_execute_noop_total
        .saturating_add(exec_outcomes.boosts_noop);
    metrics.metrics.journal_rotations += exec_outcomes.journal_rotations;
    metrics.metrics.journal_rotation_failures += exec_outcomes.journal_rotation_failures;

    // SysctlGovernor + NetworkMonitor metrics.
    metrics.metrics.sysctl_reactive_writes += exec_outcomes.sysctl_applied;
    {
        let hw = state.hardware.lock_recover();
        metrics.metrics.sysctl_governor_active_tunings = hw.sysctl_governor_status.active_tunings;
        metrics.metrics.sysctl_governor_total_writes = hw.sysctl_governor_status.total_writes;
    }
    metrics.metrics.network_retransmit_ratio = network_monitor.retransmission_rate();
    metrics.metrics.network_listen_drop_rate = network_monitor.listen_drop_rate();

    let had_new_failures = exec_outcomes.failures > 0;

    metrics.metrics.cycles += 1;

    metrics.metrics.last_cycle_at = Some(Utc::now());
    metrics.metrics.last_blockers = decision_blockers.to_vec();
    metrics.metrics.effective_profile = current_profile;
    metrics.throttle_level = governor_decision.throttle_level.clone();
    metrics.metrics.throttle_level = governor_decision.throttle_level.clone();
    // Use MetricsState.thermal_state (set by reactor) — no re-lock needed
    metrics.metrics.thermal_state = metrics.thermal_state.clone();
    metrics.metrics.last_pressure_score = governor_decision.pressure_score;
    if governor_decision.override_expired {
        metrics.metrics.override_expirations += 1;
    }
    if governor_decision.override_active && !*override_was_active {
        metrics.metrics.override_activations += 1;
    }
    if let Some(transition) = governor_decision.transition.clone() {
        metrics.metrics.profile_switches += 1;
        {
            let mut pg = state.policy.lock_recover();
            pg.timeline.push_back(transition.clone());
            if pg.timeline.len() > 200 {
                pg.timeline.pop_front();
            }
        }
        if persistence_allowed {
            append_timeline(timeline_path, &transition);
        }
    }
    *override_was_active = governor_decision.override_active;

    // Export the computed weight; the reactor's input latch is not telemetry.
    apollo_engine::engine::lse_counters::LSE_COUNTERS.set_reactor_event_weight(reactor_weight);

    let nowi = Instant::now();
    critical_failure_timestamps
        .retain(|t| nowi.duration_since(*t) <= std::time::Duration::from_secs(180));
    if had_new_failures {
        critical_failure_timestamps.push(nowi);
    }
    if critical_failure_timestamps.len() > 5 {
        state.policy.lock_recover().governor.force_safe_on_errors();
        critical_failure_timestamps.clear();
    }

    // Actualizar métricas del overflow guard antes de escribir.
    metrics.metrics.overflow_events_total = lctx.overflow_guard.history.total_overflows;
    // Retained is not the same number as total: `record_event` never prunes,
    // so this says how much is actually being carried and walked, while
    // `total_overflows` only says how many ever happened.
    metrics.metrics.overflow_events_retained = lctx.overflow_guard.retained_event_count() as u64;
    // Build provenance, so a running daemon can be asked which commit it is
    // rather than having it inferred from file timestamps.
    metrics.metrics.build_commit =
        apollo_engine::engine::daemon_helpers::build_commit().to_string();
    metrics.metrics.overflow_events_7d = lctx.overflow_guard.recent_overflow_count(7);
    // B6 fix (round-3): report the *applied* compound offset (dynamic + RL +
    // workload + device, capped at -0.15) rather than the dynamic component
    // alone — otherwise the dashboard could show "recovered" while the live
    // threshold was still pinned at the floor.
    metrics.metrics.overflow_threshold_offset_pp = (lctx
        .overflow_guard
        .applied_offset(overflow_thresholds.workload_mode)
        * 100.0)
        .round() as i32;
    metrics.metrics.overflow_workload_mode = overflow_thresholds.workload_mode.as_str().to_string();

    // RL threshold agent metrics (Phase 4).
    if let Some(rl) = &lctx.overflow_guard.rl_agent {
        metrics.metrics.rl_adjustment_pp = (rl.current_adjustment * 100.0).round() as i32;
        metrics.metrics.rl_total_ticks = rl.total_ticks();
        metrics.metrics.rl_total_overflows = rl.total_overflows();
    }

    // Populate AIS fields (computed before the lock was taken).
    if let Some(snapshot) =
        ais_snapshot.filter(|snapshot| ais_snapshot_matches_epoch(snapshot, daemon_epoch))
    {
        let s = snapshot.score;
        metrics.metrics.ais_score = s.total;
        metrics.metrics.ais_capability = s.capability;
        metrics.metrics.ais_optimization_opportunity = s.optimization_opportunity;
        metrics.metrics.ais_grade = s.grade.to_string();
        metrics.metrics.ais_decision = s.decision_precision;
        metrics.metrics.ais_signal = s.signal_quality;
        metrics.metrics.ais_learning = s.learning_velocity;
        metrics.metrics.ais_resource = s.resource_efficiency;
        metrics.metrics.ais_safety = s.safety_compliance;
        metrics.metrics.ais_adaptability = s.adaptability;
        metrics.metrics.ais_wisdom = s.wisdom;
        metrics.metrics.ais_evidence_coverage = s.evidence_coverage;
        metrics.metrics.ais_operational_health = s.operational_health;
        metrics.metrics.ais_pareto_balanced = s.pareto_balanced;
        metrics.metrics.ais_updated_cycle = snapshot.source_cycle;
        metrics.metrics.ais_updated_epoch = snapshot.source_epoch;
    }

    let should_write = should_snapshot_metrics(in_sleep, persistence_allowed);
    // Clone only when a write is due. Previously RuntimeMetrics (including
    // vectors and deques) was cloned on 24 cycles out of 25 and discarded.
    if should_write {
        metrics.metrics.metrics_disk_writes_total =
            metrics.metrics.metrics_disk_writes_total.saturating_add(1);
        Some(metrics.metrics.clone())
    } else {
        metrics.metrics.metrics_snapshot_clone_skips_total = metrics
            .metrics
            .metrics_snapshot_clone_skips_total
            .saturating_add(1);
        None
    }
}

/// `runtime_metrics.json` has exactly one writer, and the continuity budget
/// could stop it outright: `persistence_allowed` is false in `Protected`,
/// `Emergency` and `Recovery`, and in `Quiescent` under an enforced budget —
/// three of five states, and the three where an operator most needs the trace.
///
/// The file does not vanish when that happens; it goes stale in silence, and
/// every reader gets old numbers with no staleness signal. Observed
/// 2026-09-05: a daemon alive and cycling for 28 minutes, and a `build_commit`
/// from a previous deploy still being read as current.
///
/// The budget now sets the cadence and `METRICS_CEILING` sets the ceiling.
/// Sleep is the one condition that legitimately stops the write outright:
/// macOS bills pre-sleep disk writes against the daemon's daily budget.
fn should_snapshot_metrics(in_sleep: bool, persistence_allowed: bool) -> bool {
    if in_sleep {
        return false;
    }
    if !METRICS_CEILING.due(persistence_allowed) {
        return false;
    }
    METRICS_CEILING.record();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::cognitive_runtime::{PerformanceFocus, RuntimeBenchmarkState};
    use apollo_engine::engine::intelligence_score::{compute_ais, AisInput};
    use std::time::Duration;

    #[test]
    fn runtime_metrics_project_named_performance_awareness() {
        assert!(performance_awareness(&RuntimeMetrics::default()).is_none());

        let mut metrics = RuntimeMetrics {
            p95_cycle_ms: 42.0,
            ..RuntimeMetrics::default()
        };
        let stable = performance_awareness(&metrics).expect("valid c-p95 projects");
        assert_eq!(stable.focus(), PerformanceFocus::Stable);
        assert_eq!(stable.benchmark_state(), RuntimeBenchmarkState::Unavailable);

        metrics.rsi.candidate_id = 7;
        metrics.rsi.lifecycle = "canary-running".to_string();
        metrics.rsi.canary_windows = 1;
        metrics.rsi.canary_windows_needed = 2;
        metrics.rsi.canary_control_cycles = 8;
        metrics.rsi.canary_treatment_cycles = 8;
        metrics.rsi.canary_control_p95_ms = 40.0;
        metrics.rsi.canary_treatment_p95_ms = 41.0;
        metrics.rsi.canary_control_fluidity = 0.95;
        metrics.rsi.canary_treatment_fluidity = 0.95;
        let collecting = performance_awareness(&metrics).expect("benchmark projects");
        assert_eq!(collecting.focus(), PerformanceFocus::Observe);
        assert_eq!(
            collecting.benchmark_state(),
            RuntimeBenchmarkState::Collecting
        );
        assert_eq!(collecting.benchmark_progress(), Some(0.5));

        metrics.rsi.canary_windows = 2;
        let within_budget = performance_awareness(&metrics).expect("mature benchmark projects");
        assert_eq!(within_budget.focus(), PerformanceFocus::Stable);
        assert_eq!(
            within_budget.benchmark_state(),
            RuntimeBenchmarkState::WithinBudget
        );

        metrics.rsi.canary_treatment_p95_ms = 43.0;
        let regressed = performance_awareness(&metrics).expect("mature regression projects");
        assert_eq!(regressed.focus(), PerformanceFocus::BenchmarkRegression);
        assert_eq!(
            regressed.benchmark_state(),
            RuntimeBenchmarkState::Regressed
        );

        metrics.rsi.canary_treatment_p95_ms = 41.0;
        metrics.rsi.canary_treatment_thermal = true;
        let confounded = performance_awareness(&metrics).expect("thermal benchmark projects");
        assert_eq!(confounded.focus(), PerformanceFocus::Observe);
        assert_eq!(
            confounded.benchmark_state(),
            RuntimeBenchmarkState::Confounded
        );

        metrics.rsi.candidate_id = 0;
        metrics.rsi.canary_treatment_thermal = false;
        metrics.p95_cycle_ms = 80.0;
        let elevated = performance_awareness(&metrics).expect("high live c-p95 projects");
        assert_eq!(elevated.focus(), PerformanceFocus::ElevatedCost);
        assert_eq!(
            elevated.benchmark_state(),
            RuntimeBenchmarkState::Unavailable
        );
    }

    #[test]
    fn the_budget_sets_the_cadence_and_the_ceiling_bounds_it() {
        // The pure predicate now lives in `StalenessCeiling`, which owns its
        // own contract test — including the one that matters here: no budget
        // answer withholds a write forever. What is left to pin at this site
        // is that sleep still stops the write, since that is the one case
        // where not writing is correct.
        assert!(!should_snapshot_metrics(true, true));
        assert!(!should_snapshot_metrics(true, false));
    }

    #[test]
    fn unified_learning_revision_is_stable_without_source_changes() {
        let ledger = apollo_engine::engine::decision_ledger::DecisionLedger::new();
        let telemetry = apollo_engine::engine::telemetry_medallion::TelemetryMedallion::new(
            apollo_engine::engine::installation_identity::InstallationId::UNKNOWN,
        );
        let hierarchy = apollo_engine::engine::local_consolidation::LocalConsolidator::default();
        let scheduler =
            apollo_engine::engine::exploration_scheduler::ExplorationScheduler::cold_start(
                apollo_engine::engine::exploration_scheduler::ExplorationOrigin::default(),
            );

        let first = unified_learning_revision(&ledger, &telemetry, &hierarchy, &scheduler);
        let second = unified_learning_revision(&ledger, &telemetry, &hierarchy, &scheduler);

        assert_eq!(first, second);
    }

    #[test]
    fn temporal_world_model_alias_is_selected_for_proposer_observability() {
        use apollo_engine::engine::decision_ledger::PredictionRecord;

        let provenance = CalibrationProvenance {
            proposer: "world-model".to_string(),
            predictions: vec![
                PredictionRecord {
                    source: "gpu-model".to_string(),
                    expected_utility: 0.90,
                    ..PredictionRecord::default()
                },
                PredictionRecord {
                    source: "world-model-temporal".to_string(),
                    expected_utility: 0.25,
                    ..PredictionRecord::default()
                },
            ],
            ..CalibrationProvenance::default()
        };

        assert_eq!(proposer_expected_utility(&provenance), Some(0.25));
    }

    #[test]
    fn cached_health_refreshes_after_unattributed_applied_receipt() {
        let mut ledger = apollo_engine::engine::decision_ledger::DecisionLedger::new();
        let decision_id =
            ledger.propose(apollo_engine::engine::decision_ledger::DecisionProposal::default());
        let telemetry = apollo_engine::engine::telemetry_medallion::TelemetryMedallion::new(
            apollo_engine::engine::installation_identity::InstallationId::UNKNOWN,
        );
        let hierarchy = apollo_engine::engine::local_consolidation::LocalConsolidator::default();
        let scheduler =
            apollo_engine::engine::exploration_scheduler::ExplorationScheduler::cold_start(
                apollo_engine::engine::exploration_scheduler::ExplorationOrigin::default(),
            );
        let mut cache = UnifiedLearningHealthCache::default();

        refresh_unified_learning_health(&mut cache, &ledger, &telemetry, &hierarchy, &scheduler);
        assert_eq!(cache.health().decision_ledger_unattributed_applied_total, 0);

        assert!(ledger.record_execution(
            decision_id,
            apollo_engine::engine::decision_ledger::ExecutionReceipt {
                disposition: apollo_engine::engine::decision_ledger::ExecutionDisposition::Applied,
                attribution: None,
                ..Default::default()
            },
        ));
        refresh_unified_learning_health(&mut cache, &ledger, &telemetry, &hierarchy, &scheduler);

        assert_eq!(cache.health().decision_ledger_unattributed_applied_total, 1);
    }

    #[test]
    fn archived_wrapper_does_not_hide_reverted_envelope_closure() {
        use apollo_engine::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
        };

        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        assert!(events.push(ActuatorDecisionEvent::local(
            "interaction_qos:foreground",
            "pid:42",
            10,
            ActuatorDecisionOutcome::Reverted,
            "test",
            "rollback-complete",
        )));
        assert_eq!(ledger.ingest_cycle_events(&mut events).len(), 1);
        let telemetry = TelemetryMedallion::new(
            apollo_engine::engine::installation_identity::InstallationId::UNKNOWN,
        );
        let hierarchy = apollo_engine::engine::local_consolidation::LocalConsolidator::default();
        let scheduler = ExplorationScheduler::cold_start(
            apollo_engine::engine::exploration_scheduler::ExplorationOrigin::default(),
        );

        let health = build_unified_learning_health(&ledger, &telemetry, &hierarchy, &scheduler);
        assert!(health.latest_resolved_episode.reverted);
        assert_eq!(health.ledger_closure.closure_coverage, Some(1.0));
    }

    #[test]
    fn world_model_metrics_publish_phase_without_private_origin() {
        let telemetry = TelemetryMedallion::new(
            apollo_engine::engine::installation_identity::InstallationId(0x1234),
        );
        let world_model = WorldModel::default();
        let mut metrics = RuntimeMetrics::default();

        publish_world_model_metrics(&mut metrics, &telemetry, &world_model);

        assert_eq!(metrics.world_model_context_current_tier, "rejected");
        assert_eq!(metrics.world_model_context_authority_phase, "protected");
        assert_eq!(metrics.world_model_context_local_gold_total, 0);
        let wire = serde_json::to_string(&metrics).unwrap();
        assert!(!wire.contains("installation_id"));
        assert!(!wire.contains("0000000000001234"));
    }

    #[test]
    fn resolved_world_trace_separates_forecast_actual_error_and_clears_stale_state() {
        let baseline = WorldStateDelta {
            pressure: 0.10,
            observed_axes: 1,
            ..WorldStateDelta::default()
        };
        let action = WorldStateDelta {
            pressure: -0.20,
            observed_axes: 1,
            ..WorldStateDelta::default()
        };
        let observed = WorldStateDelta {
            pressure: -0.10,
            observed_axes: 1,
            ..WorldStateDelta::default()
        };
        let error = WorldStateDelta {
            pressure: 0.20,
            observed_axes: 1,
            ..WorldStateDelta::default()
        };
        let forecast = WorldModelDecisionForecast {
            horizon_cycles: 5,
            action_count: 1,
            baseline_forecast: baseline,
            action_forecast: action,
            action_minus_baseline: action.minus(baseline),
            supported_axes: 1,
            empirical_support: 0.80,
            transition_calibration_risk: 0.10,
            decision_value_support: 0.70,
            decision_value_calibration_risk: 0.20,
            decision_value_calibrated: true,
            model_influence: 0.60,
            out_of_support: false,
            authoritative: true,
        };
        let mut metrics = RuntimeMetrics::default();

        project_resolved_world_trace(
            &mut metrics,
            observed,
            Some(forecast),
            Some(error),
            Some(0.25),
        );
        assert!(metrics.last_episode_world_forecast_available);
        assert_eq!(metrics.last_episode_observed_state_axes, 1);
        assert_eq!(metrics.last_episode_world_baseline_axes, 1);
        assert_eq!(metrics.last_episode_world_action_axes, 1);
        assert_eq!(metrics.last_episode_world_prediction_error_axes, 1);
        assert!(metrics.last_episode_world_prediction_error_available);
        assert!(metrics.last_episode_world_bellman_target_available);
        assert_eq!(metrics.last_episode_world_bellman_target, 0.25);
        assert!(metrics.last_episode_world_authoritative);

        project_resolved_world_trace(&mut metrics, WorldStateDelta::default(), None, None, None);
        assert!(!metrics.last_episode_world_forecast_available);
        assert!(metrics.last_episode_world_baseline_vector.is_empty());
        assert!(metrics.last_episode_world_action_vector.is_empty());
        assert!(metrics
            .last_episode_world_action_minus_baseline_vector
            .is_empty());
        assert!(!metrics.last_episode_world_prediction_error_available);
        assert!(metrics
            .last_episode_world_prediction_error_vector
            .is_empty());
        assert!(!metrics.last_episode_world_bellman_target_available);
        assert_eq!(metrics.last_episode_world_bellman_target, 0.0);
        assert!(!metrics.last_episode_world_authoritative);
    }

    /// The seam, not the counter. A measurement lost at the telemetry -> ledger
    /// handoff is only visible to an operator if it reaches
    /// `runtime_metrics.json`; the medallion counting it privately is the same
    /// silence in a different place.
    #[test]
    fn a_measurement_lost_at_the_telemetry_handoff_reaches_runtime_metrics() {
        use apollo_engine::engine::installation_identity::InstallationId;
        use apollo_engine::engine::telemetry_medallion::TelemetryMedallionPersisted;

        let mut telemetry = TelemetryMedallion::new(InstallationId(0x1234));
        // Through the file, as the daemon restores it: the loss total has to
        // survive a restart to be worth publishing at all.
        let mut wire = serde_json::to_value(telemetry.snapshot()).unwrap();
        wire["observed_outcomes_dropped_total"] = serde_json::json!(5);
        let persisted: TelemetryMedallionPersisted = serde_json::from_value(wire).unwrap();
        telemetry.restore(persisted);
        let mut metrics = RuntimeMetrics::default();

        publish_world_model_metrics(&mut metrics, &telemetry, &WorldModel::default());

        assert_eq!(
            metrics.observed_outcomes_dropped_total, 5,
            "producer-side measurement loss must be published, not only counted"
        );
        assert_eq!(
            metrics.observed_outcomes_dropped_last_5m, 0,
            "a restored total says loss happened, never that it is happening now"
        );
        assert!(serde_json::to_string(&metrics)
            .unwrap()
            .contains("\"observed_outcomes_dropped_total\":5"));
    }

    #[test]
    fn closed_loop_funnel_reaches_runtime_metrics_from_ledger_links() {
        use apollo_engine::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };
        use apollo_engine::engine::evidence::EvidenceId;
        use apollo_engine::engine::installation_identity::InstallationId;

        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "boost:Editor",
            "Editor:pid:7",
            40,
            ActuatorDecisionOutcome::Applied,
            "closed-loop",
            "c9",
        ));
        assert_eq!(
            events.attach_causal_influence("boost:Editor", EvidenceId(91), 4),
            1
        );
        let episodes = DecisionLedger::new().ingest_cycle_events(&mut events);
        let mut telemetry = TelemetryMedallion::new(InstallationId(0x1234));
        telemetry.observe_closed_loop_decisions(&episodes);
        let mut metrics = RuntimeMetrics::default();

        publish_world_model_metrics(&mut metrics, &telemetry, &WorldModel::default());

        assert_eq!(
            metrics.closed_loop.learned_edges_used_in_decision.lifetime, 1,
            "learned_edges_used_in_decision must come from ledger links after ingest"
        );
        assert!(
            metrics.closed_loop.lifetime_reconciles,
            "closed-loop funnel must reconcile wherever it is published"
        );
        let wire = serde_json::to_string(&metrics).unwrap();
        assert!(wire.contains("\"learned_edges_used_in_decision\""));

        let loaded: RuntimeMetrics = serde_json::from_str("{}").expect("old metrics load");
        assert_eq!(loaded.daemon_epoch, 0);
        assert_eq!(loaded.ais_updated_cycle, 0);
        assert_eq!(loaded.ais_updated_epoch, 0);
        assert_eq!(
            loaded.closed_loop.learned_edges_used_in_decision.lifetime,
            0
        );
        assert!(loaded.closed_loop.lifetime_reconciles);
    }

    #[test]
    fn ais_worker_keeps_file_parsing_off_the_control_loop() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut worker = AisRuntimeWorker::spawn_with(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Some(RuntimeAisSnapshot {
                source_epoch: 7,
                source_cycle: 1,
                score: compute_ais(&AisInput::default()),
            })
        });

        let watchdog = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            release_tx.send(()).unwrap();
        });
        let started = Instant::now();
        assert!(worker.poll_and_schedule(1, true).is_none());
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "AIS scheduling blocked on the worker computation"
        );
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        watchdog.join().unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        let result = loop {
            if let Some(score) = worker.poll_and_schedule(2, true) {
                break score;
            }
            assert!(
                Instant::now() < deadline,
                "AIS worker did not publish a result"
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(result.score.total.is_finite());
        assert_eq!(result.source_epoch, 7);
        assert_eq!(result.source_cycle, 1);
    }

    #[test]
    fn ais_worker_warm_starts_while_optional_models_are_parked() {
        let (started_tx, started_rx) = mpsc::channel();
        let mut worker = AisRuntimeWorker::spawn_with(move || {
            started_tx.send(()).unwrap();
            Some(RuntimeAisSnapshot {
                source_epoch: 7,
                source_cycle: 1,
                score: compute_ais(&AisInput::default()),
            })
        });

        assert!(worker.poll_and_schedule(1, false).is_none());
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("AIS warm start must not depend on the deep-model budget");
    }

    #[test]
    fn ais_worker_refreshes_on_the_periodic_cadence_even_when_parked() {
        let (started_tx, started_rx) = mpsc::channel();
        let mut worker = AisRuntimeWorker::spawn_with(move || {
            started_tx.send(()).unwrap();
            Some(RuntimeAisSnapshot {
                source_epoch: 7,
                source_cycle: 120,
                score: compute_ais(&AisInput::default()),
            })
        });
        assert!(worker.poll_and_schedule(120, false).is_none());
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("parked Continuity must not freeze AIS after the warm start");
    }

    #[test]
    fn ais_freshness_expires_after_two_refresh_windows() {
        assert!(!ais_snapshot_is_fresh(100, 0));
        assert!(!ais_snapshot_is_fresh(1, 100));
        assert!(ais_snapshot_is_fresh(100, 100));
        assert!(ais_snapshot_is_fresh(100 + AIS_FRESHNESS_MAX_CYCLES, 100));
        assert!(!ais_snapshot_is_fresh(101 + AIS_FRESHNESS_MAX_CYCLES, 100));
    }

    #[test]
    fn ais_snapshot_epoch_must_match_current_daemon() {
        let score = compute_ais(&AisInput::default());
        let current = RuntimeAisSnapshot {
            source_epoch: 7,
            source_cycle: 10,
            score: score.clone(),
        };
        let legacy = RuntimeAisSnapshot {
            source_epoch: 0,
            source_cycle: 10,
            score: score.clone(),
        };
        let previous = RuntimeAisSnapshot {
            source_epoch: 6,
            source_cycle: 10,
            score,
        };
        assert!(ais_snapshot_matches_epoch(&current, 7));
        assert!(!ais_snapshot_matches_epoch(&legacy, 7));
        assert!(!ais_snapshot_matches_epoch(&previous, 7));
    }
}

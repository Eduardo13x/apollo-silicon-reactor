//! Bounded temporal rollouts for the World Model.
//!
//! This is a receding-horizon ranker, not an actuator. It evaluates at most
//! `MAX_DISPATCHABLE + BEAM_WIDTH * (MAX_DISPATCHABLE + MAX_AMBIENT_FOLLOWUPS)`
//! trajectories and returns scores for actions that already exist in the
//! specialist proposal set.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::engine::causal_dynamics::{CausalDynamicsModel, DynamicsState};
use crate::engine::evidence::EvidenceId;
use crate::engine::installation_identity::InstallationId;
use crate::engine::model_calibration::{
    canonical_action_class, canonical_workload, CalibrationActionScope, CalibrationRecord,
    ProducerId,
};
use crate::engine::telemetry_medallion::{
    ActionModelStats, ActuatorFamily, HardwareRegime, TelemetryContextSummary,
    WorldModelDecisionForecast, WorldStateDelta, WORLD_AXIS_FLUIDITY,
};
#[cfg(test)]
use crate::engine::telemetry_medallion::{WORLD_AXIS_GPU, WORLD_AXIS_PRESSURE};

const TEMPORAL_MEMORY_CAPACITY: usize = 32;
const TEMPORAL_MIN_SAMPLES: usize = 4;
const MAX_DISPATCHABLE: usize = 8;
const MAX_AMBIENT_FOLLOWUPS: usize = 2;
const BEAM_WIDTH: usize = 4;
const STEP_CYCLES: f64 = 4.0;
const MIN_STATE_EVIDENCE: f64 = 4.0;
const MIN_MODEL_QUALITY: f64 = 0.85;
const MIN_AUTHORITATIVE_STATE_EVIDENCE: f64 = 8.0;
const MIN_AUTHORITATIVE_MODEL_QUALITY: f64 = 0.90;
const MAX_AUTHORITATIVE_UNCERTAINTY: f64 = 0.20;
const MODEL_MAX_AGE_SECS: i64 = 14 * 24 * 60 * 60;

/// A single executed action's forecast, never a multi-step planning score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ActionMeasurementForecast {
    pub expected_utility: f64,
    pub uncertainty: f64,
    pub state: WorldModelDecisionForecast,
}

pub(crate) fn forecast_action_measurement(
    memory: &TemporalMemory,
    context: Option<&TelemetryContextSummary>,
    installation_id: InstallationId,
    models: &HashMap<String, ActionModelStats>,
    action_key: &str,
    workload: &str,
    horizon_cycles: u64,
) -> Option<ActionMeasurementForecast> {
    if !(1..=600).contains(&horizon_cycles) || memory.samples() < TEMPORAL_MIN_SAMPLES {
        return None;
    }
    let context = context?;
    if memory
        .states
        .back()
        .is_none_or(|(cycle, time, _)| *cycle != context.cycle || *time != context.timestamp_unix)
    {
        return None;
    }
    let current = memory.current()?;
    let evidence = CandidateEvidence {
        models,
        dynamics: None,
        decision_calibration: None,
        workload,
        context,
        installation_id,
        measurement_horizon: Some(horizon_cycles),
    };
    let candidate = candidate_for_key(action_key, true, &evidence, current)?;
    let family = ActuatorFamily::ALL.into_iter().find(|family| {
        action_key
            .split_once(':')
            .is_some_and(|(prefix, _)| prefix == family.as_str())
    })?;
    let drift = memory.dynamics_per_cycle.scaled(horizon_cycles as f64);
    let axes = drift.observed_axes & candidate.effect.observed_axes & current.available_axes();
    if axes == 0 {
        return None;
    }
    let baseline = current.apply(drift);
    let after = baseline.apply(candidate.effect);
    let delta = after.delta_from_on_axes(baseline, axes);
    let utility = crate::engine::telemetry_medallion::decompose_utility(family, delta);
    Some(ActionMeasurementForecast {
        expected_utility: utility.apollo_utility,
        uncertainty: candidate.uncertainty.max(f64::EPSILON),
        state: WorldModelDecisionForecast {
            horizon_cycles,
            action_count: 1,
            baseline_forecast: baseline.delta_from_on_axes(current, axes),
            action_forecast: after.delta_from_on_axes(current, axes),
            action_minus_baseline: delta,
            supported_axes: axes,
            empirical_support: candidate.empirical_support,
            transition_calibration_risk: candidate.calibration_risk,
            out_of_support: candidate.out_of_support,
            ..WorldModelDecisionForecast::default()
        },
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SequenceActionScore {
    pub expected_gain: f64,
    pub uncertainty: f64,
    /// Explicit do-nothing future from the same current state and on the same
    /// comparison axes/horizon as `action_forecast`.
    pub baseline_forecast: WorldStateDelta,
    /// Explicit future after applying this already-proposed intervention.
    pub action_forecast: WorldStateDelta,
    pub predicted_delta: WorldStateDelta,
    pub supported_axes: u32,
    pub empirical_support: f64,
    pub calibration_risk: f64,
    /// Empirical calibration of the action-vs-no-action value actually scored
    /// at prior decisions. This is intentionally separate from transition
    /// calibration (`calibration_risk`).
    pub decision_value_support: f64,
    pub decision_value_calibration_risk: f64,
    pub decision_value_calibrated: bool,
    pub model_influence: f64,
    pub out_of_support: bool,
    pub exact_evidence: bool,
    pub evidence_id: Option<EvidenceId>,
    pub model_revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TemporalSequencePlan {
    /// Best-effort scores, including family priors and immature exact models.
    pub action_scores: HashMap<String, SequenceActionScore>,
    /// Scores backed only by mature, local, exact transition evidence.
    pub authoritative_action_scores: HashMap<String, SequenceActionScore>,
    pub best_first: Option<String>,
    pub best_second: Option<String>,
    pub expected_gain: f64,
    pub uncertainty: f64,
    /// One-step learned/fallback future if Apollo does nothing.
    pub baseline_forecast: WorldStateDelta,
    /// No-action future at the horizon used for the selected trajectory.
    pub selected_baseline_forecast: WorldStateDelta,
    /// Selected action/sequence future at the same horizon.
    pub selected_action_forecast: WorldStateDelta,
    /// Selected action future minus the matched no-action future.
    pub action_minus_baseline: WorldStateDelta,
    /// True when every evaluated intervention is non-positive and the explicit
    /// no-action branch is therefore the preferred decision.
    pub no_action_won: bool,
    /// Why the explicit baseline won. This is populated only when candidates
    /// were actually compared; lack of support remains `abstention_reason` and
    /// is never mislabeled as a no-action victory.
    pub no_action_reason: Option<&'static str>,
    pub selected_supported_axes: u32,
    pub selected_empirical_support: f64,
    pub selected_calibration_risk: f64,
    pub selected_decision_value_support: f64,
    pub selected_decision_value_calibration_risk: f64,
    pub selected_decision_value_calibrated: bool,
    pub selected_model_influence: f64,
    pub selected_out_of_support: bool,
    /// Availability-aware diagnosis of the current/baseline future. It is
    /// descriptive only; it never creates candidates or authority.
    pub bottleneck: WorldBottleneckDiagnosis,
    pub predicted_pressure_delta: f64,
    pub predicted_fluidity_delta: f64,
    pub predicted_energy_delta: f64,
    pub candidates: u64,
    pub sequences_evaluated: u64,
    pub memory_samples: u64,
    pub authoritative_sequences_evaluated: u64,
    pub authoritative: bool,
    pub authoritative_best_first: Option<String>,
    pub authoritative_best_second: Option<String>,
    pub authoritative_expected_gain: f64,
    pub authoritative_uncertainty: f64,
    pub authoritative_pressure_delta: f64,
    pub authoritative_fluidity_delta: f64,
    pub authoritative_energy_delta: f64,
    pub dynamics_predictions: u64,
    pub dynamics_ranking_predictions: u64,
    pub dynamics_authoritative_predictions: u64,
    pub dynamics_baseline_used: bool,
    pub dynamics_mean_uncertainty: f64,
    pub abstention_reason: Option<&'static str>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorldBottleneckDiagnosis {
    pub dominant: Option<String>,
    pub coupled: Vec<String>,
    pub available_axes: u32,
    pub baseline_forecast_axes: u32,
}

#[derive(Debug, Clone, Default)]
pub struct TemporalMemory {
    states: VecDeque<(u64, i64, DynamicsState)>,
    dynamics_per_cycle: WorldStateDelta,
    variance_per_cycle: WorldStateDelta,
}

impl TemporalMemory {
    pub fn observe(&mut self, context: &TelemetryContextSummary) {
        let state = DynamicsState::from_context(context);
        if let Some((last_cycle, last_timestamp, last_state)) = self.states.back().copied() {
            if context.cycle == last_cycle {
                return;
            }
            let discontinuity = context.cycle < last_cycle
                || context.timestamp_unix < last_timestamp
                || context.timestamp_unix.saturating_sub(last_timestamp) > 300
                || context.cycle.saturating_sub(last_cycle) > 600;
            if discontinuity {
                self.clear();
            } else {
                let cycle_gap = context.cycle.saturating_sub(last_cycle).max(1) as f64;
                let observed = state.delta_from(last_state).scaled(1.0 / cycle_gap);
                if self.states.len() == 1 {
                    self.dynamics_per_cycle = observed;
                } else {
                    let residual = observed.minus(self.dynamics_per_cycle);
                    self.dynamics_per_cycle = self.dynamics_per_cycle.ema(observed, 0.20);
                    self.variance_per_cycle = self
                        .variance_per_cycle
                        .variance_update(residual, 0.20)
                        .clamped(0.0, 1.0);
                }
            }
        }
        if self.states.len() >= TEMPORAL_MEMORY_CAPACITY {
            self.states.pop_front();
        }
        self.states
            .push_back((context.cycle, context.timestamp_unix, state));
    }

    pub fn clear(&mut self) {
        self.states.clear();
        self.dynamics_per_cycle = WorldStateDelta::default();
        self.variance_per_cycle = WorldStateDelta::default();
    }

    pub fn samples(&self) -> usize {
        self.states.len()
    }

    fn current(&self) -> Option<DynamicsState> {
        self.states.back().map(|(_, _, state)| *state)
    }
}

#[derive(Clone)]
struct Candidate {
    key: String,
    legacy_effect: WorldStateDelta,
    effect: WorldStateDelta,
    utility: f64,
    legacy_uncertainty: f64,
    uncertainty: f64,
    exact: bool,
    authoritative: bool,
    legacy_authoritative: bool,
    dynamics_weight: f64,
    dynamics: bool,
    dynamics_ranking_eligible: bool,
    dynamics_authoritative: bool,
    supported_axes: u32,
    empirical_support: f64,
    calibration_risk: f64,
    decision_value_support: f64,
    decision_value_calibration_risk: f64,
    decision_value_calibrated: bool,
    decision_value_authority: bool,
    decision_value_weight: f64,
    out_of_support: bool,
    evidence_id: Option<EvidenceId>,
    dynamics_model_revision: u64,
    dispatchable: bool,
}

#[derive(Clone)]
struct Trajectory {
    first: usize,
    second: Option<usize>,
    score: f64,
    uncertainty: f64,
    final_state: DynamicsState,
    authoritative: bool,
    supported_axes: u32,
    empirical_support: f64,
    calibration_risk: f64,
    decision_value_support: f64,
    decision_value_calibration_risk: f64,
    decision_value_calibrated: bool,
    model_influence: f64,
    out_of_support: bool,
    comparison_axes: u32,
}

struct CandidateEvidence<'a> {
    models: &'a HashMap<String, ActionModelStats>,
    dynamics: Option<&'a CausalDynamicsModel>,
    decision_calibration: Option<&'a [CalibrationRecord]>,
    workload: &'a str,
    context: &'a TelemetryContextSummary,
    installation_id: InstallationId,
    measurement_horizon: Option<u64>,
}

#[allow(clippy::too_many_arguments)]
pub fn plan_temporal_sequence(
    memory: &TemporalMemory,
    context: Option<&TelemetryContextSummary>,
    installation_id: InstallationId,
    authority_trusted: bool,
    action_models: &HashMap<String, ActionModelStats>,
    action_keys: &[String],
    workload: &str,
) -> TemporalSequencePlan {
    plan_temporal_sequence_with_dynamics(
        memory,
        context,
        installation_id,
        authority_trusted,
        action_models,
        None,
        None,
        action_keys,
        workload,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn plan_temporal_sequence_with_dynamics(
    memory: &TemporalMemory,
    context: Option<&TelemetryContextSummary>,
    installation_id: InstallationId,
    authority_trusted: bool,
    action_models: &HashMap<String, ActionModelStats>,
    dynamics: Option<&CausalDynamicsModel>,
    decision_calibration: Option<&[CalibrationRecord]>,
    action_keys: &[String],
    workload: &str,
) -> TemporalSequencePlan {
    evaluate_temporal_sequence(
        memory,
        context,
        installation_id,
        authority_trusted,
        action_models,
        dynamics,
        decision_calibration,
        ActionKeys::Portfolio(action_keys),
        workload,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn score_single_action(
    memory: &TemporalMemory,
    context: Option<&TelemetryContextSummary>,
    installation_id: InstallationId,
    authority_trusted: bool,
    action_models: &HashMap<String, ActionModelStats>,
    dynamics: Option<&CausalDynamicsModel>,
    decision_calibration: Option<&[CalibrationRecord]>,
    action_key: &str,
    workload: &str,
) -> Option<(SequenceActionScore, bool)> {
    let plan = evaluate_temporal_sequence(
        memory,
        context,
        installation_id,
        authority_trusted,
        action_models,
        dynamics,
        decision_calibration,
        ActionKeys::Single(action_key),
        workload,
    );
    let score = plan.action_scores.get(action_key).copied()?;
    Some((
        score,
        plan.authoritative_action_scores.contains_key(action_key),
    ))
}

#[derive(Clone, Copy)]
enum ActionKeys<'a> {
    Portfolio(&'a [String]),
    Single(&'a str),
}

#[allow(clippy::too_many_arguments)]
fn evaluate_temporal_sequence(
    memory: &TemporalMemory,
    context: Option<&TelemetryContextSummary>,
    installation_id: InstallationId,
    authority_trusted: bool,
    action_models: &HashMap<String, ActionModelStats>,
    dynamics: Option<&CausalDynamicsModel>,
    decision_calibration: Option<&[CalibrationRecord]>,
    keys: ActionKeys<'_>,
    workload: &str,
) -> TemporalSequencePlan {
    let mut plan = TemporalSequencePlan {
        memory_samples: memory.samples() as u64,
        ..TemporalSequencePlan::default()
    };
    let Some(context) = context else {
        plan.abstention_reason = Some("no_current_gold");
        return plan;
    };
    let Some(current) = memory.current() else {
        plan.abstention_reason = Some("temporal_warmup");
        return plan;
    };
    if matches!(keys, ActionKeys::Portfolio(_)) {
        plan.bottleneck = diagnose_bottlenecks(current, None);
    }
    if memory.samples() < TEMPORAL_MIN_SAMPLES {
        plan.abstention_reason = Some("temporal_warmup");
        return plan;
    }
    if matches!(keys, ActionKeys::Portfolio([])) {
        plan.abstention_reason = Some("idle_no_latency_work");
        return plan;
    }

    let evidence = CandidateEvidence {
        models: action_models,
        dynamics,
        decision_calibration,
        workload,
        context,
        installation_id,
        measurement_horizon: None,
    };

    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    match keys {
        ActionKeys::Single(key) => {
            // An ambient follow-up cannot score without a dispatchable first action.
            let Some(candidate) = candidate_for_key(key, true, &evidence, current) else {
                plan.abstention_reason = Some("transition_evidence");
                return plan;
            };
            candidates.push(candidate);
        }
        ActionKeys::Portfolio(keys) => {
            for key in keys.iter().map(String::as_str).take(MAX_DISPATCHABLE) {
                if seen.insert(key) {
                    if let Some(candidate) = candidate_for_key(key, true, &evidence, current) {
                        candidates.push(candidate);
                    }
                }
            }
        }
    }
    let ambient = ambient_followups(context);
    for &key in ambient.iter().take(MAX_AMBIENT_FOLLOWUPS) {
        if !matches!(keys, ActionKeys::Single(first) if first == key) && seen.insert(key) {
            if let Some(candidate) = candidate_for_key(key, false, &evidence, current) {
                candidates.push(candidate);
            }
        }
    }
    plan.candidates = candidates.len() as u64;
    plan.dynamics_predictions = candidates
        .iter()
        .filter(|candidate| candidate.dynamics)
        .count() as u64;
    plan.dynamics_authoritative_predictions = candidates
        .iter()
        .filter(|candidate| candidate.dynamics_authoritative)
        .count() as u64;
    plan.dynamics_ranking_predictions = candidates
        .iter()
        .filter(|candidate| candidate.dynamics_ranking_eligible)
        .count() as u64;
    if plan.dynamics_predictions > 0 {
        plan.dynamics_mean_uncertainty = candidates
            .iter()
            .filter(|candidate| candidate.dynamics)
            .map(|candidate| candidate.uncertainty)
            .sum::<f64>()
            / plan.dynamics_predictions as f64;
    }
    if !candidates.iter().any(|candidate| candidate.dispatchable) {
        plan.abstention_reason = Some("transition_evidence");
        return plan;
    }

    let fallback_drift = memory.dynamics_per_cycle.scaled(STEP_CYCLES);
    let (drift_one, learned_baseline_one) = baseline_drift(
        dynamics,
        workload,
        context,
        current,
        installation_id,
        fallback_drift,
    );
    let baseline_one = current.apply(drift_one);
    plan.baseline_forecast = baseline_one.delta_from_on_axes(current, drift_one.observed_axes);
    if matches!(keys, ActionKeys::Portfolio(_)) {
        plan.bottleneck = diagnose_bottlenecks(current, Some(plan.baseline_forecast));
    }
    let (drift_two, learned_baseline_two) = baseline_drift(
        dynamics,
        workload,
        context,
        baseline_one,
        installation_id,
        fallback_drift,
    );
    let baseline_two = baseline_one.apply(drift_two);
    plan.dynamics_baseline_used = learned_baseline_one || learned_baseline_two;
    let mut one_step_trajectories = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if !candidate.dispatchable {
            continue;
        }
        let comparison_axes = candidate.effect.observed_axes
            & drift_one.observed_axes
            & baseline_one.available_axes();
        if comparison_axes == 0 {
            continue;
        }
        let state = baseline_one.apply(candidate.effect);
        let baseline_forecast = baseline_one.delta_from_on_axes(current, comparison_axes);
        let action_forecast = state.delta_from_on_axes(current, comparison_axes);
        let predicted = state.delta_from_on_axes(baseline_one, comparison_axes);
        let score = sequence_score(
            state.utility_on_axes(comparison_axes) - baseline_one.utility_on_axes(comparison_axes),
            candidate.utility,
            action_cost(&candidate.key),
            if candidate.dynamics_weight > 0.0 {
                0.05 * candidate.uncertainty
            } else {
                0.0
            },
        );
        plan.sequences_evaluated = plan.sequences_evaluated.saturating_add(1);
        plan.action_scores.insert(
            candidate.key.clone(),
            SequenceActionScore {
                expected_gain: score,
                uncertainty: candidate.uncertainty,
                baseline_forecast,
                action_forecast,
                predicted_delta: predicted,
                supported_axes: candidate.supported_axes,
                empirical_support: candidate.empirical_support,
                calibration_risk: candidate.calibration_risk,
                decision_value_support: candidate.decision_value_support,
                decision_value_calibration_risk: candidate.decision_value_calibration_risk,
                decision_value_calibrated: candidate.decision_value_calibrated,
                model_influence: candidate.dynamics_weight,
                out_of_support: candidate.out_of_support,
                exact_evidence: candidate.exact,
                evidence_id: candidate.evidence_id,
                model_revision: candidate.dynamics_model_revision,
            },
        );
        if candidate.authoritative {
            plan.authoritative_action_scores.insert(
                candidate.key.clone(),
                SequenceActionScore {
                    expected_gain: score,
                    uncertainty: candidate.uncertainty,
                    baseline_forecast,
                    action_forecast,
                    predicted_delta: predicted,
                    supported_axes: candidate.supported_axes,
                    empirical_support: candidate.empirical_support,
                    calibration_risk: candidate.calibration_risk,
                    decision_value_support: candidate.decision_value_support,
                    decision_value_calibration_risk: candidate.decision_value_calibration_risk,
                    decision_value_calibrated: candidate.decision_value_calibrated,
                    model_influence: candidate.dynamics_weight,
                    out_of_support: candidate.out_of_support,
                    exact_evidence: true,
                    evidence_id: candidate.evidence_id,
                    model_revision: candidate.dynamics_model_revision,
                },
            );
            plan.authoritative_sequences_evaluated =
                plan.authoritative_sequences_evaluated.saturating_add(1);
        }
        one_step_trajectories.push(Trajectory {
            first: index,
            second: None,
            score,
            uncertainty: candidate.uncertainty,
            final_state: state,
            authoritative: candidate.authoritative,
            supported_axes: candidate.supported_axes,
            empirical_support: candidate.empirical_support,
            calibration_risk: candidate.calibration_risk,
            decision_value_support: candidate.decision_value_support,
            decision_value_calibration_risk: candidate.decision_value_calibration_risk,
            decision_value_calibrated: candidate.decision_value_calibrated,
            model_influence: candidate.dynamics_weight,
            out_of_support: candidate.out_of_support,
            comparison_axes,
        });
    }
    one_step_trajectories.sort_by(|left, right| right.score.total_cmp(&left.score));
    let beams: Vec<_> = one_step_trajectories
        .iter()
        .take(BEAM_WIDTH)
        .cloned()
        .collect();
    // Keep every one-step candidate eligible for the authoritative lane even
    // when an exploratory prior occupies the bounded expansion beam.
    let mut trajectories = one_step_trajectories;
    for beam in beams {
        for (second_index, second) in candidates.iter().enumerate() {
            if second_index == beam.first {
                continue;
            }
            let first = &candidates[beam.first];
            let (second_effect, second_uncertainty, second_authoritative) = effect_at_state(
                second,
                dynamics,
                workload,
                context,
                beam.final_state,
                installation_id,
            );
            let (second_drift, learned_second_baseline) = baseline_drift(
                dynamics,
                workload,
                context,
                beam.final_state,
                installation_id,
                fallback_drift,
            );
            plan.dynamics_baseline_used |= learned_second_baseline;
            let mut final_state = beam.final_state.apply(second_drift).apply(second_effect);
            let baseline_axes = drift_one.observed_axes & drift_two.observed_axes;
            let mut action_axes = first.effect.observed_axes | second_effect.observed_axes;
            let mut learned_utility = first.utility + 0.90 * second.utility;
            let mut exact = first.exact && second.exact;
            let endpoints_authoritative = first.authoritative && second_authoritative;
            // A two-action sequence needs a mature coordinated model. Exact
            // endpoint models alone do not prove the interaction is safe.
            let mut authoritative = false;
            let mut uncertainty = (first.uncertainty + second_uncertainty) * 0.5;
            if let Some(synergy) =
                coordinated_effect(&first.key, &second.key, &evidence, beam.final_state)
            {
                final_state = final_state.apply(synergy.effect);
                action_axes |= synergy.effect.observed_axes;
                learned_utility += 0.50 * synergy.utility;
                uncertainty = (uncertainty + synergy.uncertainty) * 0.5;
                exact &= synergy.exact;
                authoritative = endpoints_authoritative && synergy.authoritative;
            }
            let first_axes = beam.comparison_axes;
            let second_axes = action_axes & baseline_axes & baseline_two.available_axes();
            if first_axes == 0 || second_axes == 0 {
                continue;
            }
            let state_gain = 0.45
                * (beam.final_state.utility_on_axes(first_axes)
                    - baseline_one.utility_on_axes(first_axes))
                + 0.55
                    * (final_state.utility_on_axes(second_axes)
                        - baseline_two.utility_on_axes(second_axes));
            let score = sequence_score(
                state_gain,
                learned_utility,
                action_cost(&first.key) + 0.90 * action_cost(&second.key),
                if first.dynamics_weight > 0.0 || second.dynamics_weight > 0.0 {
                    0.05 * uncertainty
                } else {
                    0.0
                },
            );
            plan.sequences_evaluated = plan.sequences_evaluated.saturating_add(1);
            let entry = plan.action_scores.entry(first.key.clone()).or_default();
            if score > entry.expected_gain {
                let baseline_forecast = baseline_two.delta_from_on_axes(current, second_axes);
                let action_forecast = final_state.delta_from_on_axes(current, second_axes);
                let predicted = final_state.delta_from_on_axes(baseline_two, second_axes);
                *entry = SequenceActionScore {
                    expected_gain: score,
                    uncertainty,
                    baseline_forecast,
                    action_forecast,
                    predicted_delta: predicted,
                    supported_axes: second_axes,
                    empirical_support: first.empirical_support.min(second.empirical_support),
                    calibration_risk: first.calibration_risk.max(second.calibration_risk),
                    decision_value_support: first
                        .decision_value_support
                        .min(second.decision_value_support),
                    decision_value_calibration_risk: first
                        .decision_value_calibration_risk
                        .max(second.decision_value_calibration_risk),
                    decision_value_calibrated: first.decision_value_calibrated
                        && second.decision_value_calibrated,
                    model_influence: first.dynamics_weight.max(second.dynamics_weight),
                    out_of_support: first.out_of_support || second.out_of_support,
                    exact_evidence: exact,
                    evidence_id: first.evidence_id,
                    model_revision: first.dynamics_model_revision,
                };
            }
            if authoritative {
                plan.authoritative_sequences_evaluated =
                    plan.authoritative_sequences_evaluated.saturating_add(1);
                let entry = plan
                    .authoritative_action_scores
                    .entry(first.key.clone())
                    .or_default();
                if score > entry.expected_gain {
                    let baseline_forecast = baseline_two.delta_from_on_axes(current, second_axes);
                    let action_forecast = final_state.delta_from_on_axes(current, second_axes);
                    let predicted = final_state.delta_from_on_axes(baseline_two, second_axes);
                    *entry = SequenceActionScore {
                        expected_gain: score,
                        uncertainty,
                        baseline_forecast,
                        action_forecast,
                        predicted_delta: predicted,
                        supported_axes: second_axes,
                        empirical_support: first.empirical_support.min(second.empirical_support),
                        calibration_risk: first.calibration_risk.max(second.calibration_risk),
                        decision_value_support: first
                            .decision_value_support
                            .min(second.decision_value_support),
                        decision_value_calibration_risk: first
                            .decision_value_calibration_risk
                            .max(second.decision_value_calibration_risk),
                        decision_value_calibrated: first.decision_value_calibrated
                            && second.decision_value_calibrated,
                        model_influence: first.dynamics_weight.max(second.dynamics_weight),
                        out_of_support: first.out_of_support || second.out_of_support,
                        exact_evidence: true,
                        evidence_id: first.evidence_id,
                        model_revision: first.dynamics_model_revision,
                    };
                }
            }
            trajectories.push(Trajectory {
                first: beam.first,
                second: Some(second_index),
                score,
                uncertainty,
                final_state,
                authoritative,
                supported_axes: first.supported_axes & second.supported_axes,
                empirical_support: first.empirical_support.min(second.empirical_support),
                calibration_risk: first.calibration_risk.max(second.calibration_risk),
                decision_value_support: first
                    .decision_value_support
                    .min(second.decision_value_support),
                decision_value_calibration_risk: first
                    .decision_value_calibration_risk
                    .max(second.decision_value_calibration_risk),
                decision_value_calibrated: first.decision_value_calibrated
                    && second.decision_value_calibrated,
                model_influence: first.dynamics_weight.max(second.dynamics_weight),
                out_of_support: first.out_of_support || second.out_of_support,
                comparison_axes: second_axes,
            });
        }
    }

    let Some(best) = trajectories
        .iter()
        .max_by(|left, right| left.score.total_cmp(&right.score))
    else {
        plan.abstention_reason = Some("transition_evidence");
        return plan;
    };
    let final_baseline = if best.second.is_some() {
        baseline_two
    } else {
        baseline_one
    };
    let predicted = best
        .final_state
        .delta_from_on_axes(final_baseline, best.comparison_axes);
    plan.expected_gain = best.score;
    plan.uncertainty = best.uncertainty.clamp(0.0, 1.0);
    let baseline_axes = if best.second.is_some() {
        drift_one.observed_axes & drift_two.observed_axes
    } else {
        drift_one.observed_axes
    };
    plan.selected_baseline_forecast = final_baseline.delta_from_on_axes(current, baseline_axes);
    plan.selected_action_forecast = best
        .final_state
        .delta_from_on_axes(current, baseline_axes & best.comparison_axes);
    plan.action_minus_baseline = predicted;
    plan.selected_supported_axes = best.supported_axes;
    plan.selected_empirical_support = best.empirical_support;
    plan.selected_calibration_risk = best.calibration_risk;
    plan.selected_decision_value_support = best.decision_value_support;
    plan.selected_decision_value_calibration_risk = best.decision_value_calibration_risk;
    plan.selected_decision_value_calibrated = best.decision_value_calibrated;
    plan.selected_model_influence = best.model_influence;
    plan.selected_out_of_support = best.out_of_support;
    plan.no_action_won = best.score <= 0.0;
    if plan.no_action_won {
        plan.best_first = None;
        plan.best_second = None;
        plan.no_action_reason = Some(if best.authoritative && authority_trusted {
            "authoritative_nonpositive_advantage"
        } else {
            "speculative_nonpositive_advantage"
        });
    } else {
        plan.best_first = Some(candidates[best.first].key.clone());
        plan.best_second = best.second.map(|index| candidates[index].key.clone());
    }
    plan.predicted_pressure_delta = predicted.pressure;
    plan.predicted_fluidity_delta = predicted.fluidity;
    plan.predicted_energy_delta = predicted.energy;

    if let Some(best_authoritative) = trajectories
        .iter()
        .filter(|trajectory| trajectory.authoritative)
        .max_by(|left, right| left.score.total_cmp(&right.score))
    {
        let final_baseline = if best_authoritative.second.is_some() {
            baseline_two
        } else {
            baseline_one
        };
        let predicted = best_authoritative.final_state.delta_from(final_baseline);
        plan.authoritative_expected_gain = best_authoritative.score;
        plan.authoritative_uncertainty = best_authoritative.uncertainty.clamp(0.0, 1.0);
        plan.authoritative_pressure_delta = predicted.pressure;
        plan.authoritative_fluidity_delta = predicted.fluidity;
        plan.authoritative_energy_delta = predicted.energy;
        plan.authoritative = authority_trusted && best_authoritative.score > 0.0;
        if plan.authoritative {
            plan.authoritative_best_first = Some(candidates[best_authoritative.first].key.clone());
            plan.authoritative_best_second = best_authoritative
                .second
                .map(|index| candidates[index].key.clone());
        }
        plan.abstention_reason = if !authority_trusted {
            Some("authority_phase")
        } else if best_authoritative.score <= 0.0 {
            Some("nonpositive_authority")
        } else {
            None
        };
    } else {
        plan.abstention_reason = Some("ranking_only");
    }
    plan
}

fn sequence_score(state_gain: f64, learned_utility: f64, cost: f64, risk_penalty: f64) -> f64 {
    (0.65 * state_gain + 0.35 * learned_utility - cost - risk_penalty.clamp(0.0, 0.05))
        .clamp(-1.0, 1.0)
}

fn candidate_for_key(
    key: &str,
    dispatchable: bool,
    evidence: &CandidateEvidence<'_>,
    state: DynamicsState,
) -> Option<Candidate> {
    let mut lookup = String::with_capacity(evidence.workload.len() + 1 + key.len());
    lookup.push_str(evidence.workload);
    lookup.push('|');
    lookup.push_str(key);
    let workload_model = evidence.models.get(lookup.as_str());
    let family_model = key.split_once(':').and_then(|(family, _)| {
        lookup.clear();
        lookup.push_str(family);
        lookup.push_str(":*");
        evidence.models.get(lookup.as_str())
    });
    let (model, exact, _, _, uncertainty, authoritative) = [
        (workload_model, true, true),
        (evidence.models.get(key), true, false),
        (family_model, false, false),
    ]
    .into_iter()
    .filter_map(|(model, exact, contextual)| {
        let model = model.filter(|model| {
            transition_model_ready(model, evidence.context, evidence.installation_id)
                && evidence
                    .measurement_horizon
                    .is_none_or(|horizon| model.state_horizon_cycles == horizon)
        })?;
        let evidence = model
            .effective_state_evidence_at(evidence.context.timestamp_unix)
            .max(1.0);
        let uncertainty = model_uncertainty(model, evidence, exact);
        let authoritative = exact
            && evidence >= MIN_AUTHORITATIVE_STATE_EVIDENCE
            && model.quality_ema >= MIN_AUTHORITATIVE_MODEL_QUALITY
            && uncertainty <= MAX_AUTHORITATIVE_UNCERTAINTY;
        Some((
            model,
            exact,
            contextual,
            evidence,
            uncertainty,
            authoritative,
        ))
    })
    .max_by(|left, right| {
        left.5
            .cmp(&right.5)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
            .then_with(|| right.4.total_cmp(&left.4))
            .then_with(|| left.3.total_cmp(&right.3))
    })?;
    let prior_scale = if exact { 1.0 } else { 0.50 };
    let legacy_effect = model.state_delta_ema.scaled(prior_scale);
    let legacy_uncertainty = uncertainty;
    let legacy_authoritative = authoritative;
    let forecast = evidence.dynamics.and_then(|dynamics| {
        dynamics.predict_action_from_state(
            key,
            evidence.workload,
            evidence.context,
            state,
            evidence.installation_id,
        )
    });
    let (
        decision_value_calibrated,
        decision_value_support,
        decision_value_calibration_risk,
        decision_value_weight,
        decision_value_authority,
    ) = decision_value_calibration_for(key, evidence.workload, evidence.decision_calibration);
    let dynamics_weight = forecast.map_or(0.0, |forecast| {
        dynamics_forecast_weight(&forecast) * decision_value_weight
    });
    let effect = forecast.map_or(legacy_effect, |forecast| {
        legacy_effect.blend_available(forecast.mean_delta, dynamics_weight)
    });
    let uncertainty = forecast.map_or(uncertainty, |forecast| {
        ((1.0 - dynamics_weight) * uncertainty + dynamics_weight * forecast.uncertainty)
            .clamp(0.0, 1.0)
    });
    let authoritative = forecast.map_or(authoritative, |forecast| {
        if forecast.ranking_eligible {
            authoritative
                && forecast.authoritative
                && (evidence.decision_calibration.is_none() || decision_value_authority)
        } else {
            authoritative
        }
    });
    Some(Candidate {
        key: key.to_string(),
        legacy_effect,
        effect,
        utility: model.utility_ema * prior_scale,
        legacy_uncertainty,
        uncertainty,
        exact,
        authoritative,
        legacy_authoritative,
        dynamics_weight,
        dynamics: forecast.is_some(),
        dynamics_ranking_eligible: forecast.is_some_and(|forecast| forecast.ranking_eligible),
        dynamics_authoritative: forecast.is_some_and(|forecast| forecast.authoritative),
        supported_axes: forecast.map_or(legacy_effect.observed_axes, |forecast| {
            forecast.supported_axes
        }),
        empirical_support: forecast.map_or(0.0, |forecast| forecast.empirical_support),
        calibration_risk: forecast.map_or(1.0, |forecast| forecast.calibration_risk),
        decision_value_support,
        decision_value_calibration_risk,
        decision_value_calibrated,
        decision_value_authority,
        decision_value_weight,
        out_of_support: forecast.is_some_and(|forecast| forecast.out_of_support),
        evidence_id: forecast.and_then(|forecast| forecast.evidence_id),
        dynamics_model_revision: forecast.map_or(0, |forecast| forecast.model_revision),
        dispatchable,
    })
}

fn model_uncertainty(model: &ActionModelStats, evidence: f64, exact: bool) -> f64 {
    let state_uncertainty = (model.state_variance_ema.mean_variance().max(0.0) / evidence).sqrt();
    let utility_uncertainty = (model.utility_variance_ema.max(0.0001) / evidence).sqrt();
    (state_uncertainty + utility_uncertainty + if exact { 0.0 } else { 0.25 }).clamp(0.0, 1.0)
}

fn coordinated_effect(
    first: &str,
    second: &str,
    evidence: &CandidateEvidence<'_>,
    state: DynamicsState,
) -> Option<Candidate> {
    let mut families = [first.split_once(':')?.0, second.split_once(':')?.0];
    families.sort_unstable();
    let key = format!("coordinated:{}+{}", families[0], families[1]);
    candidate_for_key(&key, false, evidence, state)
}

fn effect_at_state(
    candidate: &Candidate,
    dynamics: Option<&CausalDynamicsModel>,
    workload: &str,
    context: &TelemetryContextSummary,
    state: DynamicsState,
    installation_id: InstallationId,
) -> (WorldStateDelta, f64, bool) {
    let Some(forecast) = dynamics.and_then(|dynamics| {
        dynamics.predict_action_from_state(
            &candidate.key,
            workload,
            context,
            state,
            installation_id,
        )
    }) else {
        return (
            candidate.effect,
            candidate.uncertainty,
            candidate.authoritative,
        );
    };
    if forecast.out_of_support || !forecast.ranking_eligible {
        return (
            candidate.legacy_effect,
            candidate.legacy_uncertainty,
            candidate.legacy_authoritative,
        );
    }
    let weight = dynamics_forecast_weight(&forecast) * candidate.decision_value_weight;
    let effect = candidate
        .legacy_effect
        .blend_available(forecast.mean_delta, weight);
    let uncertainty = ((1.0 - weight) * candidate.legacy_uncertainty
        + weight * forecast.uncertainty)
        .clamp(0.0, 1.0);
    (
        effect,
        uncertainty,
        candidate.legacy_authoritative
            && forecast.authoritative
            && candidate.decision_value_authority,
    )
}

fn decision_value_calibration_for(
    action_key: &str,
    workload: &str,
    records: Option<&[CalibrationRecord]>,
) -> (bool, f64, f64, f64, bool) {
    let Some(records) = records else {
        // Legacy direct planner callers and unit fixtures predate decision-value
        // calibration. Preserve their behavior; the live WorldModel always
        // supplies the bounded calibration records through TrustedTelemetryView.
        return (false, 0.0, 0.0, 1.0, true);
    };
    let Some((prefix, _)) = action_key.split_once(':') else {
        return (false, 0.0, 1.0, 0.0, false);
    };
    let Some(family) = ActuatorFamily::ALL
        .into_iter()
        .find(|family| family.as_str() == prefix)
    else {
        return (false, 0.0, 1.0, 0.0, false);
    };
    let exact_action = canonical_action_class(family, action_key);
    let workload = canonical_workload(workload);

    let aggregate = |family_fallback: bool| {
        let mut samples = 0_u64;
        let mut risk = 0.0_f64;
        let mut matched = false;
        for record in records.iter().filter(|record| {
            record.key.producer == ProducerId::WorldModel
                && record.key.workload == workload
                && record.counterfactual_advantage_count > 0
        }) {
            let scope_matches = match (&record.key.action, family_fallback) {
                (CalibrationActionScope::Exact(action), false) => {
                    exact_action.as_deref() == Some(action.as_str())
                }
                (CalibrationActionScope::Family(record_family), true) => *record_family == family,
                _ => false,
            };
            if !scope_matches {
                continue;
            }
            matched = true;
            samples = samples.saturating_add(record.counterfactual_advantage_count);
            let record_risk = if record.bellman_residual_count > 0 {
                record
                    .counterfactual_normalized_mae_ema
                    .max(record.bellman_normalized_mae_ema)
            } else {
                record.counterfactual_normalized_mae_ema
            };
            risk = risk.max(record_risk.clamp(0.0, 1.0));
        }
        matched.then_some((samples, risk))
    };

    let (samples, risk, exact_scope) = if let Some((samples, risk)) = aggregate(false) {
        (samples, risk, true)
    } else if let Some((samples, risk)) = aggregate(true) {
        (samples, risk, false)
    } else {
        return (false, 0.0, 1.0, 0.0, false);
    };
    let support = (samples as f64 / (samples as f64 + 10.0)).clamp(0.0, 1.0);
    // Reuse the existing calibration store's bad-window threshold (0.15) for
    // authority and its >=20 Gold validated boundary. Ranking remains softer,
    // but high empirical error (>0.65 normalized) blocks imagined influence.
    let weight = if risk > 0.65 {
        0.0
    } else {
        (support * (1.0 - risk)).clamp(0.0, 1.0)
    };
    let authority = exact_scope && samples >= 20 && risk <= 0.15;
    (true, support, risk, weight, authority)
}

fn baseline_drift(
    dynamics: Option<&CausalDynamicsModel>,
    workload: &str,
    context: &TelemetryContextSummary,
    state: DynamicsState,
    installation_id: InstallationId,
    fallback: WorldStateDelta,
) -> (WorldStateDelta, bool) {
    let Some(forecast) = dynamics.and_then(|dynamics| {
        dynamics.predict_baseline_from_state(workload, context, state, installation_id)
    }) else {
        return (fallback, false);
    };
    let learned = forecast.mean_delta.scaled(STEP_CYCLES);
    if forecast.out_of_support || !forecast.ranking_eligible {
        return (fallback, false);
    }
    let maturity = forecast.effective_evidence / (forecast.effective_evidence + 24.0);
    let confidence = (1.0 - forecast.uncertainty).clamp(0.0, 1.0)
        * (1.0 - forecast.calibration_risk).clamp(0.0, 1.0)
        * forecast.empirical_support
        * maturity
        * 0.70;
    (
        fallback
            .blend_available(learned, confidence)
            .clamped(-0.20, 0.20),
        true,
    )
}

fn transition_model_ready(
    model: &ActionModelStats,
    context: &TelemetryContextSummary,
    installation_id: InstallationId,
) -> bool {
    model.quality_ema >= MIN_MODEL_QUALITY
        && model.last_observed_unix > 0
        && context.timestamp_unix >= model.last_observed_unix
        && context.timestamp_unix - model.last_observed_unix <= MODEL_MAX_AGE_SECS
        && model.effective_state_evidence_at(context.timestamp_unix) >= MIN_STATE_EVIDENCE
        && model.state_delta_ema.is_finite()
        && model.state_delta_ema.observed_count() > 0
        && model.state_variance_ema.is_finite()
        && installation_id.is_known()
        && model.installation_id == installation_id
        && HardwareRegime::from_context(context).is_known()
        && model.hardware_regime.matches_context(context)
}

fn dynamics_forecast_weight(forecast: &crate::engine::causal_dynamics::DynamicsForecast) -> f64 {
    if forecast.out_of_support || !forecast.ranking_eligible {
        return 0.0;
    }
    let trusted = forecast.evidence_id.is_some();
    let ceiling = if trusted && forecast.authoritative {
        0.85
    } else if forecast.authoritative {
        0.70
    } else {
        0.35
    };
    let calibration = (1.0 - forecast.calibration_risk).clamp(0.0, 1.0);
    let precision = (1.0 - 0.50 * forecast.uncertainty).clamp(0.0, 1.0);
    (ceiling * forecast.empirical_support * calibration * precision).clamp(0.0, ceiling)
}

fn ambient_followups(context: &TelemetryContextSummary) -> Vec<&'static str> {
    let mut followups = Vec::with_capacity(MAX_AMBIENT_FOLLOWUPS);
    if !context.markov_prewarm_active
        && context.markov_prediction_confidence >= 0.35
        && (0.0..=20.0).contains(&context.markov_prediction_eta_secs)
    {
        followups.push("markov_prewarm:predicted_app");
    }
    if context.app_launching || context.window_op_active || context.markov_prewarm_active {
        followups.push("interaction_qos:foreground");
    }
    followups
}

fn diagnose_bottlenecks(
    current: DynamicsState,
    baseline_forecast: Option<WorldStateDelta>,
) -> WorldBottleneckDiagnosis {
    const AXIS_NAMES: [&str; 20] = [
        "memory-pressure",
        "fluidity",
        "perceptual-latency",
        "energy",
        "cpu",
        "thermal",
        "thrashing",
        "stall",
        "compressor",
        "swap-growth",
        "refault",
        "scheduler-jitter",
        "windowserver",
        "sampled-process-io",
        "network-retransmit",
        "network-drop",
        "gpu",
        "oom-risk",
        "apollo-cycle-cost",
        "apollo-failure-rate",
    ];
    let baseline = baseline_forecast.unwrap_or_default();
    let deltas = baseline.values();
    let mut ranked = Vec::with_capacity(AXIS_NAMES.len());
    for (index, name) in AXIS_NAMES.iter().enumerate() {
        let Some(burden) = current.axis_burden(index) else {
            continue;
        };
        let worsening = if baseline.is_observed(index) {
            let delta = deltas[index];
            if index == WORLD_AXIS_FLUIDITY {
                (-delta).max(0.0)
            } else {
                delta.max(0.0)
            }
        } else {
            0.0
        };
        ranked.push((burden + 0.50 * worsening, *name));
    }
    ranked.sort_by(|left, right| right.0.total_cmp(&left.0).then_with(|| left.1.cmp(right.1)));
    let dominant = ranked
        .first()
        .filter(|(score, _)| *score > 0.05)
        .map(|(_, name)| (*name).to_string());
    let coupled = ranked
        .first()
        .map(|(top, _)| (0.15_f64).max(*top * 0.65))
        .map(|threshold| {
            ranked
                .iter()
                .skip(1)
                .filter(|(score, _)| *score >= threshold)
                .take(3)
                .map(|(_, name)| (*name).to_string())
                .collect()
        })
        .unwrap_or_default();
    WorldBottleneckDiagnosis {
        dominant,
        coupled,
        available_axes: current.available_axes(),
        baseline_forecast_axes: baseline.observed_axes,
    }
}

fn action_cost(key: &str) -> f64 {
    match key.split_once(':').map(|(family, _)| family) {
        Some("unfreeze") => 0.001,
        Some("io_shaping") => 0.002,
        Some("boost" | "thread_qos" | "interaction_qos") => 0.003,
        Some("markov_prewarm") => 0.004,
        Some("throttle" | "memorystatus") => 0.006,
        Some("sysctl" | "predictive_threshold") => 0.008,
        Some("freeze" | "quarantine" | "spotlight") => 0.015,
        _ => 0.007,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::evidence::EvidenceCandidate;
    use crate::engine::evidence_promotion::EvidencePromotion;

    const LOCAL_ID: InstallationId = InstallationId(7);

    fn context(cycle: u64) -> TelemetryContextSummary {
        TelemetryContextSummary {
            cycle,
            timestamp_unix: 1_800_000_000 + cycle as i64,
            workload: "coding".to_string(),
            memory_pressure: 0.40,
            fluidity_score: 0.70,
            package_watts: Some(4.0),
            cpu_max_busy: 0.50,
            cpu_core_count: 10,
            thermal_score: 0.20,
            thermal_available: true,
            collector_pressure_alive: true,
            p_core_count: 4,
            e_core_count: 6,
            total_ram_bytes: 16 * 1024 * 1024 * 1024,
            markov_prediction_confidence: 0.60,
            markov_prediction_eta_secs: 4.0,
            ..TelemetryContextSummary::default()
        }
    }

    fn model(context: &TelemetryContextSummary, utility: f64, fluidity: f64) -> ActionModelStats {
        ActionModelStats {
            observations: 12,
            utility_ema: utility,
            evidence_mass: 12.0,
            utility_variance_ema: 0.0001,
            state_delta_ema: WorldStateDelta {
                fluidity,
                ..WorldStateDelta::default()
            }
            .with_observed_axes(WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY)),
            state_variance_ema: WorldStateDelta::default()
                .with_observed_axes(WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY)),
            state_evidence_mass: 12.0,
            quality_ema: 1.0,
            last_cycle: context.cycle,
            last_observed_unix: context.timestamp_unix,
            hardware_regime: HardwareRegime::from_context(context),
            installation_id: LOCAL_ID,
            ..ActionModelStats::default()
        }
    }

    fn warmed_memory() -> (TemporalMemory, TelemetryContextSummary) {
        let mut memory = TemporalMemory::default();
        let mut latest = context(1);
        for cycle in 1..=6 {
            latest = context(cycle);
            latest.fluidity_score += cycle as f64 * 0.001;
            memory.observe(&latest);
        }
        (memory, latest)
    }

    #[test]
    fn measurement_forecast_has_exact_horizon_and_no_imagined_followups() {
        let (memory, latest) = warmed_memory();
        for horizon in [3, 5, 30] {
            let mut action = model(&latest, 0.90, 0.05);
            action.state_horizon_cycles = horizon;
            let mut models = HashMap::from([("boost:Editor".to_string(), action)]);
            let forecast = forecast_action_measurement(
                &memory,
                Some(&latest),
                LOCAL_ID,
                &models,
                "boost:Editor",
                "coding",
                horizon,
            )
            .expect("exact measured transition horizon");
            assert_eq!(forecast.state.horizon_cycles, horizon);
            assert_eq!(forecast.state.action_count, 1);
            let expected = crate::engine::telemetry_medallion::decompose_utility(
                ActuatorFamily::Boost,
                forecast.state.action_minus_baseline,
            );
            assert_eq!(forecast.expected_utility, expected.apollo_utility);
            assert!(!forecast.state.authoritative);
            models.insert(
                "markov_prewarm:predicted_app".into(),
                model(&latest, 1.0, 0.90),
            );
            let again = forecast_action_measurement(
                &memory,
                Some(&latest),
                LOCAL_ID,
                &models,
                "boost:Editor",
                "coding",
                horizon,
            )
            .unwrap();
            assert_eq!(
                again, forecast,
                "unexecuted followups must not improve the prediction"
            );
            assert!(forecast_action_measurement(
                &memory,
                Some(&latest),
                LOCAL_ID,
                &models,
                "boost:Editor",
                "coding",
                horizon + 1,
            )
            .is_none());
            models.get_mut("boost:Editor").unwrap().state_horizon_cycles = 0;
            assert!(
                forecast_action_measurement(
                    &memory,
                    Some(&latest),
                    LOCAL_ID,
                    &models,
                    "boost:Editor",
                    "coding",
                    horizon,
                )
                .is_none(),
                "legacy horizon is not measured support"
            );
        }
    }

    #[test]
    fn temporal_memory_deduplicates_and_resets_discontinuities() {
        let mut memory = TemporalMemory::default();
        memory.observe(&context(10));
        memory.observe(&context(10));
        assert_eq!(memory.samples(), 1);
        memory.observe(&context(11));
        assert_eq!(memory.samples(), 2);
        memory.observe(&context(1));
        assert_eq!(memory.samples(), 1);
    }

    #[test]
    fn bottleneck_diagnosis_is_coupled_and_never_invents_missing_axes() {
        let mut current = context(20);
        current.memory_pressure = 0.85;
        current.fluidity_score = 0.95;
        current.cpu_max_busy = 0.60;
        current.thermal_score = 0.30;
        current.apollo_cycle_p95_ms = Some(52.5); // normalized self-cost = 0.70
        current.gpu_active_residency = None;
        let state = DynamicsState::from_context(&current);
        let baseline = WorldStateDelta {
            pressure: 0.03,
            cpu: 0.04,
            ..WorldStateDelta::default()
        }
        .with_observed_axes(
            WorldStateDelta::axis_bit(WORLD_AXIS_PRESSURE)
                | WorldStateDelta::axis_bit(crate::engine::telemetry_medallion::WORLD_AXIS_CPU),
        );

        let diagnosis = diagnose_bottlenecks(state, Some(baseline));
        assert_eq!(diagnosis.dominant.as_deref(), Some("memory-pressure"));
        assert!(diagnosis
            .coupled
            .iter()
            .any(|axis| axis == "apollo-cycle-cost"));
        assert!(diagnosis.coupled.iter().any(|axis| axis == "cpu"));
        assert_eq!(
            diagnosis.available_axes & WorldStateDelta::axis_bit(WORLD_AXIS_GPU),
            0,
            "missing GPU sensor must not become a healthy/diagnosed zero"
        );
        assert_eq!(diagnosis.baseline_forecast_axes, baseline.observed_axes);
    }

    #[test]
    fn explicit_no_action_win_reports_evidence_quality_instead_of_abstention() {
        let (memory, latest) = warmed_memory();
        let models = HashMap::from([("boost:Editor".to_string(), model(&latest, -0.20, -0.10))]);
        let plan = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            &["boost:Editor".to_string()],
            "coding",
        );

        assert!(plan.no_action_won);
        assert_eq!(plan.best_first, None);
        assert_eq!(
            plan.no_action_reason,
            Some("authoritative_nonpositive_advantage")
        );
        assert_ne!(plan.abstention_reason, Some("transition_evidence"));
    }

    #[test]
    fn rollout_prefers_action_with_useful_followup() {
        let (memory, latest) = warmed_memory();
        let models = HashMap::from([
            ("boost:Editor".to_string(), model(&latest, 0.01, 0.01)),
            ("boost:Browser".to_string(), model(&latest, 0.02, 0.01)),
            (
                "markov_prewarm:predicted_app".to_string(),
                model(&latest, 0.04, 0.02),
            ),
            (
                "coordinated:boost+markov_prewarm".to_string(),
                model(&latest, 0.08, 0.05),
            ),
        ]);
        let plan = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            &["boost:Editor".to_string(), "boost:Browser".to_string()],
            "coding",
        );
        assert_eq!(plan.best_first.as_deref(), Some("boost:Browser"));
        assert_eq!(
            plan.best_second.as_deref(),
            Some("markov_prewarm:predicted_app")
        );
        assert!(plan.authoritative);
        assert!(plan.expected_gain > 0.0);
    }

    #[test]
    fn rollout_work_is_beam_bounded() {
        let (memory, latest) = warmed_memory();
        let mut models = HashMap::new();
        let keys: Vec<String> = (0..64).map(|index| format!("boost:p{index}")).collect();
        for key in &keys {
            models.insert(key.clone(), model(&latest, 0.01, 0.01));
        }
        let plan = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            &keys,
            "coding",
        );
        assert!(plan.candidates <= (MAX_DISPATCHABLE + MAX_AMBIENT_FOLLOWUPS) as u64);
        assert!(
            plan.sequences_evaluated
                <= (MAX_DISPATCHABLE + BEAM_WIDTH * (MAX_DISPATCHABLE + MAX_AMBIENT_FOLLOWUPS))
                    as u64
        );
    }

    #[test]
    fn single_query_preserves_full_scores_with_and_without_ambient_evidence() {
        let (memory, latest) = warmed_memory();
        let models = HashMap::from([
            ("boost:Editor".to_string(), model(&latest, 0.03, 0.02)),
            ("boost:*".to_string(), model(&latest, 0.09, 0.03)),
            ("markov_prewarm:*".to_string(), model(&latest, 0.80, 0.45)),
        ]);
        for trusted in [false, true] {
            for key in [
                "boost:Editor",
                "boost:Other",
                "freeze:Unknown",
                "markov_prewarm:predicted_app",
            ] {
                let full = plan_temporal_sequence(
                    &memory,
                    Some(&latest),
                    LOCAL_ID,
                    trusted,
                    &models,
                    &[key.to_string()],
                    "coding",
                );
                let expected = full
                    .action_scores
                    .get(key)
                    .copied()
                    .map(|score| (score, full.authoritative_action_scores.contains_key(key)));
                assert_eq!(
                    score_single_action(
                        &memory,
                        Some(&latest),
                        LOCAL_ID,
                        trusted,
                        &models,
                        None,
                        None,
                        key,
                        "coding",
                    ),
                    expected,
                    "{key} trusted={trusted}",
                );
            }
        }
    }

    #[test]
    fn single_query_does_not_build_ambient_candidates_on_an_intake_miss() {
        let (memory, latest) = warmed_memory();
        let models = HashMap::from([("markov_prewarm:*".to_string(), model(&latest, 0.80, 0.45))]);
        let full = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            &["freeze:Unknown".to_string()],
            "coding",
        );
        assert!(full.candidates > 0);
        let score_only = evaluate_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            None,
            None,
            ActionKeys::Single("freeze:Unknown"),
            "coding",
        );
        assert!(score_only.action_scores.is_empty());
        assert_eq!(score_only.candidates, 0);
    }

    #[test]
    #[ignore = "local comparison of planner paths; does not measure end-to-end latency"]
    fn bench_single_query_against_portfolio_on_host() {
        use std::{hint::black_box, time::Instant};

        let (memory, latest) = warmed_memory();
        let models = HashMap::from([
            ("boost:Editor".to_string(), model(&latest, 0.03, 0.02)),
            ("markov_prewarm:*".to_string(), model(&latest, 0.80, 0.45)),
        ]);
        const N: u32 = 2_000;
        for key in ["freeze:Unknown", "boost:Editor"] {
            let mut times = [Vec::new(), Vec::new()];
            for sample in 0..7 {
                for arm in [sample % 2, 1 - sample % 2] {
                    let start = Instant::now();
                    for _ in 0..N {
                        let key = black_box(key);
                        if arm == 0 {
                            let full = plan_temporal_sequence(
                                &memory,
                                Some(&latest),
                                LOCAL_ID,
                                true,
                                &models,
                                &[key.to_owned()],
                                "coding",
                            );
                            black_box(full.action_scores.get(key).copied().map(|score| {
                                (score, full.authoritative_action_scores.contains_key(key))
                            }));
                        } else {
                            black_box(score_single_action(
                                &memory,
                                Some(&latest),
                                LOCAL_ID,
                                true,
                                &models,
                                None,
                                None,
                                key,
                                "coding",
                            ));
                        }
                    }
                    times[arm].push(start.elapsed().as_secs_f64() * 1e6 / f64::from(N));
                }
            }
            for arm in &mut times {
                arm.sort_by(f64::total_cmp);
            }
            println!(
                "single_query key={key} full_us={:.3} direct_us={:.3}",
                times[0][3], times[1][3]
            );
        }
    }

    #[test]
    fn causal_dynamics_re_ranks_only_existing_specialist_actions() {
        let mut dynamics = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 1..=40 {
            let before = context(sample);
            let hardware = HardwareRegime::from_context(&before);
            dynamics.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                WorldStateDelta {
                    fluidity: 0.06,
                    pressure: -0.01,
                    ..WorldStateDelta::default()
                }
                .with_observed_axes(
                    WorldStateDelta::axis_bit(WORLD_AXIS_PRESSURE)
                        | WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY),
                ),
                4,
                0.98,
                before.timestamp_unix + 4,
                hardware,
                LOCAL_ID,
                sample,
            );
            dynamics.observe_action(
                "boost:Browser",
                "boost",
                "coding",
                &before,
                WorldStateDelta {
                    fluidity: -0.04,
                    pressure: 0.01,
                    ..WorldStateDelta::default()
                }
                .with_observed_axes(
                    WorldStateDelta::axis_bit(WORLD_AXIS_PRESSURE)
                        | WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY),
                ),
                4,
                0.98,
                before.timestamp_unix + 4,
                hardware,
                LOCAL_ID,
                1_000 + sample,
            );
        }
        let mut memory = TemporalMemory::default();
        let mut latest = context(100);
        for cycle in 95..=100 {
            latest = context(cycle);
            memory.observe(&latest);
        }
        let models = HashMap::from([
            ("boost:Editor".to_string(), model(&latest, 0.02, 0.01)),
            ("boost:Browser".to_string(), model(&latest, 0.02, 0.01)),
        ]);
        let proposed = ["boost:Editor".to_string(), "boost:Browser".to_string()];
        let plan = plan_temporal_sequence_with_dynamics(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            Some(&dynamics),
            None,
            &proposed,
            "coding",
        );

        assert_eq!(plan.dynamics_predictions, 2);
        assert_eq!(plan.dynamics_ranking_predictions, 2);
        assert_eq!(plan.best_first.as_deref(), Some("boost:Editor"));
        assert!(plan.action_scores.keys().all(|key| proposed.contains(key)));
        assert!(plan.dynamics_mean_uncertainty.is_finite());
    }

    #[test]
    fn unvalidated_dynamics_is_observed_but_has_zero_planner_influence() {
        let mut dynamics = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 1..=6 {
            let before = context(sample);
            dynamics.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                WorldStateDelta {
                    pressure: 0.50,
                    fluidity: -0.50,
                    ..WorldStateDelta::default()
                }
                .with_observed_axes(
                    WorldStateDelta::axis_bit(WORLD_AXIS_PRESSURE)
                        | WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY),
                ),
                4,
                0.98,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let mut memory = TemporalMemory::default();
        let mut latest = context(100);
        for cycle in 95..=100 {
            latest = context(cycle);
            memory.observe(&latest);
        }
        let models = HashMap::from([("boost:Editor".to_string(), model(&latest, 0.04, 0.04))]);
        let actions = ["boost:Editor".to_string()];
        let legacy = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            &actions,
            "coding",
        );
        let shadow = plan_temporal_sequence_with_dynamics(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            Some(&dynamics),
            None,
            &actions,
            "coding",
        );

        assert_eq!(shadow.dynamics_predictions, 1);
        assert_eq!(shadow.dynamics_ranking_predictions, 0);
        assert_eq!(shadow.dynamics_authoritative_predictions, 0);
        assert!(!shadow.dynamics_baseline_used);
        assert!((shadow.expected_gain - legacy.expected_gain).abs() < 1e-12);
        assert_eq!(shadow.authoritative, legacy.authoritative);
    }

    #[test]
    fn legacy_scalar_model_cannot_drive_rollout() {
        let (memory, latest) = warmed_memory();
        let models = HashMap::from([(
            "boost:Editor".to_string(),
            ActionModelStats {
                utility_ema: 0.5,
                evidence_mass: 64.0,
                quality_ema: 1.0,
                last_observed_unix: latest.timestamp_unix,
                hardware_regime: HardwareRegime::from_context(&latest),
                installation_id: LOCAL_ID,
                ..ActionModelStats::default()
            },
        )]);
        let plan = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            &["boost:Editor".to_string()],
            "coding",
        );
        assert_eq!(plan.abstention_reason, Some("transition_evidence"));
        assert!(plan.action_scores.is_empty());
    }

    #[test]
    fn immature_exact_transition_stays_in_exploratory_lane() {
        let (memory, latest) = warmed_memory();
        let mut immature = model(&latest, 0.08, 0.04);
        immature.observations = 4;
        immature.evidence_mass = 4.0;
        immature.state_evidence_mass = 4.0;
        let models = HashMap::from([("boost:Editor".to_string(), immature)]);
        let plan = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            &["boost:Editor".to_string()],
            "coding",
        );

        assert!(plan.action_scores.contains_key("boost:Editor"));
        assert!(plan.authoritative_action_scores.is_empty());
        assert!(!plan.authoritative);
        assert_eq!(plan.abstention_reason, Some("ranking_only"));
    }

    #[test]
    fn speculative_winner_does_not_hide_authoritative_one_step() {
        let (memory, latest) = warmed_memory();
        let models = HashMap::from([
            ("boost:Editor".to_string(), model(&latest, 0.03, 0.02)),
            ("markov_prewarm:*".to_string(), model(&latest, 0.80, 0.45)),
        ]);
        let plan = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            &["boost:Editor".to_string()],
            "coding",
        );

        assert_eq!(plan.best_first.as_deref(), Some("boost:Editor"));
        assert_eq!(
            plan.best_second.as_deref(),
            Some("markov_prewarm:predicted_app")
        );
        assert_eq!(
            plan.authoritative_best_first.as_deref(),
            Some("boost:Editor")
        );
        assert_eq!(plan.authoritative_best_second, None);
        assert!(plan.authoritative);
        assert!(plan.authoritative_expected_gain > 0.0);
    }

    #[test]
    fn empty_specialist_set_is_reported_as_idle_not_missing_evidence() {
        let (memory, latest) = warmed_memory();
        let plan = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &HashMap::new(),
            &[],
            "coding",
        );
        assert_eq!(plan.abstention_reason, Some("idle_no_latency_work"));
        assert_eq!(plan.candidates, 0);
        assert_eq!(plan.sequences_evaluated, 0);
    }

    #[test]
    fn the_idle_reason_names_the_missing_candidates_not_a_missing_accelerator() {
        // The planner never consults hardware. Its caller passes only
        // BoostProcess and interactive-QoS keys, so an empty set means no
        // latency-directed action was proposed — a claim about the workload,
        // not about the ANE or the GPU being unavailable.
        let (memory, latest) = warmed_memory();
        let idle = plan_temporal_sequence(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &HashMap::new(),
            &[],
            "coding",
        );
        let reason = idle.abstention_reason.unwrap_or_default();
        assert!(
            !reason.contains("accelerator"),
            "the reason must not claim a hardware accelerator verdict: {reason}"
        );
        assert!(
            reason.contains("latency"),
            "the reason names the missing work: {reason}"
        );
    }

    fn train_action(
        dynamics: &mut CausalDynamicsModel,
        action_key: &str,
        family: &str,
        last_sample_id: u64,
        fluidity: f64,
        pressure: f64,
    ) {
        for sample in 1..=40 {
            let before = context(sample);
            let sample_id = if sample == 40 { last_sample_id } else { sample };
            dynamics.observe_action(
                action_key,
                family,
                "coding",
                &before,
                WorldStateDelta {
                    fluidity,
                    pressure,
                    ..WorldStateDelta::default()
                }
                .with_observed_axes(
                    WorldStateDelta::axis_bit(WORLD_AXIS_PRESSURE)
                        | WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY),
                ),
                4,
                0.98,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample_id,
            );
        }
    }

    fn promotion_for_sample(sample_id: u64, evidence_id: u128) -> EvidencePromotion {
        use crate::engine::credit_assignment::attribute;
        use crate::engine::decision_ledger::{
            DecisionId, MeasurementWindow, ObservedOutcome, TelemetryOutcomeSample,
        };
        use crate::engine::telemetry_medallion::{EvidenceProvenance, EvidenceTier};

        let measured = |action_id, decision_id, pre: &TelemetryContextSummary, post| {
            ObservedOutcome::measured(
                action_id,
                DecisionId(decision_id),
                TelemetryOutcomeSample::for_test(
                    pre,
                    post,
                    MeasurementWindow {
                        opened_cycle: pre.cycle,
                        closed_cycle: post.cycle,
                        horizon_cycles: post.cycle.saturating_sub(pre.cycle),
                    },
                    0.12,
                    0.93,
                    EvidenceProvenance::ObservedLocal,
                    EvidenceTier::Gold,
                ),
            )
            .expect("telemetry supplied both ends of a window")
        };
        let control_pre = context(10);
        let mut control_post = context(13);
        control_post.memory_pressure = 0.55;
        let treatment_pre = context(20);
        let mut treatment_post = context(23);
        treatment_post.memory_pressure = 0.41;
        let control = attribute(&measured(7, 11, &control_pre, &control_post), &[]);
        let treatment = attribute(
            &measured(sample_id, 21, &treatment_pre, &treatment_post),
            &[],
        );
        let candidate = EvidenceCandidate::from_attributed_pair(evidence_id, &treatment, &control)
            .expect("a local comparison is a candidate");
        let now = treatment_post.timestamp_unix;
        EvidencePromotion {
            evidence_id: EvidenceId(evidence_id),
            candidate,
            acceptance_sequence: 1,
            confidence: 0.92,
            repetitions: 3,
            contradiction_count: 0,
            first_seen_unix: now,
            last_verified_unix: now,
        }
    }

    fn score_key(
        dynamics: &CausalDynamicsModel,
        action_key: &str,
        extra: &[(&str, f64, f64)],
    ) -> SequenceActionScore {
        score_key_with_calibration(dynamics, action_key, extra, None)
    }

    fn score_key_with_calibration(
        dynamics: &CausalDynamicsModel,
        action_key: &str,
        extra: &[(&str, f64, f64)],
        decision_calibration: Option<&[CalibrationRecord]>,
    ) -> SequenceActionScore {
        let mut memory = TemporalMemory::default();
        let mut latest = context(100);
        for cycle in 95..=100 {
            latest = context(cycle);
            memory.observe(&latest);
        }
        let mut models = HashMap::from([(action_key.to_string(), model(&latest, 0.02, 0.01))]);
        for (key, utility, fluidity) in extra {
            models.insert((*key).to_string(), model(&latest, *utility, *fluidity));
        }
        let proposed: Vec<String> = std::iter::once(action_key.to_string())
            .chain(extra.iter().map(|(key, _, _)| (*key).to_string()))
            .collect();
        let plan = plan_temporal_sequence_with_dynamics(
            &memory,
            Some(&latest),
            LOCAL_ID,
            true,
            &models,
            Some(dynamics),
            decision_calibration,
            &proposed,
            "coding",
        );
        plan.action_scores
            .get(action_key)
            .copied()
            .expect("scorer ranked the learned action")
    }

    fn temporal_calibration_record(samples: u64, risk: f64) -> CalibrationRecord {
        CalibrationRecord {
            key: crate::engine::model_calibration::CalibrationKey {
                producer: ProducerId::WorldModel,
                action: CalibrationActionScope::Exact("boost:action".to_string()),
                workload: "coding".to_string(),
                ..crate::engine::model_calibration::CalibrationKey::default()
            },
            installation_id: LOCAL_ID,
            counterfactual_advantage_count: samples,
            counterfactual_normalized_mae_ema: risk,
            ..CalibrationRecord::default()
        }
    }

    #[test]
    fn decision_value_calibration_separately_routes_imagined_model_influence() {
        let mut dynamics = CausalDynamicsModel::new(LOCAL_ID);
        train_action(&mut dynamics, "boost:Editor", "boost", 40, 0.06, -0.01);

        let legacy_fixture = score_key(&dynamics, "boost:Editor", &[]);
        assert!(legacy_fixture.model_influence > 0.0);

        let uncalibrated = score_key_with_calibration(&dynamics, "boost:Editor", &[], Some(&[]));
        assert_eq!(uncalibrated.model_influence, 0.0);
        assert!(!uncalibrated.decision_value_calibrated);
        assert_eq!(uncalibrated.decision_value_calibration_risk, 1.0);

        let good = [temporal_calibration_record(20, 0.10)];
        let calibrated = score_key_with_calibration(&dynamics, "boost:Editor", &[], Some(&good));
        assert!(calibrated.model_influence > 0.0);
        assert!(calibrated.decision_value_calibrated);
        assert!(calibrated.decision_value_support > 0.0);
        assert!((calibrated.decision_value_calibration_risk - 0.10).abs() < f64::EPSILON);

        let bad = [temporal_calibration_record(20, 0.90)];
        let blocked = score_key_with_calibration(&dynamics, "boost:Editor", &[], Some(&bad));
        assert_eq!(blocked.model_influence, 0.0);
        assert!(blocked.decision_value_calibrated);
        assert!((blocked.decision_value_calibration_risk - 0.90).abs() < f64::EPSILON);
    }

    /// Test F. A trusted edge later changes an action's scoring.
    #[test]
    fn a_trusted_edge_later_changes_an_actions_scoring() {
        let mut dynamics = CausalDynamicsModel::new(LOCAL_ID);
        train_action(&mut dynamics, "boost:Editor", "boost", 40, 0.06, -0.01);
        let before = score_key(&dynamics, "boost:Editor", &[]);
        assert!(
            before.evidence_id.is_none(),
            "passive Gold is not a trusted C8 ranking link"
        );

        let promotion = promotion_for_sample(40, 91);
        let now = promotion.last_verified_unix;
        assert!(
            dynamics.promote_interventional(&promotion, now),
            "C7 promotion must land on the trained sample"
        );
        assert!(
            dynamics
                .causal_edge("boost:Editor")
                .is_some_and(|edge| edge.trusted),
            "C8 reads the C7 trusted flag; Contradict does not destust it"
        );

        let after = score_key(&dynamics, "boost:Editor", &[]);
        assert_ne!(
            before.expected_gain, after.expected_gain,
            "a trusted edge later changes an action's scoring"
        );
        assert_eq!(
            after.evidence_id,
            Some(EvidenceId(91)),
            "the scoring change is attributable through evidence_id"
        );
        assert!(after.model_revision > 0);
    }

    /// Test G. That change is recorded in the DecisionLedger.
    #[test]
    fn that_change_is_recorded_in_the_decision_ledger() {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };

        let mut dynamics = CausalDynamicsModel::new(LOCAL_ID);
        train_action(&mut dynamics, "boost:Editor", "boost", 40, 0.06, -0.01);
        let before = score_key(&dynamics, "boost:Editor", &[]);
        let promotion = promotion_for_sample(40, 91);
        let now = promotion.last_verified_unix;
        assert!(dynamics.promote_interventional(&promotion, now));
        let after = score_key(&dynamics, "boost:Editor", &[]);
        assert_ne!(
            before.expected_gain, after.expected_gain,
            "a trusted edge later changes an action's scoring"
        );
        let evidence_id = after
            .evidence_id
            .expect("that change is recorded in the DecisionLedger");

        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                "boost:Editor",
                "Editor:pid:7",
                100,
                ActuatorDecisionOutcome::Applied,
                "world-sequence",
                "trusted-edge",
            )
            .with_causal_influence(evidence_id, after.model_revision),
        );
        let mut ledger = DecisionLedger::new();
        let episode = ledger.ingest_cycle_events(&mut events).remove(0);
        let influence = episode
            .envelope
            .causal_influence
            .expect("that change is recorded in the DecisionLedger");
        assert_eq!(influence.evidence_id, evidence_id);
        assert_eq!(influence.model_revision, after.model_revision);
    }

    /// Test J. Continuity/safety still veto what the causal model recommends.
    #[test]
    fn continuity_and_safety_still_veto_what_the_causal_model_recommends() {
        use crate::engine::action_types::RootAction;
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::continuity::{AuthorityPurpose, ContinuityGuardian, ContinuityIdentity};

        let mut dynamics = CausalDynamicsModel::new(LOCAL_ID);
        train_action(
            &mut dynamics,
            "freeze:WindowServer",
            "freeze",
            40,
            0.08,
            -0.04,
        );
        let promotion = promotion_for_sample(40, 77);
        let now = promotion.last_verified_unix;
        assert!(dynamics.promote_interventional(&promotion, now));
        let recommended = score_key(&dynamics, "freeze:WindowServer", &[]);
        assert!(
            recommended.evidence_id.is_some(),
            "the causal model recommends freeze:WindowServer via a trusted edge"
        );

        assert!(
            !crate::engine::safety::can_freeze("WindowServer"),
            "safety still vetoes what the causal model recommends"
        );
        assert!(
            crate::engine::safety::freeze_is_permitted("WindowServer", &[], None).is_err(),
            "safety still vetoes what the causal model recommends"
        );

        let mut continuity = ContinuityGuardian::new(ContinuityIdentity {
            cycle: 0,
            daemon_epoch: 1,
            capability_revision: 1,
            monotonic_ms: 0,
        });
        let freeze = RootAction::FreezeProcess {
            pid: 88,
            name: "WindowServer".to_string(),
            reason: "trusted-causal-edge".to_string(),
            start_sec: 1,
            start_usec: 1,
            decision_reason: DecisionReason::PressureContext,
        };
        assert!(
            continuity
                .authorize_root_action(&freeze, AuthorityPurpose::Normal)
                .is_err(),
            "Continuity still vetoes what the causal model recommends"
        );
    }
}

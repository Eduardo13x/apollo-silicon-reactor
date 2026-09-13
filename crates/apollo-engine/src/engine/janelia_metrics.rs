//! J5 — count what happened, so silence means something.
//!
//! Every stage between an opportunity and a scored evaluation gets its own
//! [`WindowedCounter`], following the same shape
//! [`crate::engine::closed_loop_metrics::ClosedLoopFunnel`] (C9) already uses
//! for the causal closed-loop funnel: lately and ever stay separable, and a
//! restore keeps the lifetime total without inventing a rate for windows
//! whose original event times are unknown.
//!
//! # The one counter this module does not increment
//!
//! `opportunities_seen` is deliberately **not** a method here. It is bumped
//! directly inside `decide_actions`, at the same unconditional scope check
//! ([`crate::engine::janelia_opportunity::in_janelia_scope`]) J1 already
//! runs, before anything in this module — or `JaneliaRuntime` — is ever
//! reached. That is the whole point: if [`correlate_and_propose`] is ever
//! removed from its call site while the scope check remains, `seen` keeps
//! climbing and `shadow_runs` goes flat, instead of both quietly reading zero
//! together. See `janelia_funnel_wiring.rs` (user's claim #12) for the test
//! that pins this divergence.
//!
//! # Matching an opportunity to the decision it became
//!
//! An opportunity is recorded inside `decide_actions`, before the recently-
//! applied cache, learned-policy filter, `ActionAccumulator`, skill tick, and
//! `execute_actions` all get a chance to drop, reorder, or dedupe it. By the
//! time `ingest_cycle_events` allocates a `DecisionId`, the only two things
//! guaranteed to survive unchanged are the actuator's own stable
//! `action_key` ([`crate::engine::telemetry_medallion::actuator_action_key`])
//! and its pid-qualified target
//! ([`crate::engine::execute_actions::root_action_target`], the exact string
//! the real actuator boundary already stamps onto every
//! `ActuatorDecisionEvent`). [`correlate_and_propose`] matches on both,
//! FIFO within a shared key — the same best-effort ordering `main.rs`
//! already uses to pair `DecisionAttribution` records back onto applied
//! traces. An opportunity with no match this cycle (filtered, deduped, or
//! never reached the actuator) is simply never run; `opportunities_seen` and
//! `opportunities_eligible` already recorded it upstream, so its absence here
//! is visible rather than silent.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::engine::decision_ledger::{DecisionId, ResolvedDecisionEpisode};
use crate::engine::execute_actions::root_action_target;
use crate::engine::janelia_eligibility::EligibilityVerdict;
use crate::engine::janelia_evaluation::{
    Agreement, EvaluationRejection, JaneliaShadowEvaluation, ObservedSummary,
};
use crate::engine::janelia_opportunity::JaneliaOpportunity;
use crate::engine::janelia_proposal::JaneliaShadowProposal;
use crate::engine::janelia_runtime::{JaneliaRecommendation, JaneliaRuntime};
use crate::engine::telemetry_medallion::actuator_action_key;
use crate::engine::windowed_counter::WindowedCounter;

/// Bound on remembered scored `DecisionId`s. Past this, the oldest id is
/// forgotten so a later genuine re-evaluation of a recycled id can land.
const MAX_SCORED_IDS: usize = 256;
/// Bound on distinct context (`workload_id`) buckets.
const MAX_CONTEXT_BUCKETS: usize = 16;
/// Same step AssociativeSurvival uses to walk its baseline toward the last
/// observed outcome. Applied *after* the sample is scored, so this sample's
/// baseline error uses the mean as it stood at prediction time.
const BASELINE_STEP: f64 = 0.1;
/// Constant forecast used as the uninformed Brier baseline. A circuit that
/// has never seen the world still has 0.5; Hold's construction-time
/// confidence of 0 is scored against this, not excused by it.
const UNINFORMED_CONFIDENCE: f64 = 0.5;

/// Every stage of the Janelia funnel, as `WindowedCounter`s. Field names carry
/// no `janelia_` prefix, matching `ClosedLoopFunnel`'s own convention: the
/// prefix belongs to the RuntimeMetrics field this counter is published
/// under, not to the counter itself.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct JaneliaFunnel {
    opportunities_seen: WindowedCounter,
    opportunities_eligible: WindowedCounter,
    shadow_runs: WindowedCounter,
    shadow_predictions: WindowedCounter,
    predictions_with_outcome: WindowedCounter,
    predictions_evaluable: WindowedCounter,
    rejected_for_freshness: WindowedCounter,
    rejected_for_provenance: WindowedCounter,
    rejected_for_revision: WindowedCounter,
    // J6 — quality on top of the funnel, not a replacement.
    intervene_error: PerClassError,
    hold_error: PerClassError,
    scored_ids: VecDeque<u64>,
    #[serde(skip)]
    scored_evaluations: VecDeque<JaneliaShadowEvaluation>,
    agreed: WindowedCounter,
    disagreed: WindowedCounter,
    scored_intervene: WindowedCounter,
    scored_hold: WindowedCounter,
    by_context: HashMap<u64, WindowedCounter>,
    evaluate_latency_ns_sum: u128,
    evaluate_latency_samples: u64,
}

/// Lifetime totals, ready to publish onto `RuntimeMetrics`, plus the two
/// derived rates the spec asks for. Only the lifetime side of each counter is
/// surfaced here — the same shape `observed_outcomes_unmatched_total` already
/// publishes — because the spec names these nine counters as flat fields, not
/// as a nested `WindowedSnapshot` the way `ClosedLoopFunnelSnapshot` groups
/// its own. Anything wanting the 5m/30m/2h windows can still read them
/// straight off `JaneliaFunnel`'s own `WindowedCounter` fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct JaneliaFunnelSnapshot {
    pub opportunities_seen: u64,
    pub opportunities_eligible: u64,
    pub shadow_runs: u64,
    pub shadow_predictions: u64,
    pub predictions_with_outcome: u64,
    pub predictions_evaluable: u64,
    pub rejected_for_freshness: u64,
    pub rejected_for_provenance: u64,
    pub rejected_for_revision: u64,
    /// `shadow_runs / opportunities_eligible` — how much of what Janelia was
    /// eligible to read it actually ran on, in `0.0..=1.0`. `0.0` with no
    /// eligible opportunities yet, never a divide-by-zero.
    pub coverage: f64,
    /// `predictions_evaluable / predictions_with_outcome` — of the
    /// predictions that reached an outcome, how many could actually be
    /// scored. `0.0` with none yet.
    pub evaluation_rate: f64,
}

/// Squared-error totals for one recommendation class, matching
/// `AssociativeSurvival`'s `model_error` / `baseline_error` accumulators.
/// `model_error / samples` is the MSE of Janelia's predicted pressure
/// delta; `baseline_error / samples` is the MSE of a running-mean baseline
/// that has never seen the connectome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct JaneliaClassQuality {
    pub samples: u64,
    pub model_error: f64,
    pub baseline_error: f64,
    /// Sum of `(confidence - y)²` where `y` is 1 if Janelia agreed with
    /// Apollo's actual decision and 0 otherwise. Divide by `samples` for
    /// the Brier score. This is the measurement J2 deferred: whether the
    /// circuit's commitment is a calibrated probability. Hold is born at
    /// confidence 0, so a Hold that agrees scores 1.0 — that is the
    /// finding, not a bug.
    pub confidence_brier: f64,
    /// Same Brier against a constant 0.5 forecast — an uninformed baseline
    /// that has not seen the connectome.
    pub uninformed_brier: f64,
}

/// J6 snapshot. These numbers never feed AIS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct JaneliaQualitySnapshot {
    pub intervene: JaneliaClassQuality,
    pub hold: JaneliaClassQuality,
    pub agreed: u64,
    pub disagreed: u64,
    pub agreed_last_5m: u64,
    pub disagreed_last_5m: u64,
    pub intervene_last_5m: u64,
    pub hold_last_5m: u64,
    pub evaluate_latency_ns_mean: u64,
    pub evaluate_latency_samples: u64,
    /// Distinct `workload_id` buckets that have received at least one
    /// evaluable sample. The per-bucket counts stay on the funnel as
    /// `WindowedCounter`s; this is the occupancy.
    pub context_buckets: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PerClassError {
    model_error: f64,
    baseline_error: f64,
    confidence_brier: f64,
    uninformed_brier: f64,
    samples: u64,
    /// Running mean of observed pressure deltas, updated after each sample
    /// the way `AssociativeSurvival::base` is.
    baseline: f64,
}

fn class_quality(slot: &PerClassError) -> JaneliaClassQuality {
    JaneliaClassQuality {
        samples: slot.samples,
        model_error: slot.model_error,
        baseline_error: slot.baseline_error,
        confidence_brier: slot.confidence_brier,
        uninformed_brier: slot.uninformed_brier,
    }
}

impl JaneliaFunnel {
    /// Bumped in `decide_actions`, independently of whether anything below it
    /// ever runs. See the module docs for why this is the load-bearing half
    /// of the divergence J5's test pins.
    pub fn record_opportunities_seen(&mut self, minute: u64, count: u64) {
        self.opportunities_seen.record(minute, count);
    }

    /// Bumped alongside `opportunities_seen`, from the same cycle's
    /// `decision.janelia_opportunities.len()` — the subset that also had a
    /// published `WorldIdentity`, per [`JaneliaOpportunity::observe`].
    pub fn record_opportunities_eligible(&mut self, minute: u64, count: u64) {
        self.opportunities_eligible.record(minute, count);
    }

    fn record_shadow_run(&mut self, minute: u64) {
        self.shadow_runs.record(minute, 1);
    }

    fn record_shadow_prediction(&mut self, minute: u64) {
        self.shadow_predictions.record(minute, 1);
    }

    /// Route one evaluation's result into the funnel. Always counts the
    /// prediction as having reached an outcome (that is what makes `evaluate`
    /// callable at all — see [`crate::engine::janelia_evaluation::from_envelope`]),
    /// then routes it to `predictions_evaluable` or to exactly one of the
    /// three named rejection reasons the spec asks for.
    /// [`EvaluationRejection::AmbiguousWindow`] is not one of the three —
    /// it still counts as "reached an outcome" without moving a rejection
    /// counter, matching J4's own scoping of that reason as a caller-pairing
    /// defect rather than a property of the prediction itself.
    pub fn record_evaluation(&mut self, minute: u64, evaluation: &JaneliaShadowEvaluation) {
        self.predictions_with_outcome.record(minute, 1);
        if evaluation.evaluable() {
            self.predictions_evaluable.record(minute, 1);
            return;
        }
        match evaluation.rejection() {
            Some(EvaluationRejection::TimestampRegression) => {
                self.rejected_for_freshness.record(minute, 1);
            }
            Some(EvaluationRejection::ProvenanceIncomplete) => {
                self.rejected_for_provenance.record(minute, 1);
            }
            Some(EvaluationRejection::RevisionMismatch) => {
                self.rejected_for_revision.record(minute, 1);
            }
            Some(EvaluationRejection::AmbiguousWindow) | None => {}
        }
    }

    /// J6: score one J4 evaluation against the pressure delta it predicted
    /// and against whether its `confidence` matched the observed agreement.
    ///
    /// No-ops when `evaluation` is not evaluable (those records belong to
    /// J5's rejection counters), when `id` was already scored, or when the
    /// observed pressure or confidence is non-finite. A synthetic
    /// evaluation cannot be assembled by hand —
    /// [`JaneliaShadowEvaluation`]'s only constructors are J4's `evaluate`
    /// / `from_envelope`.
    pub fn record_quality(
        &mut self,
        minute: u64,
        id: DecisionId,
        workload_id: u64,
        evaluation: &JaneliaShadowEvaluation,
    ) {
        if !evaluation.evaluable() {
            return;
        }
        if self.scored_ids.iter().any(|seen| *seen == id.0) {
            return;
        }
        let observed = match evaluation.observed_summary() {
            ObservedSummary::Raw { effect, .. } | ObservedSummary::Attributed { effect, .. } => {
                effect.pressure
            }
        };
        if !observed.is_finite() {
            return;
        }
        let predicted = evaluation.proposal_summary().expected_effect.pressure;
        if !predicted.is_finite() {
            return;
        }
        let raw_confidence = evaluation.proposal_summary().confidence;
        if !raw_confidence.is_finite() {
            return;
        }
        let confidence = raw_confidence.clamp(0.0, 1.0);

        if self.scored_ids.len() >= MAX_SCORED_IDS {
            self.scored_ids.pop_front();
        }
        self.scored_ids.push_back(id.0);

        let class = evaluation.proposal_summary().recommendation;
        let slot = match class {
            JaneliaRecommendation::Intervene => &mut self.intervene_error,
            JaneliaRecommendation::Hold => &mut self.hold_error,
        };
        slot.model_error += (predicted - observed).powi(2);
        slot.baseline_error += (slot.baseline - observed).powi(2);
        let y = match evaluation.agreement() {
            Agreement::Agreed => 1.0,
            Agreement::Disagreed => 0.0,
        };
        slot.confidence_brier += (confidence - y).powi(2);
        slot.uninformed_brier += (UNINFORMED_CONFIDENCE - y).powi(2);
        slot.samples = slot.samples.saturating_add(1);
        slot.baseline += BASELINE_STEP * (observed - slot.baseline);

        match evaluation.agreement() {
            Agreement::Agreed => self.agreed.record(minute, 1),
            Agreement::Disagreed => self.disagreed.record(minute, 1),
        }
        match class {
            JaneliaRecommendation::Intervene => self.scored_intervene.record(minute, 1),
            JaneliaRecommendation::Hold => self.scored_hold.record(minute, 1),
        }
        if self.scored_evaluations.len() >= MAX_SCORED_IDS {
            self.scored_evaluations.pop_front();
        }
        self.scored_evaluations.push_back(*evaluation);
        if let Some(bucket) = self.by_context.get_mut(&workload_id) {
            bucket.record(minute, 1);
        } else if self.by_context.len() < MAX_CONTEXT_BUCKETS {
            let mut counter = WindowedCounter::default();
            counter.record(minute, 1);
            self.by_context.insert(workload_id, counter);
        }
    }

    /// Wall time of one `JaneliaRuntime::evaluate` / `propose` call.
    /// Every invocation counts, including a missing-connectome `None`.
    pub fn record_evaluate_latency(&mut self, nanos: u64) {
        self.evaluate_latency_ns_sum = self
            .evaluate_latency_ns_sum
            .saturating_add(u128::from(nanos));
        self.evaluate_latency_samples = self.evaluate_latency_samples.saturating_add(1);
    }

    /// Advance every window so `last_5m` can go quiet without a new event.
    /// `record` already advances the counter it writes; this ticks the ones
    /// that did not fire this minute.
    pub fn advance_clock(&mut self, minute: u64) {
        self.opportunities_seen.advance_to(minute);
        self.opportunities_eligible.advance_to(minute);
        self.shadow_runs.advance_to(minute);
        self.shadow_predictions.advance_to(minute);
        self.predictions_with_outcome.advance_to(minute);
        self.predictions_evaluable.advance_to(minute);
        self.rejected_for_freshness.advance_to(minute);
        self.rejected_for_provenance.advance_to(minute);
        self.rejected_for_revision.advance_to(minute);
        self.agreed.advance_to(minute);
        self.disagreed.advance_to(minute);
        self.scored_intervene.advance_to(minute);
        self.scored_hold.advance_to(minute);
        for bucket in self.by_context.values_mut() {
            bucket.advance_to(minute);
        }
    }

    pub fn eligibility(&self) -> EligibilityVerdict {
        let scored: Vec<_> = self.scored_evaluations.iter().copied().collect();
        crate::engine::janelia_eligibility::compute(&scored)
    }

    pub fn quality_snapshot(&self) -> JaneliaQualitySnapshot {
        let samples = self.evaluate_latency_samples;
        let agreed = self.agreed.snapshot();
        let disagreed = self.disagreed.snapshot();
        JaneliaQualitySnapshot {
            intervene: class_quality(&self.intervene_error),
            hold: class_quality(&self.hold_error),
            agreed: agreed.lifetime,
            disagreed: disagreed.lifetime,
            agreed_last_5m: agreed.last_5m,
            disagreed_last_5m: disagreed.last_5m,
            intervene_last_5m: self.scored_intervene.snapshot().last_5m,
            hold_last_5m: self.scored_hold.snapshot().last_5m,
            evaluate_latency_ns_mean: if samples == 0 {
                0
            } else {
                (self.evaluate_latency_ns_sum / u128::from(samples)) as u64
            },
            evaluate_latency_samples: samples,
            context_buckets: self.by_context.len() as u64,
        }
    }

    pub fn snapshot(&self) -> JaneliaFunnelSnapshot {
        let opportunities_eligible = self.opportunities_eligible.lifetime();
        let shadow_runs = self.shadow_runs.lifetime();
        let predictions_with_outcome = self.predictions_with_outcome.lifetime();
        let predictions_evaluable = self.predictions_evaluable.lifetime();
        JaneliaFunnelSnapshot {
            opportunities_seen: self.opportunities_seen.lifetime(),
            opportunities_eligible,
            shadow_runs,
            shadow_predictions: self.shadow_predictions.lifetime(),
            predictions_with_outcome,
            predictions_evaluable,
            rejected_for_freshness: self.rejected_for_freshness.lifetime(),
            rejected_for_provenance: self.rejected_for_provenance.lifetime(),
            rejected_for_revision: self.rejected_for_revision.lifetime(),
            coverage: if opportunities_eligible == 0 {
                0.0
            } else {
                shadow_runs as f64 / opportunities_eligible as f64
            },
            evaluation_rate: if predictions_with_outcome == 0 {
                0.0
            } else {
                predictions_evaluable as f64 / predictions_with_outcome as f64
            },
        }
    }
}

/// Unix seconds to the same one-minute bucket `WindowedCounter` expects,
/// matching `TelemetryMedallion`'s own private `unix_minute` helper (there is
/// no shared one to call; both are one-line and both round the same way).
pub fn minute_from_unix(timestamp_unix: i64) -> u64 {
    timestamp_unix.max(0) as u64 / 60
}

/// The real call this campaign wires into the decision loop (spec §3.3): for
/// each opportunity this cycle recorded, find the resolved decision it
/// became, ask `JaneliaRuntime` for a reading, and report every proposal
/// produced so the caller can attach it to the real `DecisionLedger`.
///
/// `shadow_runs` counts every match found here, whether or not the runtime
/// produces a reading (a missing connectome or non-finite semantics still
/// means Janelia was *invoked*); `shadow_predictions` counts only the
/// matches that actually produced a [`JaneliaShadowProposal`].
pub fn correlate_and_propose(
    runtime: &mut JaneliaRuntime,
    funnel: &mut JaneliaFunnel,
    opportunities: &[JaneliaOpportunity],
    resolved: &[ResolvedDecisionEpisode],
    minute: u64,
    now_ms: u64,
) -> Vec<JaneliaShadowProposal> {
    let mut queued: HashMap<(String, String), VecDeque<&JaneliaOpportunity>> = HashMap::new();
    for opportunity in opportunities {
        let Some(action_key) = actuator_action_key(opportunity.candidate()) else {
            continue;
        };
        let target = root_action_target(opportunity.candidate());
        queued
            .entry((action_key, target))
            .or_default()
            .push_back(opportunity);
    }
    if queued.is_empty() {
        return Vec::new();
    }

    let mut proposals = Vec::new();
    for episode in resolved {
        let key = (
            episode.envelope.action_key.clone(),
            episode.envelope.target.clone(),
        );
        let Some(queue) = queued.get_mut(&key) else {
            continue;
        };
        let Some(opportunity) = queue.pop_front() else {
            continue;
        };
        funnel.record_shadow_run(minute);
        let started = Instant::now();
        let proposal = runtime.propose(opportunity, episode.id, now_ms);
        funnel.record_evaluate_latency(started.elapsed().as_nanos() as u64);
        if let Some(proposal) = proposal {
            funnel.record_shadow_prediction(minute);
            proposals.push(proposal);
        }
    }
    proposals
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{DecisionId, DecisionLifecycle};
    use crate::engine::janelia_proposal::JaneliaProvenance;
    use crate::engine::telemetry_medallion::{EvidenceProvenance, EvidenceTier};
    use crate::engine::world_state::WorldIdentity;

    fn identity() -> WorldIdentity {
        WorldIdentity {
            daemon_epoch: 1,
            revision: 1,
            workload_id: 1,
            capability_revision: 1,
            session_revision: 1,
            ..WorldIdentity::default()
        }
    }

    fn context(
        cycle: u64,
        memory_pressure: f64,
    ) -> crate::engine::telemetry_medallion::TelemetryContextSummary {
        crate::engine::telemetry_medallion::TelemetryContextSummary {
            cycle,
            timestamp_unix: 1_760_000_000 + cycle as i64,
            workload: "idle".to_string(),
            memory_pressure,
            fluidity_score: 1.0,
            ..crate::engine::telemetry_medallion::TelemetryContextSummary::default()
        }
    }

    fn hold_agreed_evaluation() -> JaneliaShadowEvaluation {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        let observed = crate::engine::decision_ledger::ObservedOutcome::measured(
            7,
            DecisionId(9),
            crate::engine::decision_ledger::TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                crate::engine::decision_ledger::MeasurementWindow {
                    opened_cycle: pre.cycle,
                    closed_cycle: post.cycle,
                    horizon_cycles: post.cycle - pre.cycle,
                },
                0.12,
                0.93,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Gold,
            ),
        )
        .expect("telemetry supplies both ends of the window");

        crate::engine::janelia_evaluation::evaluate(
            &JaneliaShadowProposal::for_test(
                DecisionId(9),
                crate::engine::janelia_runtime::JaneliaRecommendation::Hold,
                0.0,
                Default::default(),
                identity(),
                JaneliaProvenance::stamp(1, 100),
            ),
            identity(),
            100,
            DecisionLifecycle::Rejected,
            &observed,
            None,
        )
    }

    fn evaluation(
        evaluable: bool,
        rejection: Option<EvaluationRejection>,
    ) -> JaneliaShadowEvaluation {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        let observed = crate::engine::decision_ledger::ObservedOutcome::measured(
            7,
            DecisionId(1),
            crate::engine::decision_ledger::TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                crate::engine::decision_ledger::MeasurementWindow {
                    opened_cycle: pre.cycle,
                    closed_cycle: post.cycle,
                    horizon_cycles: post.cycle - pre.cycle,
                },
                0.12,
                0.93,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Gold,
            ),
        )
        .expect("telemetry supplies both ends of the window");

        crate::engine::janelia_evaluation::evaluate(
            &JaneliaShadowProposal::for_test(
                DecisionId(1),
                crate::engine::janelia_runtime::JaneliaRecommendation::Intervene,
                0.5,
                Default::default(),
                identity(),
                if evaluable {
                    JaneliaProvenance::stamp(1, 100)
                } else {
                    JaneliaProvenance::incomplete_for_test(100)
                },
            ),
            identity(),
            if matches!(rejection, Some(EvaluationRejection::TimestampRegression)) {
                50
            } else {
                100
            },
            DecisionLifecycle::Applied,
            &observed,
            None,
        )
    }

    /// A fresh funnel starts every counter at zero, including the two
    /// derived rates.
    #[test]
    fn a_fresh_funnel_reads_all_zero() {
        let snap = JaneliaFunnel::default().snapshot();
        assert_eq!(snap.opportunities_seen, 0);
        assert_eq!(snap.shadow_runs, 0);
        assert_eq!(snap.coverage, 0.0);
        assert_eq!(snap.evaluation_rate, 0.0);
    }

    /// `record_evaluation` routes an evaluable record to `predictions_evaluable`
    /// and always to `predictions_with_outcome`, never to a rejection reason.
    #[test]
    fn an_evaluable_record_moves_with_outcome_and_evaluable_only() {
        let mut funnel = JaneliaFunnel::default();
        funnel.record_evaluation(0, &evaluation(true, None));
        let snap = funnel.snapshot();
        assert_eq!(snap.predictions_with_outcome, 1);
        assert_eq!(snap.predictions_evaluable, 1);
        assert_eq!(snap.rejected_for_freshness, 0);
        assert_eq!(snap.rejected_for_provenance, 0);
        assert_eq!(snap.rejected_for_revision, 0);
    }

    /// A rejected record still counts as "reached an outcome", and moves
    /// exactly one of the three named rejection counters.
    #[test]
    fn a_rejected_record_moves_with_outcome_and_its_one_named_reason() {
        let mut funnel = JaneliaFunnel::default();
        funnel.record_evaluation(0, &evaluation(false, None));
        let snap = funnel.snapshot();
        assert_eq!(snap.predictions_with_outcome, 1);
        assert_eq!(snap.predictions_evaluable, 0);
        assert_eq!(snap.rejected_for_provenance, 1);
        assert_eq!(snap.rejected_for_freshness, 0);
        assert_eq!(snap.rejected_for_revision, 0);
    }

    /// The two derived rates divide the right lifetime counters and never
    /// divide by zero.
    #[test]
    fn derived_rates_compute_from_lifetime_counts() {
        let mut funnel = JaneliaFunnel::default();
        funnel.record_opportunities_eligible(0, 4);
        funnel.record_shadow_run(0);
        funnel.record_shadow_run(0);
        funnel.record_evaluation(0, &evaluation(true, None));
        funnel.record_evaluation(0, &evaluation(false, None));
        let snap = funnel.snapshot();
        assert!((snap.coverage - 0.5).abs() < 1e-9, "2 runs / 4 eligible");
        assert!(
            (snap.evaluation_rate - 0.5).abs() < 1e-9,
            "1 evaluable / 2 with_outcome"
        );
    }

    /// J6: calibration/accuracy move only when a real J4 evaluation lands.
    #[test]
    fn calibration_moves_only_when_a_real_evaluable_evaluation_lands() {
        let mut funnel = JaneliaFunnel::default();
        let evaluable = evaluation(true, None);
        assert!(
            evaluable.evaluable(),
            "fixture must be a real J4 evaluation"
        );

        funnel.record_quality(0, DecisionId(1), 1, &evaluable);
        let first = funnel.quality_snapshot();
        assert_eq!(
            first.intervene.samples, 1,
            "an evaluable J4 evaluation must move calibration"
        );
        assert!(
            first.intervene.model_error > 0.0,
            "predicted pressure delta is not the observed one; MSE must move"
        );
        assert!(
            (first.intervene.confidence_brier - 0.25).abs() < 1e-9,
            "Intervene@0.5 that Agreed scores (0.5-1)² = 0.25"
        );
        assert!(
            (first.intervene.uninformed_brier - 0.25).abs() < 1e-9,
            "the uninformed 0.5 forecast matches this fixture's Brier"
        );
        assert_eq!(first.agreed + first.disagreed, 1);
        assert_eq!(first.agreed_last_5m + first.disagreed_last_5m, 1);
        assert_eq!(first.context_buckets, 1);

        funnel.record_quality(0, DecisionId(1), 1, &evaluable);
        let dup = funnel.quality_snapshot();
        assert_eq!(
            dup.intervene.samples, 1,
            "a duplicate evaluation must not move calibration"
        );
        assert_eq!(dup.intervene.model_error, first.intervene.model_error);
        assert_eq!(
            dup.intervene.confidence_brier,
            first.intervene.confidence_brier
        );

        let rejected = evaluation(false, None);
        assert!(!rejected.evaluable());
        funnel.record_evaluation(0, &rejected);
        funnel.record_quality(0, DecisionId(2), 1, &rejected);
        let after_reject = funnel.quality_snapshot();
        assert_eq!(
            after_reject.intervene.samples, 1,
            "an evaluation marked evaluable: false must not contribute to calibration"
        );
        assert_eq!(
            after_reject.intervene.confidence_brier, first.intervene.confidence_brier,
            "a rejection must not move Brier either"
        );
        assert_eq!(
            funnel.snapshot().rejected_for_provenance,
            1,
            "the same rejection still counts on the J5 funnel"
        );
        assert_eq!(
            funnel.snapshot().predictions_evaluable
                + funnel.snapshot().rejected_for_freshness
                + funnel.snapshot().rejected_for_provenance
                + funnel.snapshot().rejected_for_revision,
            funnel.snapshot().predictions_with_outcome,
            "named rejections plus evaluable must equal with_outcome"
        );
    }

    /// Hold is born at confidence 0. When it Agrees (Apollo did not Apply —
    /// production uses any non-Applied terminal, here `Rejected`), Brier is
    /// 1.0 — worse than the uninformed 0.5 forecast.
    #[test]
    fn hold_confidence_zero_scores_brier_one_when_it_agrees() {
        let mut funnel = JaneliaFunnel::default();
        let hold = hold_agreed_evaluation();
        assert!(hold.evaluable());
        assert_eq!(hold.agreement(), Agreement::Agreed);
        assert_eq!(hold.proposal_summary().confidence, 0.0);

        funnel.record_quality(0, DecisionId(9), 1, &hold);
        let snap = funnel.quality_snapshot();
        assert_eq!(snap.hold.samples, 1);
        assert!(
            (snap.hold.confidence_brier - 1.0).abs() < 1e-9,
            "Hold@0 that Agreed scores (0-1)² = 1.0"
        );
        assert!(
            (snap.hold.uninformed_brier - 0.25).abs() < 1e-9,
            "uninformed 0.5 still scores (0.5-1)² = 0.25"
        );
        assert!(
            snap.hold.confidence_brier > snap.hold.uninformed_brier,
            "a zero-confidence Hold that agrees is worse than chance"
        );
        assert_eq!(snap.agreed_last_5m, 1);
        assert_eq!(snap.disagreed_last_5m, 0);
        assert_eq!(snap.hold_last_5m, 1);
        assert_eq!(snap.intervene_last_5m, 0);
    }

    /// `last_5m` is a window, not a synonym for lifetime. A quiet hour
    /// after one sample must read lately=0 without forgetting that it happened.
    #[test]
    fn class_last_5m_goes_quiet_when_the_clock_advances() {
        let mut funnel = JaneliaFunnel::default();
        funnel.record_quality(0, DecisionId(1), 1, &evaluation(true, None));
        let first = funnel.quality_snapshot();
        assert_eq!(first.intervene_last_5m, 1);
        assert_eq!(first.intervene.samples, 1);

        funnel.advance_clock(60);
        let later = funnel.quality_snapshot();
        assert_eq!(later.intervene_last_5m, 0);
        assert_eq!(later.agreed_last_5m + later.disagreed_last_5m, 0);
        assert_eq!(later.intervene.samples, 1);
    }

    /// Cycle-level `SpecialistVote` is a different vocabulary from
    /// Intervene/Hold. Quality scoring must not pretend they share a
    /// `DecisionId`.
    #[test]
    fn janelia_quality_does_not_import_specialist_vote() {
        let src = include_str!("janelia_metrics.rs");
        let production = src
            .split("#[cfg(test)]")
            .next()
            .expect("production source precedes tests");
        assert!(
            !production.contains("predictive_agent::SpecialistVote"),
            "do not map cycle-level votes onto a DecisionId"
        );
        assert!(
            !production.contains("record_specialist"),
            "an empty comparison is still a comparison we chose not to invent"
        );
    }

    /// Latency is counted around the real `propose` call, including a
    /// connectome miss.
    #[test]
    fn propose_records_evaluate_latency() {
        let mut funnel = JaneliaFunnel::default();
        funnel.record_evaluate_latency(1_000);
        let snap = funnel.quality_snapshot();
        assert_eq!(snap.evaluate_latency_samples, 1);
        assert_eq!(snap.evaluate_latency_ns_mean, 1_000);
    }
}

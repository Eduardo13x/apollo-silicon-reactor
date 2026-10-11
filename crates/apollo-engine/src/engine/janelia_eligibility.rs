//! J7 — eligibility is computed, never granted.
//!
//! A verdict here is a status a human (or a later C5+ commit) can read. It
//! creates nothing: no `ExperimentIntent`, no MicroCanary arm, no actuation.
//! Time, run count, sample count, and the circuit's own `confidence` are
//! each insufficient on their own — the three gates below all have to move.

use serde::{Deserialize, Serialize};

use crate::engine::janelia_evaluation::{Agreement, JaneliaShadowEvaluation, ObservedSummary};

/// Same step `JaneliaFunnel::record_quality` and `AssociativeSurvival` use
/// to walk a running-mean baseline toward the last observation. Applied
/// *after* the sample is scored.
const BASELINE_STEP: f64 = 0.1;
/// Kalman / NARS already refuse to treat fewer than 50 samples as a
/// measurement. A handful that happens to beat the baseline is not a
/// recommendation.
pub const MIN_EVALUABLE_SAMPLES: u64 = 50;
/// Floor on `disagreed / (agreed + disagreed)`. A Janelia that only ever
/// agrees with Apollo cannot become eligible by volume alone; one token
/// disagreement in a sea of agrees is not a rate.
pub const MIN_DISAGREE_RATE: f64 = 0.05;

/// Why a slice of evaluations is not yet a recommendation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EligibilityBlocker {
    InsufficientSamples,
    NoCalibrationDelta,
    NoDisagreement,
}

impl EligibilityBlocker {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InsufficientSamples => "insufficient-samples",
            Self::NoCalibrationDelta => "no-calibration-delta",
            Self::NoDisagreement => "no-disagreement",
        }
    }
}

/// Computed status. `EligibleForCanary` is a label, not a grant — nothing
/// in this module calls `micro_canary` or `declare()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EligibilityVerdict {
    NotYet { blocker: EligibilityBlocker },
    EligibleForCanary,
}

impl EligibilityVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotYet { .. } => "not-yet",
            Self::EligibleForCanary => "eligible-for-canary",
        }
    }

    pub fn blocker_str(self) -> &'static str {
        match self {
            Self::NotYet { blocker } => blocker.as_str(),
            Self::EligibleForCanary => "",
        }
    }
}

/// Score a slice of real J4 evaluations. Non-evaluable records and
/// non-finite pressure are skipped, not guessed. `confidence` is never
/// consulted.
pub fn compute(evaluations: &[JaneliaShadowEvaluation]) -> EligibilityVerdict {
    let mut model_error = 0.0;
    let mut baseline_error = 0.0;
    let mut baseline = 0.0;
    let mut samples = 0u64;
    let mut agreed = 0u64;
    let mut disagreed = 0u64;

    for evaluation in evaluations {
        if !evaluation.evaluable() {
            continue;
        }
        let observed = match evaluation.observed_summary() {
            ObservedSummary::Raw { effect, .. } | ObservedSummary::Attributed { effect, .. } => {
                effect.pressure
            }
        };
        let predicted = evaluation.proposal_summary().expected_effect.pressure;
        if !observed.is_finite() || !predicted.is_finite() {
            continue;
        }
        model_error += (predicted - observed).powi(2);
        baseline_error += (baseline - observed).powi(2);
        baseline += BASELINE_STEP * (observed - baseline);
        samples = samples.saturating_add(1);
        match evaluation.agreement() {
            Agreement::Agreed => agreed = agreed.saturating_add(1),
            Agreement::Disagreed => disagreed = disagreed.saturating_add(1),
        }
    }

    if samples < MIN_EVALUABLE_SAMPLES {
        return EligibilityVerdict::NotYet {
            blocker: EligibilityBlocker::InsufficientSamples,
        };
    }
    if model_error
        .partial_cmp(&baseline_error)
        .is_none_or(|ord| ord != std::cmp::Ordering::Less)
    {
        return EligibilityVerdict::NotYet {
            blocker: EligibilityBlocker::NoCalibrationDelta,
        };
    }
    let decided = agreed.saturating_add(disagreed);
    let rate = if decided == 0 {
        0.0
    } else {
        disagreed as f64 / decided as f64
    };
    if rate < MIN_DISAGREE_RATE {
        return EligibilityVerdict::NotYet {
            blocker: EligibilityBlocker::NoDisagreement,
        };
    }
    EligibilityVerdict::EligibleForCanary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{DecisionId, DecisionLifecycle};
    use crate::engine::janelia_proposal::{JaneliaProvenance, JaneliaShadowProposal};
    use crate::engine::janelia_runtime::JaneliaRecommendation;
    use crate::engine::telemetry_medallion::{EvidenceProvenance, EvidenceTier, WorldStateDelta};
    use crate::engine::world_state::WorldIdentity;

    fn observed_pressure() -> f64 {
        match probe_observed().observed_summary() {
            ObservedSummary::Raw { effect, .. } | ObservedSummary::Attributed { effect, .. } => {
                effect.pressure
            }
        }
    }

    fn probe_observed() -> JaneliaShadowEvaluation {
        evaluation(
            999,
            JaneliaRecommendation::Intervene,
            0.5,
            0.0,
            DecisionLifecycle::Applied,
        )
    }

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

    fn evaluation(
        id: u64,
        recommendation: JaneliaRecommendation,
        confidence: f64,
        predicted_pressure: f64,
        lifecycle: DecisionLifecycle,
    ) -> JaneliaShadowEvaluation {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        let observed = crate::engine::decision_ledger::ObservedOutcome::measured(
            7,
            DecisionId(id),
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
                DecisionId(id),
                recommendation,
                confidence,
                WorldStateDelta {
                    pressure: predicted_pressure,
                    ..WorldStateDelta::default()
                },
                identity(),
                JaneliaProvenance::stamp(1, 100),
            ),
            identity(),
            100,
            lifecycle,
            &observed,
            None,
        )
    }

    fn calibrated(id: u64, lifecycle: DecisionLifecycle) -> JaneliaShadowEvaluation {
        evaluation(
            id,
            JaneliaRecommendation::Intervene,
            0.99,
            observed_pressure(),
            lifecycle,
        )
    }

    fn sequence(n: u64, disagree: u64, predicted: f64) -> Vec<JaneliaShadowEvaluation> {
        (1..=n)
            .map(|id| {
                let lifecycle = if id <= disagree {
                    DecisionLifecycle::Rejected
                } else {
                    DecisionLifecycle::Applied
                };
                evaluation(
                    id,
                    JaneliaRecommendation::Intervene,
                    0.99,
                    predicted,
                    lifecycle,
                )
            })
            .collect()
    }

    #[test]
    fn a_qualifying_sequence_reaches_eligible_for_canary() {
        let evals = sequence(MIN_EVALUABLE_SAMPLES, 5, observed_pressure());
        assert!(evals.iter().all(|e| e.evaluable()));
        assert_eq!(compute(&evals), EligibilityVerdict::EligibleForCanary);
    }

    #[test]
    fn the_same_accuracy_delta_with_a_handful_of_samples_is_not_yet() {
        let evals = sequence(8, 4, observed_pressure());
        assert_eq!(
            compute(&evals),
            EligibilityVerdict::NotYet {
                blocker: EligibilityBlocker::InsufficientSamples,
            }
        );
    }

    #[test]
    fn the_same_sample_size_with_no_calibration_delta_is_not_yet() {
        let evals = sequence(MIN_EVALUABLE_SAMPLES, 5, 0.0);
        assert_eq!(
            compute(&evals),
            EligibilityVerdict::NotYet {
                blocker: EligibilityBlocker::NoCalibrationDelta,
            }
        );
    }

    #[test]
    fn perfect_agreement_with_apollo_is_not_yet() {
        let evals = sequence(MIN_EVALUABLE_SAMPLES, 0, observed_pressure());
        assert!(
            evals.iter().all(|e| e.agreement() == Agreement::Agreed),
            "fixture must agree throughout"
        );
        assert_eq!(
            compute(&evals),
            EligibilityVerdict::NotYet {
                blocker: EligibilityBlocker::NoDisagreement,
            }
        );
    }

    #[test]
    fn self_declared_confidence_cannot_qualify_on_its_own() {
        let evals: Vec<_> = (1..=MIN_EVALUABLE_SAMPLES)
            .map(|id| calibrated(id, DecisionLifecycle::Applied))
            .collect();
        assert!(evals
            .iter()
            .all(|e| (e.proposal_summary().confidence - 0.99).abs() < 1e-9));
        assert_eq!(
            compute(&evals),
            EligibilityVerdict::NotYet {
                blocker: EligibilityBlocker::NoDisagreement,
            },
            "confidence is not a gate"
        );
    }

    #[test]
    fn the_module_does_not_call_the_canary_or_declare_an_intent() {
        let src = include_str!("janelia_eligibility.rs");
        let production = src
            .split("#[cfg(test)]")
            .next()
            .expect("production source precedes tests");
        assert!(
            !production.contains("use crate::engine::micro_canary"),
            "eligibility must not import the canary"
        );
        assert!(
            !production.contains("micro_canary::"),
            "eligibility must not call the canary"
        );
        assert!(
            !production.contains("ExperimentIntent::"),
            "eligibility must not construct an intent"
        );
        assert!(
            !production.contains(".declare("),
            "eligibility must not declare an experiment"
        );
    }
}

//! Independent mathematical verifier for DecisionLedger credit assignment.
//!
//! The verifier deliberately does not call `credit_assignment::attribute` or
//! any of its private helpers. It retains the compact cohort facts required to
//! reproduce overlap/competition, hashes that snapshot, then recomputes every
//! derived attribution field from the original ObservedOutcome.
use serde::{Deserialize, Serialize};

use super::canonical_binary;
use super::causal_graph::ExternalEventKind;
use super::credit_assignment::{AttributedOutcome, AttributionConfidence};
use super::decision_ledger::{MeasurementWindow, ObservedOutcome};
use super::proof_chain::sha256;
use super::telemetry_medallion::EvidenceProvenance;

const THERMAL_CONFOUNDER_THRESHOLD: f64 = 0.34;
const EXTERNAL_BLAME_PENALTY: f64 = 0.30000001192092896;
pub const MAX_COHORT_MEMBERS: usize = 384;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CohortMember {
    pub action_id: u64,
    pub provenance: EvidenceProvenance,
    pub window: MeasurementWindow,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetainedAttributionCohort {
    pub members: Vec<CohortMember>,
    pub digest: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributionViolation {
    CohortLimit,
    CohortHashMismatch,
    InvalidCohortMember,
    MissingSubject,
    InvalidSubject,
    CompetingActionsMismatch,
    ConfoundersMismatch,
    ContextMismatch,
    EffectMismatch,
    ConfidenceMismatch,
}

impl std::fmt::Display for AttributionViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "independent attribution violation: {self:?}")
    }
}
impl std::error::Error for AttributionViolation {}

fn canonical_members(members: &mut Vec<CohortMember>) {
    members.sort_by_key(|m| {
        (
            m.action_id,
            m.window.opened_cycle,
            m.window.closed_cycle,
            m.window.horizon_cycles,
            provenance_code(m.provenance),
        )
    });
    members.dedup();
}

fn provenance_code(provenance: EvidenceProvenance) -> u8 {
    match provenance {
        EvidenceProvenance::ObservedLocal => 1,
        EvidenceProvenance::SyntheticCounter => 2,
        EvidenceProvenance::GpuImagined => 3,
        EvidenceProvenance::ModelCounterfactual => 4,
        EvidenceProvenance::Advisory => 5,
        EvidenceProvenance::LegacyUnknown => 6,
    }
}

#[derive(Serialize)]
struct CohortFrame<'a> {
    domain: &'static str,
    members: &'a [CohortMember],
}

fn cohort_digest(members: &[CohortMember]) -> [u8; 32] {
    let frame = CohortFrame {
        domain: "apollo-retained-attribution-cohort-v2",
        members,
    };
    let bytes = canonical_binary::encode(&frame).unwrap_or_default();
    sha256(&bytes)
}

/// Freeze only the facts attribution uses from each member. The caller stores
/// this beside the resulting credit; later eviction cannot change the cohort.
pub fn retain_cohort(
    cohort: &[ObservedOutcome],
) -> Result<RetainedAttributionCohort, AttributionViolation> {
    if cohort.len() > MAX_COHORT_MEMBERS {
        return Err(AttributionViolation::CohortLimit);
    }
    let mut members: Vec<_> = cohort
        .iter()
        .map(|outcome| CohortMember {
            action_id: outcome.action_id(),
            provenance: outcome.provenance(),
            window: outcome.measurement_window(),
        })
        .collect();
    canonical_members(&mut members);
    let digest = cohort_digest(&members);
    Ok(RetainedAttributionCohort { members, digest })
}

fn overlaps(a: MeasurementWindow, b: MeasurementWindow) -> bool {
    a.opened_cycle < b.closed_cycle && b.opened_cycle < a.closed_cycle
}

/// Independently reproduce and compare all attribution outputs. This does not
/// invoke the producer and treats the observed telemetry as the sole subject.
pub fn verify(
    observed: &ObservedOutcome,
    retained: &RetainedAttributionCohort,
    attributed: &AttributedOutcome,
) -> Result<(), AttributionViolation> {
    if observed.validate().is_err() {
        return Err(AttributionViolation::InvalidSubject);
    }
    if retained.members.len() > MAX_COHORT_MEMBERS {
        return Err(AttributionViolation::CohortLimit);
    }
    if retained.members.iter().any(|member| {
        member.action_id == 0
            || member.window.opened_cycle >= member.window.closed_cycle
            || member.window.horizon_cycles == 0
    }) {
        return Err(AttributionViolation::InvalidCohortMember);
    }
    if cohort_digest(&retained.members) != retained.digest {
        return Err(AttributionViolation::CohortHashMismatch);
    }
    let mut canonical = retained.members.clone();
    canonical_members(&mut canonical);
    if canonical != retained.members {
        return Err(AttributionViolation::CohortHashMismatch);
    }
    let subject = CohortMember {
        action_id: observed.action_id(),
        provenance: observed.provenance(),
        window: observed.measurement_window(),
    };
    if !retained.members.contains(&subject) {
        return Err(AttributionViolation::MissingSubject);
    }

    let mut competitors: Vec<u64> = retained
        .members
        .iter()
        .filter(|member| {
            member.action_id != observed.action_id()
                && member.provenance == EvidenceProvenance::ObservedLocal
                && overlaps(observed.measurement_window(), member.window)
        })
        .map(|member| member.action_id)
        .collect();
    competitors.sort_unstable();
    competitors.dedup();
    if attributed.action_id() != observed.action_id()
        || attributed.competing_actions() != competitors.as_slice()
    {
        return Err(AttributionViolation::CompetingActionsMismatch);
    }

    let external = observed.external_context();
    let mut expected_confounders = Vec::new();
    if external.thermal_shift.is_finite()
        && external.thermal_shift.abs() > THERMAL_CONFOUNDER_THRESHOLD
    {
        expected_confounders.push(ExternalEventKind::ThermalThrottle);
    }
    if attributed.confounders() != expected_confounders.as_slice() {
        return Err(AttributionViolation::ConfoundersMismatch);
    }
    let context = attributed.context();
    if context.external != external
        || context.provenance != observed.provenance()
        || context.tier != observed.tier()
    {
        return Err(AttributionViolation::ContextMismatch);
    }
    if attributed.effect() != observed.observed_metrics().state_delta {
        return Err(AttributionViolation::EffectMismatch);
    }

    let expected_confidence = if observed.provenance() != EvidenceProvenance::ObservedLocal
        || external.workload_changed
    {
        AttributionConfidence::Unknown
    } else {
        let mut confidence = observed.observed_metrics().quality;
        if !expected_confounders.is_empty() {
            confidence *= 1.0 - EXTERNAL_BLAME_PENALTY;
        }
        if observed.intervention_overlap() || !competitors.is_empty() {
            confidence *= 1.0 - EXTERNAL_BLAME_PENALTY;
        }
        AttributionConfidence::Known(confidence)
    };
    match (attributed.attribution_confidence(), expected_confidence) {
        (AttributionConfidence::Unknown, AttributionConfidence::Unknown) => Ok(()),
        (AttributionConfidence::Known(actual), AttributionConfidence::Known(expected))
            if actual.is_finite() && actual.to_bits() == expected.to_bits() =>
        {
            Ok(())
        }
        _ => Err(AttributionViolation::ConfidenceMismatch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::credit_assignment::attribute;
    use crate::engine::decision_ledger::{DecisionId, ObservedOutcome, TelemetryOutcomeSample};
    use crate::engine::telemetry_medallion::{EvidenceTier, TelemetryContextSummary};

    fn outcome(action: u64, decision: u64, open: u64, close: u64) -> ObservedOutcome {
        let pre = TelemetryContextSummary {
            cycle: open,
            timestamp_unix: 100 + open as i64,
            workload: "idle".into(),
            memory_pressure: 0.7,
            ..Default::default()
        };
        let post = TelemetryContextSummary {
            cycle: close,
            timestamp_unix: 100 + close as i64,
            workload: "idle".into(),
            memory_pressure: 0.4,
            ..Default::default()
        };
        ObservedOutcome::measured(
            action,
            DecisionId(decision),
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: open,
                    closed_cycle: close,
                    horizon_cycles: close - open,
                },
                0.2,
                0.9,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Gold,
            ),
        )
        .unwrap()
    }

    #[test]
    fn independently_reproduces_credit_and_detects_false_hash_and_competitor_claims() {
        let subject = outcome(7, 1, 10, 14);
        let rival = outcome(8, 2, 12, 16);
        let cohort = vec![subject.clone(), rival];
        let retained = retain_cohort(&cohort).unwrap();
        let credit = attribute(&subject, &cohort);
        assert_eq!(verify(&subject, &retained, &credit), Ok(()));

        let mut false_hash = retained.clone();
        false_hash.digest[0] ^= 1;
        assert_eq!(
            verify(&subject, &false_hash, &credit),
            Err(AttributionViolation::CohortHashMismatch)
        );

        let solo = vec![subject.clone()];
        let false_credit = attribute(&subject, &solo);
        assert_eq!(
            verify(&subject, &retained, &false_credit),
            Err(AttributionViolation::CompetingActionsMismatch)
        );

        let mut forged_cohort = retained.clone();
        forged_cohort.members[1].action_id = 99;
        forged_cohort.digest = cohort_digest(&forged_cohort.members);
        assert_eq!(
            verify(&subject, &forged_cohort, &credit),
            Err(AttributionViolation::CompetingActionsMismatch)
        );

        let mut historical = retained.clone();
        historical.digest = {
            let mut bytes = b"apollo-retained-attribution-cohort-v1\0".to_vec();
            bytes.extend_from_slice(&(historical.members.len() as u64).to_le_bytes());
            for member in &historical.members {
                bytes.extend_from_slice(&member.action_id.to_le_bytes());
                bytes.push(provenance_code(member.provenance));
                bytes.extend_from_slice(&member.window.opened_cycle.to_le_bytes());
                bytes.extend_from_slice(&member.window.closed_cycle.to_le_bytes());
                bytes.extend_from_slice(&member.window.horizon_cycles.to_le_bytes());
            }
            sha256(&bytes)
        };
        assert_eq!(
            verify(&subject, &historical, &credit),
            Err(AttributionViolation::CohortHashMismatch)
        );
        let encoded = canonical_binary::encode(&CohortFrame {
            domain: "apollo-retained-attribution-cohort-v2",
            members: &retained.members,
        })
        .unwrap();
        assert!(encoded.starts_with(b"APCB\0\x01"));
        assert_eq!(sha256(&encoded), retained.digest);
    }

    #[test]
    fn detects_forged_confidence_and_effect_even_when_cohort_hash_is_valid() {
        let subject = outcome(7, 1, 10, 14);
        let retained = retain_cohort(std::slice::from_ref(&subject)).unwrap();
        let mut forged = attribute(&subject, std::slice::from_ref(&subject));
        // Exercise the serialized attack surface: private fields are intentionally
        // inaccessible to ordinary callers, but restored checkpoints are not trusted.
        let mut json = serde_json::to_value(&forged).unwrap();
        json["attribution-confidence"]["known"] = serde_json::json!(0.01);
        forged = serde_json::from_value(json).unwrap();
        assert_eq!(
            verify(&subject, &retained, &forged),
            Err(AttributionViolation::ConfidenceMismatch)
        );

        let mut forged_effect = attribute(&subject, std::slice::from_ref(&subject));
        let mut json = serde_json::to_value(&forged_effect).unwrap();
        json["effect"]["pressure"] = serde_json::json!(123.456);
        forged_effect = serde_json::from_value(json).unwrap();
        assert_eq!(
            verify(&subject, &retained, &forged_effect),
            Err(AttributionViolation::EffectMismatch)
        );
    }
}

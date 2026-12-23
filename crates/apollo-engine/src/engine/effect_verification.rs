//! Read-only coverage of the retained Ledger, not a new source of authority.
//! Ordered deduplication is O(N log N); family lookup has a fixed bound of 20.

use crate::engine::credit_assignment::AttributionConfidence;
use crate::engine::decision_ledger::{
    DecisionEnvelope, DecisionId, EmpiricalClosure, ExecutionDisposition, ExecutionReceipt,
    MeasurementWindow, ReceiptAttribution, ReversionReason,
};
use crate::engine::telemetry_medallion::{ActuatorFamily, EvidenceProvenance};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MAX_EXCERPTS_PER_CLASS: usize = 8;

/// One bounded, observation-backed decision excerpt. The action target and
/// foreground application name are intentionally absent from public metrics.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DecisionEffectExcerpt {
    pub decision_id: u64,
    pub action: String,
    pub source: String,
    pub classification: String,
    pub disposition: String,
    pub proposed_cycle: u64,
    pub receipt_cycle: u64,
    pub recorded_reason: String,
    pub recorded_alternatives: Vec<String>,
    pub prediction: Option<String>,
    pub window: Option<MeasurementWindow>,
    pub source_epoch_open: u64,
    pub source_epoch_close: u64,
    pub workload_open: String,
    pub workload_close: String,
    pub observed_utility: Option<f64>,
    pub measurement_quality: Option<f64>,
    pub attribution_confidence: Option<f64>,
    pub competing_actions: Option<usize>,
    pub reversion_reason: String,
}

fn safe_fragment(input: &str, limit: usize) -> String {
    input
        .chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect()
}

fn classify(
    envelope: &DecisionEnvelope,
    receipt: &ExecutionReceipt,
    cycle: u64,
    epoch: u64,
) -> &'static str {
    if !receipt
        .attribution
        .as_ref()
        .is_some_and(ReceiptAttribution::grants_local_authority)
    {
        return "nonlocal-receipt";
    }
    match receipt.disposition {
        ExecutionDisposition::Blocked => return "blocked",
        ExecutionDisposition::Failed => return "failed",
        ExecutionDisposition::NoOp => return "noop",
        ExecutionDisposition::Applied | ExecutionDisposition::Reverted => {}
    }
    let Some(outcome) = envelope.observed_outcome.as_ref() else {
        return if envelope.empirical_closure == EmpiricalClosure::Censored {
            "censored"
        } else {
            "pending"
        };
    };
    if envelope.empirical_closure != EmpiricalClosure::Measured {
        return "invalid-closure";
    }
    if outcome.decision_id() != envelope.id {
        return "invalid-decision-id";
    }
    if outcome.validate().is_err() {
        return "invalid-payload";
    }
    if outcome.provenance() != EvidenceProvenance::ObservedLocal {
        return "nonlocal-outcome";
    }
    let open_epoch = outcome.pre_state().source_daemon_epoch;
    let close_epoch = outcome.post_state().source_daemon_epoch;
    if open_epoch == 0 || close_epoch == 0 || epoch == 0 {
        return "excluded-unknown-epoch";
    }
    if open_epoch != close_epoch {
        return "excluded-mixed-epoch";
    }
    if close_epoch != epoch {
        return "excluded-prior-epoch";
    }
    let window = outcome.measurement_window();
    if window.opened_cycle < receipt.observed_cycle {
        // Async receipts may be published later than their action's issued
        // window. Without a stable issuer-time receipt, this is ambiguous,
        // not enough to certify a malformed observation.
        return "excluded-pre-receipt";
    }
    if window.closed_cycle > cycle {
        return "invalid-future-same-epoch";
    }
    let elapsed = window.closed_cycle.checked_sub(window.opened_cycle);
    if elapsed < Some(window.horizon_cycles) {
        // Only these two producers may resolve on an event before their
        // declared horizon. Preserve the observed signed delta separately;
        // it is never a complete A/B window. Other producers promise to wait
        // the full horizon and a short result is a contract violation.
        if envelope.action_key.starts_with("markov_prewarm:")
            || envelope.action_key.starts_with("interaction_qos:")
        {
            return "excluded-short-possible-event";
        }
        return "invalid-unexpected-short";
    }
    if elapsed > Some(window.horizon_cycles) {
        return "invalid-long-horizon";
    }
    // Retain the signed observation for audit, but do not count a workload
    // switch as a comparable completed effect. Otherwise idle after build
    // may appear as a successful APOLLO intervention.
    if outcome.external_context().workload_changed {
        return "excluded-workload-changed";
    }
    "measured"
}

fn excerpt(
    envelope: &DecisionEnvelope,
    receipt: &ExecutionReceipt,
    class: &str,
) -> DecisionEffectExcerpt {
    let observation = envelope.observed_outcome.as_ref();
    let attribution = envelope.attributed_outcome.as_ref().filter(|attributed| {
        class == "measured"
            && observation.is_some_and(|outcome| attributed.matches_observed(outcome))
    });
    let reversion_reason = if receipt.disposition == ExecutionDisposition::Reverted {
        match receipt.reversion_reason {
            ReversionReason::TtlExpired => "ttl-expired",
            ReversionReason::JustificationExpired => "justification-expired",
            ReversionReason::Unknown => "unknown",
        }
    } else {
        "not-recorded"
    };
    DecisionEffectExcerpt {
        decision_id: envelope.id.0,
        action: safe_fragment(&envelope.action_key, 64),
        source: receipt
            .attribution
            .as_ref()
            .and_then(|a| match a {
                ReceiptAttribution::Local { source } => Some(safe_fragment(source, 40)),
                ReceiptAttribution::Imported => None,
            })
            .unwrap_or_default(),
        classification: class.to_string(),
        disposition: match receipt.disposition {
            ExecutionDisposition::Applied => "applied",
            ExecutionDisposition::Reverted => "reverted",
            ExecutionDisposition::Blocked => "blocked",
            ExecutionDisposition::Failed => "failed",
            ExecutionDisposition::NoOp => "noop",
        }
        .into(),
        proposed_cycle: envelope.proposed_cycle,
        receipt_cycle: receipt.observed_cycle,
        recorded_reason: safe_fragment(
            if envelope.terminal_reason.is_empty() {
                &receipt.detail
            } else {
                &envelope.terminal_reason
            },
            96,
        ),
        recorded_alternatives: envelope
            .alternatives
            .iter()
            .take(3)
            .map(|alt| {
                let action = safe_fragment(&alt.action_key, 48);
                if alt.expected_utility.is_finite() && alt.uncertainty.is_finite() {
                    format!(
                        "{action} u{:+.3} uncertainty {:.3}",
                        alt.expected_utility, alt.uncertainty
                    )
                } else {
                    action
                }
            })
            .collect(),
        prediction: envelope
            .predictions
            .iter()
            .find(|p| p.expected_utility.is_finite() && p.uncertainty.is_finite())
            .map(|p| {
                format!(
                    "{} expected {:+.3} uncertainty {:.3} horizon {}",
                    safe_fragment(&p.source, 40),
                    p.expected_utility,
                    p.uncertainty,
                    p.horizon_cycles
                )
            }),
        window: observation.map(|o| o.measurement_window()),
        source_epoch_open: observation.map_or(0, |o| o.pre_state().source_daemon_epoch),
        source_epoch_close: observation.map_or(0, |o| o.post_state().source_daemon_epoch),
        workload_open: observation
            .map_or_else(String::new, |o| safe_fragment(&o.pre_state().workload, 32)),
        workload_close: observation
            .map_or_else(String::new, |o| safe_fragment(&o.post_state().workload, 32)),
        observed_utility: observation.and_then(|o| {
            o.observed_metrics()
                .utility_delta
                .is_finite()
                .then_some(o.observed_metrics().utility_delta)
        }),
        measurement_quality: observation.and_then(|o| {
            o.observed_metrics()
                .quality
                .is_finite()
                .then_some(o.observed_metrics().quality)
        }),
        attribution_confidence: attribution.and_then(|a| match a.attribution_confidence() {
            AttributionConfidence::Known(c) if c.is_finite() && c > 0.0 => Some(c),
            _ => None,
        }),
        competing_actions: attribution.map(|a| a.competing_actions().len()),
        reversion_reason: reversion_reason.into(),
    }
}

fn keep_latest(excerpts: &mut Vec<DecisionEffectExcerpt>, item: DecisionEffectExcerpt) {
    if excerpts.len() == MAX_EXCERPTS_PER_CLASS {
        excerpts.remove(0);
    }
    excerpts.push(item);
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FamilyEffectVerification {
    pub family: String,
    pub receipts: u64,
    pub applied: u64,
    pub restored: u64,
    pub blocked: u64,
    pub failed: u64,
    pub noop: u64,
    pub measured: u64,
    pub pending: u64,
    pub censored: u64,
    pub invalid: u64,
    /// Epoch-unknown/prior-run or incomplete horizon: never full-horizon proof.
    pub excluded: u64,
    /// Valid early-event window, signed raw utility; no complete-horizon credit.
    pub early_observed: u64,
    pub early_positive: u64,
    pub early_negative: u64,
    pub early_neutral: u64,
    /// Exclusive classification labels; sum of values equals receipt count.
    pub classifications: BTreeMap<String, u64>,
    pub nonlocal: u64,
    pub positive: u64,
    pub negative: u64,
    pub neutral: u64,
    pub attributed_observations: u64,
    pub package_power_observations: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EffectVerificationStatus {
    pub schema_version: u16,
    pub cohort: String,
    pub collected_cycle: u64,
    pub daemon_epoch: u64,
    pub retained_decisions: u64,
    pub unknown_family: u64,
    pub applied: u64,
    pub restored: u64,
    pub measured: u64,
    pub pending: u64,
    pub censored: u64,
    pub invalid: u64,
    pub excluded: u64,
    pub early_observed: u64,
    pub early_positive: u64,
    pub early_negative: u64,
    pub early_neutral: u64,
    /// Exclusive classifications for recognized-family receipts.
    pub classifications: BTreeMap<String, u64>,
    /// Bounded distinct decision examples. Not full history or audit journal.
    pub decision_examples: Vec<DecisionEffectExcerpt>,
    /// This observational view cannot mint causal or user-benefit claims.
    pub causal_claims: u64,
    pub families: Vec<FamilyEffectVerification>,
}

impl EffectVerificationStatus {
    pub(crate) fn from_envelopes<'a>(
        cycle: u64,
        epoch: u64,
        envelopes: impl Iterator<Item = &'a DecisionEnvelope>,
    ) -> Self {
        let mut unique = BTreeMap::<DecisionId, &DecisionEnvelope>::new();
        let mut conflicted = BTreeSet::<DecisionId>::new();
        for envelope in envelopes {
            if envelope.id.0 == 0 {
                continue;
            }
            let rank = |e: &DecisionEnvelope| {
                (
                    e.receipt.as_ref().map_or(0, |r| r.observed_cycle),
                    e.observed_outcome.is_some(),
                )
            };
            unique
                .entry(envelope.id)
                .and_modify(|old| {
                    // Four queues may retain the same decision. A conflicting
                    // action/receipt/outcome must never be resolved by picking
                    // the copy with the most favourable rank; quarantine the
                    // identity for display while retaining the raw snapshots.
                    if old.action_key != envelope.action_key
                        || old.target != envelope.target
                        || old.receipt != envelope.receipt
                        || old.observed_outcome != envelope.observed_outcome
                        || old.empirical_closure != envelope.empirical_closure
                    {
                        conflicted.insert(envelope.id);
                    }
                    if rank(envelope) > rank(old) {
                        *old = envelope;
                    }
                })
                .or_insert(envelope);
        }
        let mut out = Self {
            schema_version: 2,
            cohort: "retained-ledger-observations".into(),
            collected_cycle: cycle,
            daemon_epoch: epoch,
            retained_decisions: unique.len() as u64,
            families: ActuatorFamily::ALL
                .into_iter()
                .map(|family| FamilyEffectVerification {
                    family: family.as_str().into(),
                    ..FamilyEffectVerification::default()
                })
                .collect(),
            ..Self::default()
        };
        let mut questionable = Vec::with_capacity(MAX_EXCERPTS_PER_CLASS);
        let mut measured = Vec::with_capacity(MAX_EXCERPTS_PER_CLASS);
        let mut protected = Vec::with_capacity(MAX_EXCERPTS_PER_CLASS);
        for envelope in unique.into_values() {
            let name = envelope
                .action_key
                .split_once(':')
                .map_or(envelope.action_key.as_str(), |(family, _)| family);
            let Some(family) = out.families.iter_mut().find(|family| family.family == name) else {
                out.unknown_family += 1;
                continue;
            };
            let Some(receipt) = &envelope.receipt else {
                continue;
            };
            family.receipts += 1;
            let classification = if conflicted.contains(&envelope.id) {
                "invalid-conflicting-ledger-copies"
            } else {
                classify(envelope, receipt, cycle, epoch)
            };
            let count = family
                .classifications
                .entry(classification.to_string())
                .or_default();
            *count = count.saturating_add(1);
            let sample = excerpt(envelope, receipt, classification);
            if classification.starts_with("invalid-") || classification.starts_with("excluded-") {
                keep_latest(&mut questionable, sample);
            } else if classification == "measured" {
                keep_latest(&mut measured, sample);
            } else {
                keep_latest(&mut protected, sample);
            }

            if classification == "invalid-conflicting-ledger-copies" {
                family.invalid += 1;
                continue;
            }
            if classification == "nonlocal-receipt" {
                family.nonlocal += 1;
                continue;
            }
            match receipt.disposition {
                ExecutionDisposition::Applied => family.applied += 1,
                ExecutionDisposition::Reverted => family.restored += 1,
                ExecutionDisposition::Blocked => {
                    family.blocked += 1;
                    continue;
                }
                ExecutionDisposition::Failed => {
                    family.failed += 1;
                    continue;
                }
                ExecutionDisposition::NoOp => {
                    family.noop += 1;
                    continue;
                }
            }
            match classification {
                "pending" => {
                    family.pending += 1;
                    continue;
                }
                "censored" => {
                    family.censored += 1;
                    continue;
                }
                "nonlocal-outcome" => {
                    family.nonlocal += 1;
                    continue;
                }
                reason if reason.starts_with("invalid-") => {
                    family.invalid += 1;
                    continue;
                }
                reason if reason.starts_with("excluded-") => {
                    family.excluded += 1;
                    if reason == "excluded-short-possible-event" {
                        family.early_observed += 1;
                        let utility = envelope
                            .observed_outcome
                            .as_ref()
                            .expect("short event was validated")
                            .observed_metrics()
                            .utility_delta;
                        if utility > 0.0 {
                            family.early_positive += 1;
                        } else if utility < 0.0 {
                            family.early_negative += 1;
                        } else {
                            family.early_neutral += 1;
                        }
                    }
                    continue;
                }
                "measured" => {}
                _ => unreachable!("all recognized receipt variants classified"),
            }
            let observed = envelope
                .observed_outcome
                .as_ref()
                .expect("measured classification requires observed outcome");
            family.measured += 1;
            let utility = observed.observed_metrics().utility_delta;
            if utility > 0.0 {
                family.positive += 1;
            } else if utility < 0.0 {
                family.negative += 1;
            } else {
                family.neutral += 1;
            }
            if envelope.attributed_outcome.as_ref().is_some_and(|attributed| {
                attributed.matches_observed(observed)
                    && matches!(attributed.attribution_confidence(), AttributionConfidence::Known(confidence) if confidence > 0.0)
            }) { family.attributed_observations += 1; }
            if let (Some(before), Some(after)) = (
                observed.pre_state().package_watts,
                observed.post_state().package_watts,
            ) {
                if before.is_finite() && after.is_finite() && before >= 0.0 && after >= 0.0 {
                    family.package_power_observations += 1;
                }
            }
        }
        for family in &out.families {
            out.applied += family.applied;
            out.restored += family.restored;
            out.measured += family.measured;
            out.pending += family.pending;
            out.censored += family.censored;
            out.invalid += family.invalid;
            out.excluded += family.excluded;
            out.early_observed += family.early_observed;
            out.early_positive += family.early_positive;
            out.early_negative += family.early_negative;
            out.early_neutral += family.early_neutral;
            for (classification, count) in &family.classifications {
                let slot = out
                    .classifications
                    .entry(classification.clone())
                    .or_default();
                *slot = slot.saturating_add(*count);
            }
        }
        // Retain a bounded, separate sample of questionable, measured and guard
        // decisions. The samples never become an accuracy denominator.
        out.decision_examples.extend(questionable.into_iter().rev());
        out.decision_examples.extend(measured.into_iter().rev());
        out.decision_examples.extend(protected.into_iter().rev());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{
        ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        MeasurementWindow, ObservedOutcome,
    };
    use crate::engine::telemetry_medallion::{
        EvidenceTier, TelemetryContextSummary, TelemetryOutcomeSample,
    };

    fn envelope(utility: f64, close: u64, outcome: ActuatorDecisionOutcome) -> DecisionEnvelope {
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "sysctl:vm.compressor_poll_interval=10",
            "vm",
            1,
            outcome,
            "sysctl-effector",
            "test",
        ));
        let mut ledger = DecisionLedger::new();
        let episode = ledger.ingest_cycle_events(&mut events).pop().unwrap();
        let pre = TelemetryContextSummary {
            cycle: 1,
            source_daemon_epoch: 1,
            timestamp_unix: 101,
            package_watts: Some(4.0),
            ..TelemetryContextSummary::default()
        };
        let post = TelemetryContextSummary {
            cycle: close,
            source_daemon_epoch: 1,
            timestamp_unix: 101 + close as i64,
            package_watts: Some(3.0),
            ..pre.clone()
        };
        let observed = ObservedOutcome::measured(
            20,
            episode.id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
                    opened_cycle: 1,
                    closed_cycle: close,
                    horizon_cycles: 3,
                },
                utility,
                1.0,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Silver,
            ),
        )
        .unwrap();
        ledger.attach_observed_outcome(observed);
        ledger.attribute_attached_outcomes();
        ledger.recent().back().unwrap().envelope.clone()
    }

    #[test]
    fn signed_observations_do_not_mint_causal_or_energy_claims() {
        for (utility, expected) in [(0.2, (1, 0, 0)), (-0.2, (0, 1, 0)), (0.0, (0, 0, 1))] {
            let e = envelope(utility, 4, ActuatorDecisionOutcome::Applied);
            let report = EffectVerificationStatus::from_envelopes(5, 1, [&e].into_iter());
            let family = report
                .families
                .iter()
                .find(|f| f.family == "sysctl")
                .unwrap();
            assert_eq!(report.measured, 1);
            assert_eq!((family.positive, family.negative, family.neutral), expected);
            assert_eq!(family.package_power_observations, 1);
            assert_eq!(report.causal_claims, 0);
        }
    }

    #[test]
    fn late_future_or_foreign_outcomes_cannot_be_valid_measurements() {
        let late = envelope(0.2, 5, ActuatorDecisionOutcome::Applied);
        let report = EffectVerificationStatus::from_envelopes(6, 1, [&late].into_iter());
        assert_eq!(report.invalid, 1);
        assert_eq!(report.classifications["invalid-long-horizon"], 1);
        let mut valid = envelope(0.2, 4, ActuatorDecisionOutcome::Applied);
        assert_eq!(
            EffectVerificationStatus::from_envelopes(3, 1, [&valid].into_iter()).invalid,
            1
        );
        valid.id = DecisionId(999);
        assert_eq!(
            EffectVerificationStatus::from_envelopes(5, 1, [&valid].into_iter()).invalid,
            1
        );
    }

    #[test]
    fn workload_switch_retains_observation_but_cannot_claim_positive_effect() {
        let mut e = envelope(0.40, 4, ActuatorDecisionOutcome::Applied);
        let outcome = e.observed_outcome.as_ref().unwrap();
        let mut before = outcome.pre_state().clone();
        let mut after = outcome.post_state().clone();
        before.workload = "build".into();
        after.workload = "idle".into();
        let window = outcome.measurement_window();
        let changed = ObservedOutcome::measured(
            20,
            e.id,
            TelemetryOutcomeSample::for_test(
                &before,
                &after,
                window,
                0.40,
                1.0,
                EvidenceProvenance::ObservedLocal,
                EvidenceTier::Silver,
            ),
        )
        .unwrap();
        e.observed_outcome = Some(changed);
        let report = EffectVerificationStatus::from_envelopes(5, 1, [&e].into_iter());
        assert_eq!(report.measured, 0);
        assert_eq!(report.excluded, 1);
        assert_eq!(report.classifications["excluded-workload-changed"], 1);
        assert_eq!(report.causal_claims, 0);
        assert_eq!(report.decision_examples[0].observed_utility, Some(0.4));
    }

    #[test]
    fn historic_epoch_is_never_promoted_by_cycle_counter_catching_up() {
        let historic = envelope(0.4, 4, ActuatorDecisionOutcome::Applied);
        let encoded = serde_json::to_string(&historic).unwrap();
        let restored: DecisionEnvelope = serde_json::from_str(&encoded).unwrap();
        for current_cycle in [1, 5, 500, 5_000] {
            let r =
                EffectVerificationStatus::from_envelopes(current_cycle, 2, [&restored].into_iter());
            assert_eq!(r.measured, 0);
            assert_eq!(r.excluded, 1);
            assert_eq!(r.classifications["excluded-prior-epoch"], 1);
            assert_eq!(r.invalid, 0);
        }
        assert_eq!(
            EffectVerificationStatus::from_envelopes(5, 1, [&restored].into_iter()).measured,
            1
        );
    }

    #[test]
    fn missing_epoch_or_early_window_is_excluded_without_minting_gold() {
        let mut legacy = envelope(0.2, 4, ActuatorDecisionOutcome::Applied);
        // Simulate an old serialized outcome which had no source boot identity.
        let mut raw = serde_json::to_value(legacy.observed_outcome.as_ref().unwrap()).unwrap();
        raw["pre-state"]
            .as_object_mut()
            .unwrap()
            .remove("source_daemon_epoch");
        raw["post-state"]
            .as_object_mut()
            .unwrap()
            .remove("source_daemon_epoch");
        legacy.observed_outcome = Some(serde_json::from_value(raw).unwrap());
        let legacy_report = EffectVerificationStatus::from_envelopes(5, 1, [&legacy].into_iter());
        assert_eq!(legacy_report.excluded, 1);
        assert_eq!(legacy_report.classifications["excluded-unknown-epoch"], 1);
        let mut early = envelope(0.2, 3, ActuatorDecisionOutcome::Applied);
        // Only the Markov and InteractionQos producers can close on an early
        // event; the ledger still does not prove *which* event fired.
        early.action_key = "markov_prewarm:predicted_app".into();
        let early_report = EffectVerificationStatus::from_envelopes(5, 1, [&early].into_iter());
        assert_eq!(early_report.excluded, 1);
        assert_eq!(
            early_report.classifications["excluded-short-possible-event"],
            1
        );
        assert_eq!(early_report.early_observed, 1);
        assert_eq!(
            (early_report.early_positive, early_report.early_negative),
            (1, 0)
        );
        assert_eq!(early_report.measured, 0);
        assert_eq!(early_report.causal_claims, 0);

        let unexpected = envelope(-0.3, 3, ActuatorDecisionOutcome::Applied);
        let unexpected_report =
            EffectVerificationStatus::from_envelopes(5, 1, [&unexpected].into_iter());
        assert_eq!(unexpected_report.invalid, 1);
        assert_eq!(
            unexpected_report.classifications["invalid-unexpected-short"],
            1
        );
        assert_eq!(unexpected_report.early_observed, 0);

        let mut mixed = serde_json::to_value(early.observed_outcome.as_ref().unwrap()).unwrap();
        mixed["post-state"]["source_daemon_epoch"] = serde_json::json!(2);
        let mut e = early;
        e.observed_outcome = Some(serde_json::from_value(mixed).unwrap());
        let report = EffectVerificationStatus::from_envelopes(5, 2, [&e].into_iter());
        assert_eq!(report.classifications["excluded-mixed-epoch"], 1);
        assert_eq!(report.measured, 0);
    }

    #[test]
    fn exclusive_reason_buckets_and_bounded_decision_ids() {
        let mut good = envelope(-0.25, 4, ActuatorDecisionOutcome::Applied);
        let foreign = {
            let mut e = good.clone();
            e.id = DecisionId(20_000);
            e
        };
        let bad_closure = {
            let mut e = good.clone();
            e.id = DecisionId(30_000);
            e.empirical_closure = EmpiricalClosure::Pending;
            e
        };
        let bad_receipt = {
            let mut e = good.clone();
            e.id = DecisionId(40_000);
            if let Some(o) = e.observed_outcome.as_mut() {
                // Corrupt payload through serde, never through a producer API.
                let mut json = serde_json::to_value(&*o).unwrap();
                json["decision-id"] = serde_json::json!(40_000);
                json["observed-metrics"]["quality"] = serde_json::json!(2.0);
                *o = serde_json::from_value(json).unwrap();
            }
            e
        };
        good.alternatives
            .push(crate::engine::decision_ledger::CandidateAlternative {
                action_key: "boost:alternative".into(),
                expected_utility: 0.12,
                uncertainty: 0.25,
                ..Default::default()
            });
        let report = EffectVerificationStatus::from_envelopes(
            5,
            1,
            [&good, &good, &foreign, &bad_closure, &bad_receipt].into_iter(),
        );
        assert_eq!(report.retained_decisions, 4);
        assert_eq!(report.measured, 1);
        assert_eq!(report.invalid, 3);
        assert_eq!(report.classifications["invalid-decision-id"], 1);
        assert_eq!(report.classifications["invalid-closure"], 1);
        assert_eq!(report.classifications["invalid-payload"], 1);
        assert_eq!(report.classifications.values().sum::<u64>(), 4);
        assert_eq!(report.decision_examples.len(), 4);
        assert!(report
            .decision_examples
            .iter()
            .any(|e| !e.recorded_alternatives.is_empty()));
        assert!(report.decision_examples.iter().all(|e| e.decision_id > 0));
        assert!(report
            .decision_examples
            .iter()
            .filter(|e| e.classification != "measured")
            .all(|e| e.attribution_confidence.is_none() && e.competing_actions.is_none()));
    }

    #[test]
    fn old_effect_status_schema_deserializes_without_invented_cause() {
        let old = r#"{"schema_version":1,"invalid":66,"measured":59,"cohort":"retained-ledger-observations"}"#;
        let r: EffectVerificationStatus = serde_json::from_str(old).unwrap();
        assert_eq!(r.invalid, 66);
        assert_eq!(r.measured, 59);
        assert!(r.classifications.is_empty());
        assert!(r.decision_examples.is_empty());
        assert_eq!(r.excluded, 0);
    }

    #[test]
    fn divergent_retained_copies_cannot_win_measured_credit_by_ranking() {
        let original = envelope(0.25, 4, ActuatorDecisionOutcome::Applied);
        let mut contradictory = original.clone();
        contradictory.observed_outcome =
            envelope(-0.25, 4, ActuatorDecisionOutcome::Applied).observed_outcome;
        let r =
            EffectVerificationStatus::from_envelopes(5, 1, [&original, &contradictory].into_iter());
        assert_eq!(r.retained_decisions, 1);
        assert_eq!(r.measured, 0);
        assert_eq!(r.invalid, 1);
        assert_eq!(r.classifications["invalid-conflicting-ledger-copies"], 1);
        assert_eq!(r.decision_examples.len(), 1);
        let dedup =
            EffectVerificationStatus::from_envelopes(5, 1, [&original, &original].into_iter());
        assert_eq!(dedup.measured, 1);
        assert_eq!(dedup.invalid, 0);
    }

    #[test]
    fn blocked_noop_and_failed_are_not_improvements_even_with_an_attached_number() {
        for outcome in [
            ActuatorDecisionOutcome::Blocked,
            ActuatorDecisionOutcome::NoOp,
            ActuatorDecisionOutcome::Failed,
        ] {
            let e = envelope(0.8, 4, outcome);
            let report = EffectVerificationStatus::from_envelopes(5, 1, [&e].into_iter());
            assert_eq!(report.measured, 0);
            assert_eq!(report.applied, 0);
        }
    }
}

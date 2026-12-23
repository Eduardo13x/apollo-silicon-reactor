//! C6: turn a Survival verdict into bounded, durable causal evidence.
//!
//! Promotion owns confidence, deduplication, contradiction, sample size,
//! context match and temporal decay. It is runtime, not a guardrail: it
//! decides what may become belief and has no actuator, Continuity, safety or
//! pre-exec authority. C7 is the first writer of interventional support.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::engine::evidence::{EvidenceCandidate, EvidenceId};
use crate::engine::survival_evolution::{SurvivalEvidenceVerdictKind, SurvivalVerdict};

pub const MAX_EVIDENCE_PROMOTIONS: usize = 64;
pub const PROMOTION_HALF_LIFE_SECS: f64 = 7.0 * 24.0 * 60.0 * 60.0;
const MAX_HANDLED_VERDICTS: usize = 128;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidencePromotion {
    pub evidence_id: EvidenceId,
    pub candidate: EvidenceCandidate,
    /// Monotonic acceptance identity inside this store. Unlike `accepted_total`,
    /// this stays attached to the concrete EvidenceId so downstream authority
    /// can consume exactly one promotion instead of treating a cumulative count
    /// as interchangeable evidence.
    #[serde(default)]
    pub acceptance_sequence: u64,
    pub confidence: f64,
    pub repetitions: u32,
    pub contradiction_count: u32,
    pub first_seen_unix: i64,
    pub last_verified_unix: i64,
}

impl EvidencePromotion {
    pub fn effective_confidence(&self, now_unix: i64) -> f64 {
        if now_unix < self.last_verified_unix || self.last_verified_unix <= 0 {
            return 0.0;
        }
        let age = now_unix.saturating_sub(self.last_verified_unix) as f64;
        let decay = 0.5_f64.powf(age / PROMOTION_HALF_LIFE_SECS);
        (self.confidence * decay).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct HandledVerdict {
    evidence_id: EvidenceId,
    verdict: SurvivalEvidenceVerdictKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct EvidencePromotionStore {
    promotions: VecDeque<EvidencePromotion>,
    handled: VecDeque<HandledVerdict>,
    accepted_total: u64,
    duplicate_total: u64,
    contradiction_total: u64,
    rejected_total: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PromotionResult {
    pub promotion: Option<EvidencePromotion>,
    pub accepted_new: bool,
    pub duplicate: bool,
    pub contradiction_applied: bool,
}

impl EvidencePromotionStore {
    pub fn consider(
        &mut self,
        candidate: &EvidenceCandidate,
        verdict: &SurvivalVerdict,
        now_unix: i64,
    ) -> PromotionResult {
        if verdict.evidence_id != candidate.evidence_id()
            || !candidate.structurally_valid()
            || now_unix <= 0
        {
            self.rejected_total = self.rejected_total.saturating_add(1);
            return PromotionResult {
                promotion: None,
                accepted_new: false,
                duplicate: false,
                contradiction_applied: false,
            };
        }
        let handled = HandledVerdict {
            evidence_id: candidate.evidence_id(),
            verdict: verdict.verdict,
        };
        if self.handled.contains(&handled) {
            self.duplicate_total = self.duplicate_total.saturating_add(1);
            return PromotionResult {
                promotion: self.promotion(candidate.evidence_id()).cloned(),
                accepted_new: false,
                duplicate: true,
                contradiction_applied: false,
            };
        }
        push_bounded(&mut self.handled, handled, MAX_HANDLED_VERDICTS);

        match verdict.verdict {
            SurvivalEvidenceVerdictKind::Promote => {
                self.accept_promote(candidate, verdict, now_unix)
            }
            SurvivalEvidenceVerdictKind::Contradict => {
                self.apply_contradiction(candidate, verdict, now_unix)
            }
            SurvivalEvidenceVerdictKind::Hold | SurvivalEvidenceVerdictKind::Reject => {
                self.rejected_total = self.rejected_total.saturating_add(u64::from(matches!(
                    verdict.verdict,
                    SurvivalEvidenceVerdictKind::Reject
                )));
                PromotionResult {
                    promotion: None,
                    accepted_new: false,
                    duplicate: false,
                    contradiction_applied: false,
                }
            }
        }
    }

    fn accept_promote(
        &mut self,
        candidate: &EvidenceCandidate,
        verdict: &SurvivalVerdict,
        now_unix: i64,
    ) -> PromotionResult {
        // Sample size, context match, and regression are Survival's claim.
        // Promotion re-decides them rather than copying the label.
        if !verdict.repeated_success
            || verdict.independent_replications < 2
            || !verdict.survives_context_change
            || verdict.regression_detected
        {
            self.rejected_total = self.rejected_total.saturating_add(1);
            return PromotionResult {
                promotion: None,
                accepted_new: false,
                duplicate: false,
                contradiction_applied: false,
            };
        }
        if self.promotion(candidate.evidence_id()).is_some() {
            self.duplicate_total = self.duplicate_total.saturating_add(1);
            return PromotionResult {
                promotion: self.promotion(candidate.evidence_id()).cloned(),
                accepted_new: false,
                duplicate: true,
                contradiction_applied: false,
            };
        }
        let confidence = (candidate.confidence() + verdict.confidence_delta).clamp(0.0, 1.0);
        if confidence <= 0.0 {
            self.rejected_total = self.rejected_total.saturating_add(1);
            return PromotionResult {
                promotion: None,
                accepted_new: false,
                duplicate: false,
                contradiction_applied: false,
            };
        }
        let acceptance_sequence = self.accepted_total.saturating_add(1).max(1);
        let promotion = EvidencePromotion {
            evidence_id: candidate.evidence_id(),
            candidate: candidate.clone(),
            acceptance_sequence,
            confidence,
            repetitions: verdict.independent_replications,
            contradiction_count: candidate.contradictions(),
            first_seen_unix: now_unix,
            last_verified_unix: now_unix,
        };
        push_bounded(
            &mut self.promotions,
            promotion.clone(),
            MAX_EVIDENCE_PROMOTIONS,
        );
        self.accepted_total = acceptance_sequence;
        PromotionResult {
            promotion: Some(promotion),
            accepted_new: true,
            duplicate: false,
            contradiction_applied: false,
        }
    }

    fn apply_contradiction(
        &mut self,
        candidate: &EvidenceCandidate,
        verdict: &SurvivalVerdict,
        now_unix: i64,
    ) -> PromotionResult {
        let mut contradicted = false;
        for promotion in &mut self.promotions {
            if shares_context(&promotion.candidate, candidate) {
                promotion.contradiction_count = promotion.contradiction_count.saturating_add(1);
                promotion.confidence = (promotion.confidence
                    - verdict.confidence_delta.abs().max(0.10))
                .clamp(0.0, 1.0);
                promotion.last_verified_unix = promotion.last_verified_unix.max(now_unix);
                contradicted = true;
            }
        }
        if contradicted {
            self.contradiction_total = self.contradiction_total.saturating_add(1);
        }
        PromotionResult {
            promotion: None,
            accepted_new: false,
            duplicate: false,
            contradiction_applied: contradicted,
        }
    }

    pub fn promotion(&self, evidence_id: EvidenceId) -> Option<&EvidencePromotion> {
        self.promotions
            .iter()
            .find(|promotion| promotion.evidence_id == evidence_id)
    }

    pub fn len(&self) -> usize {
        self.promotions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.promotions.is_empty()
    }

    pub fn accepted_total(&self) -> u64 {
        self.accepted_total
    }

    /// Returns the oldest still-authoritative promotion newer than the RSI
    /// consumption cursor. A promotion stops being authority when later
    /// contradictory evidence touched it or temporal decay has reduced it below
    /// the confidence of the underlying unpromoted Lab candidate. This reuses
    /// the candidate's own confidence rather than inventing a new threshold.
    pub fn next_current_after(
        &self,
        consumed_sequence: u64,
        now_unix: i64,
    ) -> Option<&EvidencePromotion> {
        self.promotions.iter().find(|promotion| {
            promotion.acceptance_sequence > consumed_sequence
                && promotion.evidence_id.0 != 0
                && promotion.candidate.structurally_valid()
                && promotion.candidate.evidence_id() == promotion.evidence_id
                && promotion.contradiction_count == promotion.candidate.contradictions()
                && promotion.effective_confidence(now_unix) + f64::EPSILON
                    >= promotion.candidate.confidence()
        })
    }

    pub fn sanitized_for_restore(mut self, same_origin: bool) -> Self {
        if !same_origin {
            return Self::default();
        }
        let mut seen = std::collections::HashSet::new();
        self.promotions.retain_mut(|promotion| {
            let valid = promotion.evidence_id.0 != 0
                && promotion.candidate.structurally_valid()
                && promotion.candidate.evidence_id() == promotion.evidence_id
                && promotion.confidence.is_finite()
                && (0.0..=1.0).contains(&promotion.confidence)
                && promotion.first_seen_unix > 0
                && promotion.last_verified_unix >= promotion.first_seen_unix
                && seen.insert(promotion.evidence_id);
            if valid {
                promotion.repetitions = promotion.repetitions.max(1);
            }
            valid
        });
        while self.promotions.len() > MAX_EVIDENCE_PROMOTIONS {
            self.promotions.pop_front();
        }
        // Filtering never changes an acceptance identity. Legacy zero/missing
        // identities remain descriptive: reconstructing a suffix after a
        // corrupt entry was removed can authorize a consumed record again.
        let mut counts = std::collections::HashMap::<u64, usize>::new();
        for promotion in &self.promotions {
            *counts.entry(promotion.acceptance_sequence).or_default() += 1;
        }
        for promotion in &mut self.promotions {
            if promotion.acceptance_sequence > self.accepted_total
                || counts
                    .get(&promotion.acceptance_sequence)
                    .copied()
                    .unwrap_or(0)
                    > 1
            {
                promotion.acceptance_sequence = 0;
            }
        }
        self.promotions
            .make_contiguous()
            .sort_by_key(|promotion| promotion.acceptance_sequence);
        self.accepted_total = self.accepted_total.max(self.promotions.len() as u64);
        self.handled.retain(|handled| handled.evidence_id.0 != 0);
        while self.handled.len() > MAX_HANDLED_VERDICTS {
            self.handled.pop_front();
        }
        self
    }
}

fn shares_context(existing: &EvidenceCandidate, incoming: &EvidenceCandidate) -> bool {
    let same_replication = match (existing.replication_key(), incoming.replication_key()) {
        (Some(existing), Some(incoming)) => existing == incoming,
        // Legacy candidates did not persist a replication key. Keep their old
        // same-experiment behavior rather than broadening a partially-known
        // record into cross-experiment authority.
        _ => existing.experiment_id() == incoming.experiment_id(),
    };
    same_replication
        && existing.environment_context().provenance == incoming.environment_context().provenance
}

fn push_bounded<T>(queue: &mut VecDeque<T>, value: T, maximum: usize) {
    while queue.len() >= maximum {
        queue.pop_front();
    }
    queue.push_back(value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::credit_assignment::attribute;
    use crate::engine::decision_ledger::{
        DecisionId, MeasurementWindow, ObservedOutcome, TelemetryOutcomeSample,
    };
    use crate::engine::evidence::EvidenceReplicationKey;
    use crate::engine::telemetry_medallion::{
        ActuatorFamily, EvidenceProvenance, EvidenceTier, TelemetryContextSummary,
    };

    const NOW: i64 = 1_760_000_000;

    fn context(cycle: u64, memory_pressure: f64) -> TelemetryContextSummary {
        TelemetryContextSummary {
            cycle,
            timestamp_unix: NOW + cycle as i64,
            workload: "idle".to_string(),
            memory_pressure,
            fluidity_score: 1.0,
            ..TelemetryContextSummary::default()
        }
    }

    fn measured(
        action_id: u64,
        decision_id: u64,
        pre: &TelemetryContextSummary,
        post: &TelemetryContextSummary,
    ) -> ObservedOutcome {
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
    }

    fn lab_candidate(experiment_id: u128) -> EvidenceCandidate {
        let control_pre = context(10, 0.62);
        let control_post = context(13, 0.55);
        let treatment_pre = context(20, 0.62);
        let treatment_post = context(23, 0.41);
        let control = attribute(&measured(7, 11, &control_pre, &control_post), &[]);
        let treatment = attribute(&measured(8, 21, &treatment_pre, &treatment_post), &[]);
        EvidenceCandidate::from_attributed_pair(experiment_id, &treatment, &control)
            .expect("a local comparison is a candidate")
    }

    fn replicated_candidate(
        experiment_id: u128,
        action_key: &str,
        stratum_hash: u64,
    ) -> EvidenceCandidate {
        lab_candidate(experiment_id).with_replication_key(
            EvidenceReplicationKey::try_new(
                ActuatorFamily::InteractionQos,
                action_key,
                stratum_hash,
            )
            .expect("test replication identity is valid"),
        )
    }

    fn verdict(
        candidate: &EvidenceCandidate,
        kind: SurvivalEvidenceVerdictKind,
    ) -> SurvivalVerdict {
        SurvivalVerdict {
            evidence_id: candidate.evidence_id(),
            survives_restart: true,
            survives_context_change: kind != SurvivalEvidenceVerdictKind::Reject,
            repeated_success: kind == SurvivalEvidenceVerdictKind::Promote,
            independent_replications: if kind == SurvivalEvidenceVerdictKind::Promote {
                2
            } else {
                0
            },
            regression_detected: kind == SurvivalEvidenceVerdictKind::Contradict,
            confidence_delta: match kind {
                SurvivalEvidenceVerdictKind::Promote => 0.10,
                SurvivalEvidenceVerdictKind::Contradict => -0.25,
                SurvivalEvidenceVerdictKind::Reject => -0.10,
                SurvivalEvidenceVerdictKind::Hold => 0.0,
            },
            verdict: kind,
        }
    }

    /// Test D. Promote produces an EvidenceCandidate promotion.
    #[test]
    fn promote_produces_an_evidence_candidate_promotion() {
        let candidate = lab_candidate(99);
        assert!(
            !candidate.is_trusted(),
            "a Lab candidate is still not knowledge"
        );
        let mut store = EvidencePromotionStore::default();
        let hold = store.consider(
            &candidate,
            &verdict(&candidate, SurvivalEvidenceVerdictKind::Hold),
            NOW,
        );
        assert!(
            hold.promotion.is_none() && !hold.accepted_new,
            "Hold does not become a promotion"
        );
        let reject = store.consider(
            &candidate,
            &verdict(&candidate, SurvivalEvidenceVerdictKind::Reject),
            NOW,
        );
        assert!(
            reject.promotion.is_none() && !reject.accepted_new,
            "Reject does not become a promotion"
        );

        let result = store.consider(
            &candidate,
            &verdict(&candidate, SurvivalEvidenceVerdictKind::Promote),
            NOW,
        );
        assert!(
            result.accepted_new,
            "Promote produces an EvidenceCandidate promotion"
        );
        let promotion = result
            .promotion
            .as_ref()
            .expect("Promote produces an EvidenceCandidate promotion");
        assert_eq!(promotion.evidence_id, candidate.evidence_id());
        assert_eq!(promotion.candidate.evidence_id(), candidate.evidence_id());
        assert!(
            !promotion.candidate.is_trusted(),
            "promotion stores the candidate; it does not mint trusted knowledge"
        );
        assert_eq!(store.len(), 1);
        assert!(store.promotion(candidate.evidence_id()).is_some());
    }

    /// Test H. Contradictory evidence lowers confidence.
    #[test]
    fn contradictory_evidence_lowers_confidence() {
        let candidate = lab_candidate(77);
        let mut store = EvidencePromotionStore::default();
        let promoted = store
            .consider(
                &candidate,
                &verdict(&candidate, SurvivalEvidenceVerdictKind::Promote),
                NOW,
            )
            .promotion
            .expect("Promote produces an EvidenceCandidate promotion");
        let before = promoted.confidence;
        let contradict = store.consider(
            &candidate,
            &verdict(&candidate, SurvivalEvidenceVerdictKind::Contradict),
            NOW,
        );
        assert!(
            contradict.contradiction_applied && contradict.promotion.is_none(),
            "Contradict lowers confidence, does not mint trusted knowledge"
        );
        let after = store
            .promotion(candidate.evidence_id())
            .expect("the original promotion remains")
            .confidence;
        assert!(after < before, "Contradictory evidence lowers confidence");
        assert_eq!(
            store.len(),
            1,
            "contradiction does not mint a second record"
        );
    }

    #[test]
    fn later_adverse_replication_reduces_prior_promotion() {
        let original = replicated_candidate(101, "interaction_qos:foreground@standard", 0x51);
        let adverse = replicated_candidate(102, "interaction_qos:foreground@standard", 0x51);
        let mut store = EvidencePromotionStore::default();
        let before = store
            .consider(
                &original,
                &verdict(&original, SurvivalEvidenceVerdictKind::Promote),
                NOW,
            )
            .promotion
            .expect("original replication promotes")
            .confidence;

        let result = store.consider(
            &adverse,
            &verdict(&adverse, SurvivalEvidenceVerdictKind::Contradict),
            NOW + 1,
        );
        assert!(result.contradiction_applied);
        let after = store
            .promotion(original.evidence_id())
            .expect("the original promotion remains")
            .confidence;
        assert!(after < before);
    }

    #[test]
    fn unrelated_adverse_replication_does_not_cross_contaminate() {
        let original = replicated_candidate(201, "interaction_qos:foreground@standard", 0x51);
        let unrelated = replicated_candidate(202, "interaction_qos:foreground@long", 0x52);
        let mut store = EvidencePromotionStore::default();
        let before = store
            .consider(
                &original,
                &verdict(&original, SurvivalEvidenceVerdictKind::Promote),
                NOW,
            )
            .promotion
            .expect("original replication promotes")
            .confidence;

        let result = store.consider(
            &unrelated,
            &verdict(&unrelated, SurvivalEvidenceVerdictKind::Contradict),
            NOW + 1,
        );
        assert!(!result.contradiction_applied);
        assert_eq!(
            store
                .promotion(original.evidence_id())
                .expect("unrelated evidence cannot delete promotion")
                .confidence,
            before
        );
    }

    /// Test I. Old evidence loses weight.
    #[test]
    fn old_evidence_loses_weight() {
        let candidate = lab_candidate(55);
        let mut store = EvidencePromotionStore::default();
        let promotion = store
            .consider(
                &candidate,
                &verdict(&candidate, SurvivalEvidenceVerdictKind::Promote),
                NOW,
            )
            .promotion
            .expect("Promote produces an EvidenceCandidate promotion");
        let fresh = promotion.effective_confidence(NOW);
        let aged = promotion.effective_confidence(NOW + PROMOTION_HALF_LIFE_SECS as i64);
        assert!(fresh > 0.0, "fresh promotion still has weight");
        assert!(aged < fresh, "Old evidence loses weight");
        assert!(
            (aged / fresh - 0.5).abs() < 1e-9,
            "Old evidence loses weight at the stored half-life"
        );
    }

    #[test]
    fn c5_promotion_checkpoints_still_load_when_the_field_is_absent() {
        let parsed: EvidencePromotionStore =
            serde_json::from_str("{}").expect("C5 checkpoints omit promotions");
        assert!(parsed.is_empty());
    }

    #[test]
    fn integrity_restore_does_not_renumber_consumed_evidence_after_filtering() {
        let mut store = EvidencePromotionStore::default();
        for id in [1, 2] {
            let candidate = lab_candidate(id);
            store.consider(
                &candidate,
                &verdict(&candidate, SurvivalEvidenceVerdictKind::Promote),
                NOW,
            );
        }
        assert_eq!(store.accepted_total(), 2);
        store.promotions[1].confidence = f64::NAN;
        let restored = store.sanitized_for_restore(true);
        assert_eq!(restored.promotions[0].acceptance_sequence, 1);
        assert!(restored.next_current_after(1, NOW).is_none());
    }

    #[test]
    fn integrity_unknown_or_duplicated_sequences_cannot_authorize_rsi() {
        for duplicated in [false, true] {
            let mut store = EvidencePromotionStore::default();
            for id in [1, 2] {
                let candidate = lab_candidate(id);
                store.consider(
                    &candidate,
                    &verdict(&candidate, SurvivalEvidenceVerdictKind::Promote),
                    NOW,
                );
            }
            for promotion in &mut store.promotions {
                promotion.acceptance_sequence = u64::from(duplicated);
            }
            let restored = store.sanitized_for_restore(true);
            assert_eq!(restored.len(), 2, "history remains descriptive");
            assert!(restored.next_current_after(0, NOW).is_none());
        }
    }

    #[test]
    fn promotions_are_bounded_persisted_and_restored_on_boot() {
        let mut store = EvidencePromotionStore::default();
        let first = lab_candidate(1);
        assert!(
            store
                .consider(
                    &first,
                    &verdict(&first, SurvivalEvidenceVerdictKind::Promote),
                    NOW,
                )
                .accepted_new
        );
        for experiment_id in 2..=u128::from(MAX_EVIDENCE_PROMOTIONS as u32 + 1) {
            let candidate = lab_candidate(experiment_id);
            assert!(
                store
                    .consider(
                        &candidate,
                        &verdict(&candidate, SurvivalEvidenceVerdictKind::Promote),
                        NOW,
                    )
                    .accepted_new
            );
        }
        assert_eq!(store.len(), MAX_EVIDENCE_PROMOTIONS);
        assert!(store.promotion(first.evidence_id()).is_none());

        let encoded = serde_json::to_vec(&store).expect("promotions persist");
        let restored = serde_json::from_slice::<EvidencePromotionStore>(&encoded)
            .expect("promotions restore")
            .sanitized_for_restore(true);
        assert_eq!(restored.len(), MAX_EVIDENCE_PROMOTIONS);
        assert!(restored.sanitized_for_restore(false).is_empty());
    }
}

//! C9 observability for the causal learning funnel.
//!
//! Every stage uses `WindowedCounter`; lifetime survives persistence while the
//! recent windows intentionally restart empty because their original event
//! times are unknown after restore.

use serde::{Deserialize, Serialize};

use crate::engine::decision_ledger::{DecisionLifecycle, ResolvedDecisionEpisode};
use crate::engine::survival_evolution::{SurvivalEvidenceVerdictKind, SurvivalVerdict};
use crate::engine::windowed_counter::{WindowedCounter, WindowedSnapshot};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ClosedLoopFunnel {
    hypotheses_generated: WindowedCounter,
    hypotheses_eligible: WindowedCounter,
    experiments_opened: WindowedCounter,
    experiments_settled: WindowedCounter,
    evidence_candidates: WindowedCounter,
    survival_promoted: WindowedCounter,
    survival_rejected: WindowedCounter,
    survival_contradicted: WindowedCounter,
    evidence_promotions: WindowedCounter,
    promotion_duplicates: WindowedCounter,
    causal_credits_issued: WindowedCounter,
    policy_updates: WindowedCounter,
    future_decisions_changed: WindowedCounter,
    learned_edges_used_in_decision: WindowedCounter,
    guardrail_vetoes: WindowedCounter,
    source_proposed_total: u64,
    source_eligible_total: u64,
    source_opened_total: u64,
    source_settled_total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedLoopFunnelSnapshot {
    pub hypotheses_generated: WindowedSnapshot,
    pub hypotheses_eligible: WindowedSnapshot,
    pub experiments_opened: WindowedSnapshot,
    pub experiments_settled: WindowedSnapshot,
    pub evidence_candidates: WindowedSnapshot,
    pub survival_promoted: WindowedSnapshot,
    pub survival_rejected: WindowedSnapshot,
    pub survival_contradicted: WindowedSnapshot,
    pub evidence_promotions: WindowedSnapshot,
    pub promotion_duplicates: WindowedSnapshot,
    pub causal_credits_issued: WindowedSnapshot,
    pub policy_updates: WindowedSnapshot,
    pub future_decisions_changed: WindowedSnapshot,
    pub learned_edges_used_in_decision: WindowedSnapshot,
    pub guardrail_vetoes: WindowedSnapshot,
    pub lifetime_reconciles: bool,
}

impl ClosedLoopFunnel {
    /// Lifetime totals and lab watermarks only. Clone would copy the ring and
    /// make a restart look like the events just happened.
    pub fn persist(&self) -> Self {
        Self {
            hypotheses_generated: persist_counter(&self.hypotheses_generated),
            hypotheses_eligible: persist_counter(&self.hypotheses_eligible),
            experiments_opened: persist_counter(&self.experiments_opened),
            experiments_settled: persist_counter(&self.experiments_settled),
            evidence_candidates: persist_counter(&self.evidence_candidates),
            survival_promoted: persist_counter(&self.survival_promoted),
            survival_rejected: persist_counter(&self.survival_rejected),
            survival_contradicted: persist_counter(&self.survival_contradicted),
            evidence_promotions: persist_counter(&self.evidence_promotions),
            promotion_duplicates: persist_counter(&self.promotion_duplicates),
            causal_credits_issued: persist_counter(&self.causal_credits_issued),
            policy_updates: persist_counter(&self.policy_updates),
            future_decisions_changed: persist_counter(&self.future_decisions_changed),
            learned_edges_used_in_decision: persist_counter(&self.learned_edges_used_in_decision),
            guardrail_vetoes: persist_counter(&self.guardrail_vetoes),
            source_proposed_total: self.source_proposed_total,
            source_eligible_total: self.source_eligible_total,
            source_opened_total: self.source_opened_total,
            source_settled_total: self.source_settled_total,
        }
    }

    pub fn observe_lab_totals(
        &mut self,
        minute: u64,
        proposed_total: u64,
        eligible_total: u64,
        opened_total: u64,
        settled_total: u64,
    ) {
        record_source_delta(
            &mut self.hypotheses_generated,
            &mut self.source_proposed_total,
            proposed_total,
            minute,
        );
        record_source_delta(
            &mut self.hypotheses_eligible,
            &mut self.source_eligible_total,
            eligible_total,
            minute,
        );
        record_source_delta(
            &mut self.experiments_opened,
            &mut self.source_opened_total,
            opened_total,
            minute,
        );
        record_source_delta(
            &mut self.experiments_settled,
            &mut self.source_settled_total,
            settled_total,
            minute,
        );
    }

    pub fn record_candidates(&mut self, minute: u64, count: u64) {
        self.evidence_candidates.record(minute, count);
    }

    pub fn record_survival_verdict(&mut self, minute: u64, verdict: &SurvivalVerdict) {
        match verdict.verdict {
            SurvivalEvidenceVerdictKind::Promote => self.survival_promoted.record(minute, 1),
            SurvivalEvidenceVerdictKind::Reject => self.survival_rejected.record(minute, 1),
            SurvivalEvidenceVerdictKind::Contradict => self.survival_contradicted.record(minute, 1),
            SurvivalEvidenceVerdictKind::Hold => {}
        }
    }

    pub fn record_promotion(
        &mut self,
        minute: u64,
        accepted_new: bool,
        duplicate: bool,
        causal_edge_updated: bool,
    ) {
        self.evidence_promotions
            .record(minute, u64::from(accepted_new));
        self.promotion_duplicates
            .record(minute, u64::from(duplicate));
        self.causal_credits_issued
            .record(minute, u64::from(accepted_new));
        self.policy_updates
            .record(minute, u64::from(causal_edge_updated));
    }

    /// Count C8 usage from settled ledger lineage only. Querying the model for
    /// an edge that happens to exist is not evidence that a decision consumed it.
    pub fn record_ledger_decisions(&mut self, minute: u64, resolved: &[ResolvedDecisionEpisode]) {
        for episode in resolved {
            let Some(influence) = episode.envelope.causal_influence else {
                continue;
            };
            if !influence.valid() {
                continue;
            }
            self.future_decisions_changed.record(minute, 1);
            self.learned_edges_used_in_decision.record(minute, 1);
            if matches!(
                episode.envelope.lifecycle,
                DecisionLifecycle::Blocked
                    | DecisionLifecycle::Vetoed
                    | DecisionLifecycle::Rejected
            ) {
                self.guardrail_vetoes.record(minute, 1);
            }
        }
    }

    pub fn snapshot(&self) -> ClosedLoopFunnelSnapshot {
        let generated = self.hypotheses_generated.snapshot();
        let eligible = self.hypotheses_eligible.snapshot();
        let opened = self.experiments_opened.snapshot();
        let settled = self.experiments_settled.snapshot();
        let candidates = self.evidence_candidates.snapshot();
        let promoted = self.survival_promoted.snapshot();
        let promotions = self.evidence_promotions.snapshot();
        let credits = self.causal_credits_issued.snapshot();
        let updates = self.policy_updates.snapshot();
        ClosedLoopFunnelSnapshot {
            hypotheses_generated: generated,
            hypotheses_eligible: eligible,
            experiments_opened: opened,
            experiments_settled: settled,
            evidence_candidates: candidates,
            survival_promoted: promoted,
            survival_rejected: self.survival_rejected.snapshot(),
            survival_contradicted: self.survival_contradicted.snapshot(),
            evidence_promotions: promotions,
            promotion_duplicates: self.promotion_duplicates.snapshot(),
            causal_credits_issued: credits,
            policy_updates: updates,
            future_decisions_changed: self.future_decisions_changed.snapshot(),
            learned_edges_used_in_decision: self.learned_edges_used_in_decision.snapshot(),
            guardrail_vetoes: self.guardrail_vetoes.snapshot(),
            lifetime_reconciles: eligible.lifetime <= generated.lifetime
                && opened.lifetime <= eligible.lifetime
                && settled.lifetime <= opened.lifetime
                && promoted.lifetime <= candidates.lifetime
                && promotions.lifetime <= promoted.lifetime
                && credits.lifetime == promotions.lifetime
                && updates.lifetime <= credits.lifetime,
        }
    }
}

impl Default for ClosedLoopFunnelSnapshot {
    fn default() -> Self {
        ClosedLoopFunnel::default().snapshot()
    }
}

fn persist_counter(counter: &WindowedCounter) -> WindowedCounter {
    WindowedCounter::with_lifetime(counter.lifetime())
}

fn record_source_delta(
    counter: &mut WindowedCounter,
    previous: &mut u64,
    current: u64,
    minute: u64,
) {
    if current >= *previous {
        counter.record(minute, current - *previous);
    }
    *previous = current;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{
        ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
    };
    use crate::engine::evidence::EvidenceId;
    use crate::engine::survival_evolution::{SurvivalEvidenceVerdictKind, SurvivalVerdict};

    fn applied_event(action_key: &str) -> ActuatorDecisionEvent {
        ActuatorDecisionEvent::local(
            action_key,
            "Editor:pid:7",
            40,
            ActuatorDecisionOutcome::Applied,
            "closed-loop",
            "c9",
        )
    }

    fn ingest_after_attach(
        action_key: &str,
        evidence_id: EvidenceId,
        model_revision: u64,
    ) -> ResolvedDecisionEpisode {
        let mut events = CycleDecisionEvents::default();
        events.push(applied_event(action_key));
        let attached = events.attach_causal_influence(action_key, evidence_id, model_revision);
        assert_eq!(
            attached, 1,
            "production C8 copies lineage onto events before ingest"
        );
        DecisionLedger::new()
            .ingest_cycle_events(&mut events)
            .remove(0)
    }

    #[test]
    fn learned_edges_used_in_decision_must_come_from_ledger_links_after_ingest() {
        let episode = ingest_after_attach("boost:Editor", EvidenceId(91), 4);
        assert!(
            episode
                .envelope
                .causal_influence
                .is_some_and(|influence| influence.valid()),
            "learned_edges_used_in_decision must come from ledger links after ingest"
        );

        let mut funnel = ClosedLoopFunnel::default();
        funnel.record_ledger_decisions(12, &[episode]);
        let snap = funnel.snapshot();
        assert_eq!(
            snap.learned_edges_used_in_decision.lifetime, 1,
            "learned_edges_used_in_decision must come from ledger links after ingest"
        );
        assert_eq!(snap.learned_edges_used_in_decision.last_5m, 1);
        assert_eq!(snap.future_decisions_changed.lifetime, 1);
        assert_eq!(snap.guardrail_vetoes.lifetime, 0);
        assert!(snap.lifetime_reconciles);
    }

    #[test]
    fn counting_before_attach_or_without_a_ledger_link_is_not_a_use() {
        let mut events = CycleDecisionEvents::default();
        events.push(applied_event("boost:Editor"));
        let before_attach = DecisionLedger::new()
            .ingest_cycle_events(&mut events)
            .remove(0);
        assert!(
            before_attach.envelope.causal_influence.is_none(),
            "learned_edges_used_in_decision must come from ledger links after ingest"
        );

        let mut funnel = ClosedLoopFunnel::default();
        funnel.record_ledger_decisions(12, &[before_attach]);
        assert_eq!(
            funnel.snapshot().learned_edges_used_in_decision.lifetime,
            0,
            "learned_edges_used_in_decision must come from ledger links after ingest"
        );

        let mut throttle_events = CycleDecisionEvents::default();
        throttle_events.push(ActuatorDecisionEvent::local(
            "throttle:Chrome",
            "Chrome:pid:9",
            41,
            ActuatorDecisionOutcome::Applied,
            "closed-loop",
            "no-plan-report-link",
        ));
        let throttle = DecisionLedger::new()
            .ingest_cycle_events(&mut throttle_events)
            .remove(0);
        funnel.record_ledger_decisions(12, &[throttle]);
        assert_eq!(
            funnel.snapshot().learned_edges_used_in_decision.lifetime,
            0,
            "trusted throttles without a ledger link must not be invented"
        );
    }

    #[test]
    fn a_veto_that_carries_lineage_is_a_use_and_a_guardrail() {
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "freeze:WindowServer",
            "WindowServer:pid:1",
            50,
            ActuatorDecisionOutcome::Vetoed,
            "closed-loop",
            "safety",
        ));
        assert_eq!(
            events.attach_causal_influence("freeze:WindowServer", EvidenceId(77), 3),
            1
        );
        let episode = DecisionLedger::new()
            .ingest_cycle_events(&mut events)
            .remove(0);
        let mut funnel = ClosedLoopFunnel::default();
        funnel.record_ledger_decisions(8, &[episode]);
        let snap = funnel.snapshot();
        assert_eq!(snap.learned_edges_used_in_decision.lifetime, 1);
        assert_eq!(snap.guardrail_vetoes.lifetime, 1);
    }

    #[test]
    fn lately_and_ever_stay_separable_and_restore_does_not_invent_a_rate() {
        let mut funnel = ClosedLoopFunnel::default();
        funnel.observe_lab_totals(0, 4, 3, 2, 1);
        funnel.record_candidates(0, 2);
        funnel.record_survival_verdict(
            0,
            &SurvivalVerdict {
                evidence_id: EvidenceId(3),
                survives_restart: true,
                survives_context_change: true,
                repeated_success: true,
                independent_replications: 2,
                regression_detected: false,
                confidence_delta: 0.1,
                verdict: SurvivalEvidenceVerdictKind::Promote,
            },
        );
        funnel.record_promotion(0, true, false, true);
        let episode = ingest_after_attach("boost:Editor", EvidenceId(3), 2);
        funnel.record_ledger_decisions(0, &[episode]);

        let live = funnel.snapshot();
        assert_eq!(live.hypotheses_generated.lifetime, 4);
        assert_eq!(live.hypotheses_eligible.lifetime, 3);
        assert_eq!(live.experiments_opened.lifetime, 2);
        assert_eq!(live.experiments_settled.lifetime, 1);
        assert_eq!(live.evidence_candidates.lifetime, 2);
        assert_eq!(live.survival_promoted.lifetime, 1);
        assert_eq!(live.evidence_promotions.lifetime, 1);
        assert_eq!(live.causal_credits_issued.lifetime, 1);
        assert_eq!(live.policy_updates.lifetime, 1);
        assert_eq!(live.learned_edges_used_in_decision.last_5m, 1);
        assert!(live.lifetime_reconciles);

        let wire = serde_json::to_vec(&funnel).expect("persist funnel");
        let restored: ClosedLoopFunnel =
            serde_json::from_slice(&wire).expect("old checkpoints omit windows");
        let snap = restored.snapshot();
        assert_eq!(
            snap.learned_edges_used_in_decision.lifetime, 1,
            "lifetime survives restore"
        );
        assert_eq!(
            snap.learned_edges_used_in_decision.last_5m, 0,
            "a restored total says the funnel happened, never that it is happening now"
        );
        assert_eq!(snap.learned_edges_used_in_decision.session, 0);
        assert!(snap.lifetime_reconciles);

        let mut restored = restored;
        restored.observe_lab_totals(200, 4, 3, 2, 1);
        let after = restored.snapshot();
        assert_eq!(
            after.hypotheses_generated.lifetime, 4,
            "restored source watermarks must not double-count the same lab totals"
        );
        assert_eq!(after.hypotheses_generated.last_5m, 0);
    }
}

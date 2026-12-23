//! Credit assignment: an observed effect is not yet a cause.
//!
//! `ObservedOutcome` records what the machine did after an action. This module
//! decides whether that movement can be attributed to the action Apollo
//! dispatched. Simultaneous actuations in the same window, an external regime
//! change, and a provenance that is not a local intervention all make the
//! cause unidentifiable. A number of zero is reserved for "we measured no
//! effect"; unknown means we cannot say.

use serde::{Deserialize, Serialize};

use crate::engine::causal_graph::{ExternalEventKind, EXTERNAL_BLAME_PENALTY};
use crate::engine::decision_ledger::{ExternalContext, MeasurementWindow, ObservedOutcome};
use crate::engine::telemetry_medallion::{EvidenceProvenance, EvidenceTier, WorldStateDelta};

/// How sure we are that `effect` was caused by `action_id`.
///
/// `Unknown` is not `Known(0.0)`. Zero would read as "the action did nothing";
/// unknown means the window cannot support that claim either way.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AttributionConfidence {
    Unknown,
    Known(f64),
}

/// What else was true of the window, including the stored provenance and tier
/// so a later stage reads what quarantine wrote rather than re-deriving Gold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct AttributionContext {
    pub external: ExternalContext,
    pub provenance: EvidenceProvenance,
    pub tier: EvidenceTier,
}

/// An observed effect after deciding whether the named action caused it.
///
/// Produced only by [`attribute`]. The fields stay private so a later stage
/// cannot mint an attributed outcome from an execution receipt or a guessed
/// confidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct AttributedOutcome {
    action_id: u64,
    effect: WorldStateDelta,
    attribution_confidence: AttributionConfidence,
    confounders: Vec<ExternalEventKind>,
    competing_actions: Vec<u64>,
    context: AttributionContext,
}

impl AttributedOutcome {
    pub fn action_id(&self) -> u64 {
        self.action_id
    }

    pub fn effect(&self) -> WorldStateDelta {
        self.effect
    }

    pub fn attribution_confidence(&self) -> AttributionConfidence {
        self.attribution_confidence
    }

    pub fn confounders(&self) -> &[ExternalEventKind] {
        &self.confounders
    }

    pub fn competing_actions(&self) -> &[u64] {
        &self.competing_actions
    }

    pub fn context(&self) -> &AttributionContext {
        &self.context
    }

    /// A persisted attribution is a frozen record of the cohort that existed
    /// when an outcome closed. Keep it only when it still describes the
    /// measured outcome exactly; recomputing from a later, bounded cohort can
    /// otherwise turn forgotten competitors into artificial confidence.
    pub(crate) fn matches_observed(&self, outcome: &ObservedOutcome) -> bool {
        if self.action_id != outcome.action_id()
            || !self
                .effect
                .roundtrip_equivalent(outcome.observed_metrics().state_delta)
            || !self
                .context
                .external
                .roundtrip_equivalent(outcome.external_context())
            || self.context.provenance != outcome.provenance()
            || self.context.tier != outcome.tier()
            || self.confounders != confounders_from_external(outcome.external_context())
            || !self
                .competing_actions
                .iter()
                .all(|id| *id > 0 && *id != self.action_id)
            || self
                .competing_actions
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
        {
            return false;
        }

        let expected = if outcome.provenance() != EvidenceProvenance::ObservedLocal
            || outcome.external_context().workload_changed
        {
            AttributionConfidence::Unknown
        } else {
            let mut confidence = outcome.observed_metrics().quality;
            confidence = discount_for_confounders(confidence, &self.confounders);
            if outcome.intervention_overlap() || !self.competing_actions.is_empty() {
                confidence *= 1.0 - f64::from(EXTERNAL_BLAME_PENALTY);
            }
            AttributionConfidence::Known(confidence)
        };

        match (self.attribution_confidence, expected) {
            (AttributionConfidence::Unknown, AttributionConfidence::Unknown) => true,
            (AttributionConfidence::Known(actual), AttributionConfidence::Known(expected)) => {
                actual.is_finite() && (actual - expected).abs() <= f64::EPSILON
            }
            _ => false,
        }
    }
}

/// Attribute one measured window against the other windows that closed with it.
///
/// `cohort` is every `ObservedOutcome` in play for the same measurement
/// horizon, including `outcome` itself. Competitors are other action ids whose
/// windows overlap; they lower confidence. They do not take an equal share of
/// the measured effect.
pub fn attribute(outcome: &ObservedOutcome, cohort: &[ObservedOutcome]) -> AttributedOutcome {
    let provenance = outcome.provenance();
    let tier = outcome.tier();
    let external = outcome.external_context();
    let effect = outcome.observed_metrics().state_delta;
    let competing_actions = competing_action_ids(outcome, cohort);
    let confounders = confounders_from_external(external);
    let context = AttributionContext {
        external,
        provenance,
        tier,
    };

    // A synthetic or otherwise non-local window is not an intervention Apollo
    // dispatched. Bronze is the stored tier after quarantine; read it rather
    // than treating a proposed Gold as something we may believe.
    if provenance != EvidenceProvenance::ObservedLocal {
        debug_assert_eq!(tier, EvidenceTier::Bronze);
        return AttributedOutcome {
            action_id: outcome.action_id(),
            effect,
            attribution_confidence: AttributionConfidence::Unknown,
            confounders,
            competing_actions,
            context,
        };
    }

    // The two ends of the window are not comparable. Unknown, never zero:
    // zero would look like we measured no effect.
    if external.workload_changed {
        return AttributedOutcome {
            action_id: outcome.action_id(),
            effect,
            attribution_confidence: AttributionConfidence::Unknown,
            confounders,
            competing_actions,
            context,
        };
    }

    let mut confidence = outcome.observed_metrics().quality;
    confidence = discount_for_confounders(confidence, &confounders);
    if outcome.intervention_overlap() || !competing_actions.is_empty() {
        // Presence of rivals is a confounder of attribution, not a reason to
        // carve the measured effect into equal shares. Same discount the graph
        // already applies to a blamed edge.
        confidence *= 1.0 - f64::from(EXTERNAL_BLAME_PENALTY);
    }

    AttributedOutcome {
        action_id: outcome.action_id(),
        effect,
        attribution_confidence: AttributionConfidence::Known(confidence),
        confounders,
        competing_actions,
        context,
    }
}

fn competing_action_ids(outcome: &ObservedOutcome, cohort: &[ObservedOutcome]) -> Vec<u64> {
    let mut ids: Vec<u64> = cohort
        .iter()
        .filter(|other| {
            other.action_id() != outcome.action_id()
                && other.provenance() == EvidenceProvenance::ObservedLocal
                && windows_overlap(outcome.measurement_window(), other.measurement_window())
        })
        .map(ObservedOutcome::action_id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn windows_overlap(left: MeasurementWindow, right: MeasurementWindow) -> bool {
    left.opened_cycle < right.closed_cycle && right.opened_cycle < left.closed_cycle
}

fn confounders_from_external(external: ExternalContext) -> Vec<ExternalEventKind> {
    // Map the thermal movement C2 already recorded onto the event kind the
    // graph already discounts. Not a second model: same `ThermalThrottle` tag,
    // the same `EXTERNAL_BLAME_PENALTY`, and the same `THERMAL_CONFOUNDER_THRESHOLD`
    // telemetry_medallion.rs's own tier-quarantine confounder count uses — a
    // single quantized thermal-pressure step must not count as confounding
    // for one model and not the other.
    if external.thermal_shift.is_finite()
        && external.thermal_shift.abs() > THERMAL_CONFOUNDER_THRESHOLD
    {
        vec![ExternalEventKind::ThermalThrottle]
    } else {
        Vec::new()
    }
}

/// `thermal_score` (telemetry_medallion.rs) quantizes macOS thermal-pressure
/// levels to exactly `{0.0, 0.33, 0.66, 1.0}`, so a single-step transition
/// yields a shift of 0.33. That must not count as a thermal confounder; a
/// two-step-or-larger shift (0.66 or more) must. One number, named once, so
/// C2's confounder detection here and C3's tier-quarantine confounder count
/// in telemetry_medallion.rs cannot silently disagree about what counts as a
/// thermal confounder again.
pub const THERMAL_CONFOUNDER_THRESHOLD: f64 = 0.34;

fn discount_for_confounders(confidence: f64, confounders: &[ExternalEventKind]) -> f64 {
    if confounders.is_empty() {
        confidence
    } else {
        confidence * (1.0 - f64::from(EXTERNAL_BLAME_PENALTY))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{
        ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionId,
        DecisionLedger, TelemetryOutcomeSample,
    };
    use crate::engine::telemetry_medallion::TelemetryContextSummary;

    fn context(cycle: u64, memory_pressure: f64, workload: &str) -> TelemetryContextSummary {
        TelemetryContextSummary {
            cycle,
            timestamp_unix: 1_760_000_000 + cycle as i64,
            workload: workload.to_string(),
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
        provenance: EvidenceProvenance,
        proposed_tier: EvidenceTier,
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
                provenance,
                proposed_tier,
            ),
        )
        .expect("telemetry supplied both ends of a window")
    }

    fn applied_episode(
        ledger: &mut DecisionLedger,
        cycle: u64,
    ) -> crate::engine::decision_ledger::ResolvedDecisionEpisode {
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "freeze:background",
            "Slack:pid:412",
            cycle,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "sigstop returned 0",
        ));
        ledger.ingest_cycle_events(&mut events).remove(0)
    }

    fn known(confidence: AttributionConfidence) -> f64 {
        match confidence {
            AttributionConfidence::Known(value) => value,
            AttributionConfidence::Unknown => {
                panic!("this window should have been attributable")
            }
        }
    }

    #[test]
    fn simultaneous_actions_in_one_window_lower_confidence_not_split_credit() {
        let pre = context(10, 0.62, "idle");
        let post = context(13, 0.41, "idle");
        let first = measured(
            7,
            11,
            &pre,
            &post,
            EvidenceProvenance::ObservedLocal,
            EvidenceTier::Gold,
        );
        let second = measured(
            8,
            12,
            &pre,
            &post,
            EvidenceProvenance::ObservedLocal,
            EvidenceTier::Gold,
        );

        let solo = attribute(&first, &[first.clone()]);
        let together = attribute(&first, &[first.clone(), second]);

        assert!(
            known(together.attribution_confidence()) < known(solo.attribution_confidence()),
            "simultaneous actions in one window must lower attribution confidence"
        );
        assert_eq!(
            together.effect(),
            solo.effect(),
            "simultaneous actions must not split credit evenly"
        );
        assert_eq!(together.competing_actions(), &[8]);
    }

    #[test]
    fn a_window_with_an_external_regime_change_yields_unknown_not_zero() {
        let pre = context(10, 0.62, "idle");
        let post = context(13, 0.41, "build");
        let outcome = measured(
            7,
            11,
            &pre,
            &post,
            EvidenceProvenance::ObservedLocal,
            EvidenceTier::Gold,
        );
        assert!(
            outcome.external_context().workload_changed,
            "the two ends are not the same regime"
        );

        let attributed = attribute(&outcome, &[outcome.clone()]);

        assert_eq!(
            attributed.attribution_confidence(),
            AttributionConfidence::Unknown,
            "a window with an external regime change yields unknown, not zero"
        );
        assert_ne!(
            attributed.attribution_confidence(),
            AttributionConfidence::Known(0.0),
            "zero would look like we measured no effect"
        );
        assert_eq!(
            attributed.effect(),
            outcome.observed_metrics().state_delta,
            "unknown attribution must not erase the measurement"
        );
    }

    #[test]
    fn a_synthetic_outcome_is_not_an_intervention_we_may_believe() {
        let pre = context(10, 0.62, "idle");
        let post = context(13, 0.41, "idle");
        let outcome = measured(
            7,
            11,
            &pre,
            &post,
            EvidenceProvenance::SyntheticCounter,
            EvidenceTier::Gold,
        );
        assert_eq!(outcome.provenance(), EvidenceProvenance::SyntheticCounter);
        assert_eq!(
            outcome.tier(),
            EvidenceTier::Bronze,
            "quarantine already stored Bronze; attribution must read that tier"
        );

        let attributed = attribute(&outcome, &[outcome.clone()]);
        assert_eq!(
            attributed.attribution_confidence(),
            AttributionConfidence::Unknown
        );
        assert_eq!(
            attributed.context().provenance,
            EvidenceProvenance::SyntheticCounter
        );
        assert_eq!(attributed.context().tier, EvidenceTier::Bronze);
    }

    #[test]
    fn observed_outcome_reaches_attributed_outcome_through_the_ledger() {
        let mut ledger = DecisionLedger::new();
        let first = applied_episode(&mut ledger, 10);
        let second = applied_episode(&mut ledger, 10);
        let third = applied_episode(&mut ledger, 10);
        let pre = context(10, 0.62, "idle");
        let post = context(13, 0.41, "idle");
        let local = measured(
            7,
            first.id.0,
            &pre,
            &post,
            EvidenceProvenance::ObservedLocal,
            EvidenceTier::Gold,
        );
        let rival = measured(
            8,
            second.id.0,
            &pre,
            &post,
            EvidenceProvenance::ObservedLocal,
            EvidenceTier::Gold,
        );
        let synthetic = measured(
            9,
            third.id.0,
            &pre,
            &post,
            EvidenceProvenance::SyntheticCounter,
            EvidenceTier::Gold,
        );

        assert!(ledger.attach_observed_outcome(local.clone()));
        assert!(ledger.attach_observed_outcome(rival));
        assert!(ledger.attach_observed_outcome(synthetic));
        assert!(
            ledger
                .recent()
                .iter()
                .all(|episode| episode.envelope.attributed_outcome.is_none()),
            "attach records the measurement; attribution is a later step"
        );

        ledger.attribute_attached_outcomes();

        let attributed_local = ledger
            .recent()
            .iter()
            .find(|episode| episode.id == first.id)
            .and_then(|episode| episode.envelope.attributed_outcome.as_ref())
            .expect("the ledger consumer must produce an AttributedOutcome");
        assert_eq!(attributed_local.action_id(), local.action_id());
        assert_eq!(
            attributed_local.context().provenance,
            EvidenceProvenance::ObservedLocal
        );
        assert_eq!(attributed_local.context().tier, EvidenceTier::Gold);
        assert_eq!(attributed_local.competing_actions(), &[8]);
        assert!(
            known(attributed_local.attribution_confidence()) < local.observed_metrics().quality,
            "a second local action in the same window must lower confidence"
        );

        let attributed_synthetic = ledger
            .recent()
            .iter()
            .find(|episode| episode.id == third.id)
            .and_then(|episode| episode.envelope.attributed_outcome.as_ref())
            .expect("synthetic measurements are attributed as unknown, not dropped");
        assert_eq!(
            attributed_synthetic.context().provenance,
            EvidenceProvenance::SyntheticCounter
        );
        assert_eq!(attributed_synthetic.context().tier, EvidenceTier::Bronze);
        assert_eq!(
            attributed_synthetic.attribution_confidence(),
            AttributionConfidence::Unknown,
            "a synthetic provenance is not an intervention we may believe"
        );
    }

    /// `thermal_score` (telemetry_medallion.rs) quantizes macOS thermal
    /// pressure to exactly `{0.0, 0.33, 0.66, 1.0}`. A single-step transition
    /// therefore yields a `thermal_shift` of 0.33 — nonzero, but not a real
    /// confounder by C3's own tier-quarantine threshold (`> 0.34`). Before
    /// this fix, C2 flagged any nonzero shift as `ThermalThrottle`, so a
    /// one-band move was discounted here but not considered confounding by
    /// C3 — two models, one number apart.
    #[test]
    fn a_one_band_thermal_move_is_not_a_throttle_confounder() {
        let pre = context(10, 0.62, "idle");
        let mut post = context(13, 0.62, "idle");
        post.thermal_score = 0.33;
        let outcome = measured(
            7,
            11,
            &pre,
            &post,
            EvidenceProvenance::ObservedLocal,
            EvidenceTier::Gold,
        );
        assert_eq!(outcome.external_context().thermal_shift, 0.33);

        let attributed = attribute(&outcome, &[outcome.clone()]);
        assert_eq!(
            known(attributed.attribution_confidence()),
            outcome.observed_metrics().quality,
            "a one-band thermal move must not discount attribution confidence"
        );
        assert!(
            !attributed
                .confounders()
                .contains(&ExternalEventKind::ThermalThrottle),
            "a one-band move is not a ThermalThrottle confounder"
        );
    }

    /// A two-band move (e.g. `light`/`moderate` -> `critical`, 0.0 -> 1.0, or
    /// as here 0.0 -> 0.66) is the shape C3's own `> 0.34` threshold already
    /// treats as confounding. C2 must agree.
    #[test]
    fn a_two_band_thermal_move_is_still_a_throttle_confounder() {
        let pre = context(10, 0.62, "idle");
        let mut post = context(13, 0.62, "idle");
        post.thermal_score = 0.66;
        let outcome = measured(
            7,
            11,
            &pre,
            &post,
            EvidenceProvenance::ObservedLocal,
            EvidenceTier::Gold,
        );
        assert_eq!(outcome.external_context().thermal_shift, 0.66);

        let attributed = attribute(&outcome, &[outcome.clone()]);
        assert!(
            known(attributed.attribution_confidence()) < outcome.observed_metrics().quality,
            "a two-band thermal move must still discount attribution confidence"
        );
        assert!(
            attributed
                .confounders()
                .contains(&ExternalEventKind::ThermalThrottle),
            "a two-band move is still a ThermalThrottle confounder"
        );
    }
}

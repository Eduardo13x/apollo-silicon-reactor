//! `JaneliaShadowEvaluation` — a proposal meets its outcome, or fails closed.
//!
//! J3 stopped at a stored prediction: a [`JaneliaShadowProposal`] the ledger
//! can retrieve, and nothing that says whether it was right. This module is
//! the seam that finds out — correlating a proposal with the
//! [`ObservedOutcome`] (and, once C-side attribution has run, the
//! [`AttributedOutcome`]) for the *same* [`DecisionEnvelope`], and refusing to
//! answer rather than guessing when the pairing cannot be trusted.
//!
//! # Fail-closed, not silently dropped
//!
//! Mirrors the discipline already in this file's neighbours —
//! [`ObservedOutcome::validate`] and [`credit_assignment::attribute`] — rather
//! than inventing a new shape: every reason a pairing cannot be scored gets
//! its own named [`EvaluationRejection`] variant, and [`evaluate`] always
//! returns a record. `evaluable: false` is a finding, not an absence.
//!
//! # Observational, and only observational
//!
//! [`EvidenceKind`] has exactly one variant, [`EvidenceKind::Observational`].
//! Every evaluation this module produces compares Janelia's prediction to
//! Apollo's *actual* decision and the *actual* observed outcome — there is no
//! control arm here, so there is nothing to compare it against but what
//! really happened. A causal claim needs a real `MicroCanary`
//! control/treatment pair (causal-closed-loop campaign, C5+), which this
//! campaign does not build. See the `compile_fail` doctest on
//! [`EvidenceKind`] for the structural guarantee.
//!
//! # No manufactured baseline
//!
//! [`JaneliaShadowEvaluation`] cannot construct an [`ObservedOutcome`] or
//! [`AttributedOutcome`]. Those stay sealed to `telemetry_medallion` /
//! `credit_assignment` (C2). A struct literal from this module does not
//! compile:
//!
//! ```compile_fail,E0451
//! use apollo_engine::engine::credit_assignment::AttributedOutcome;
//! let _ = AttributedOutcome {
//!     action_id: 1,
//!     effect: Default::default(),
//!     attribution_confidence: Default::default(),
//!     confounders: vec![],
//!     competing_actions: vec![],
//!     context: Default::default(),
//! };
//! ```
//!
//! ```compile_fail,E0451
//! use apollo_engine::engine::decision_ledger::{
//!     DecisionId, MeasurementWindow, ObservedOutcome, TelemetryOutcomeSample,
//! };
//! use apollo_engine::engine::telemetry_medallion::{
//!     EvidenceProvenance, EvidenceTier, TelemetryContextSummary,
//! };
//! let pre = TelemetryContextSummary { cycle: 10, timestamp_unix: 10, ..Default::default() };
//! let post = TelemetryContextSummary { cycle: 13, timestamp_unix: 13, ..Default::default() };
//! let _ = ObservedOutcome::measured(
//!     7,
//!     DecisionId(7),
//!     TelemetryOutcomeSample {
//!         pre_state: &pre,
//!         post_state: &post,
//!         window: MeasurementWindow { opened_cycle: 10, closed_cycle: 13, horizon_cycles: 3 },
//!         utility_delta: 0.97,
//!         quality: 1.0,
//!         provenance: EvidenceProvenance::ObservedLocal,
//!         proposed_tier: EvidenceTier::Gold,
//!     },
//! );
//! ```

use serde::{Deserialize, Serialize};

use crate::engine::credit_assignment::{AttributedOutcome, AttributionConfidence};
use crate::engine::decision_ledger::{DecisionEnvelope, DecisionLifecycle, ObservedOutcome};
use crate::engine::janelia_proposal::JaneliaShadowProposal;
use crate::engine::janelia_runtime::JaneliaRecommendation;
use crate::engine::telemetry_medallion::WorldStateDelta;
use crate::engine::world_state::WorldIdentity;

/// How much evidentiary weight an evaluation carries.
///
/// Exactly one variant exists. `Causal` is not a variant this campaign can
/// construct — it only exists once a real `MicroCanary` control/treatment
/// pair produces it (causal-closed-loop campaign, C5+, not this one). Adding
/// it "for later" would silently promote every observational record already
/// on disk the moment it compiled, so it is not added:
///
/// ```compile_fail,E0599
/// use apollo_engine::engine::janelia_evaluation::EvidenceKind;
/// let _ = EvidenceKind::Causal;
/// ```
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceKind {
    #[default]
    Observational,
}

/// Why a proposal could not be scored against its outcome. Each reason is
/// named and, per J5, counted individually — none of them fold into a single
/// "unknown" the way [`credit_assignment::AttributionConfidence::Unknown`]
/// does, because J5 needs to tell "stale" apart from "wrong world" apart from
/// "no provenance" to detect broken wiring rather than a merely quiet one.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum EvaluationRejection {
    /// The [`WorldIdentity`] Janelia read at proposal time is not the one
    /// this evaluation runs under (`daemon_epoch`, `session_revision`,
    /// `capability_revision`, `workload_id`). Deliberately narrower than
    /// [`WorldIdentity::shares_authority_with`]: thermal/process revision and
    /// sleep/kill-switch state churn every cycle without ending the
    /// authority a shadow prediction was made under, so they must not count
    /// here.
    RevisionMismatch,
    /// The evaluation's own clock reads earlier than the proposal's
    /// `event_timestamp` — the data offered is stale relative to when the
    /// prediction was made, not merely old.
    TimestampRegression,
    /// The provenance stamped onto the proposal is missing or partial: no
    /// dataset name, no circuit hash, no runtime version, or a clock reading
    /// that was never taken.
    ProvenanceIncomplete,
    /// The proposal and the outcome do not name the same decision. Pairing
    /// them anyway would score one decision's prediction against a different
    /// decision's outcome.
    AmbiguousWindow,
}

/// Whether Janelia's recommendation matched what Apollo actually did.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum Agreement {
    Agreed,
    Disagreed,
}

/// What Janelia said. The ledger identity and the per-channel snapshot
/// already live on [`JaneliaShadowProposal`] itself and belong there, not
/// duplicated here — this is only the part evaluation compares against the
/// outcome.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct ProposalSummary {
    pub recommendation: JaneliaRecommendation,
    pub confidence: f64,
    pub expected_effect: WorldStateDelta,
}

/// What was actually measured — the raw window, or the causally-adjusted one
/// once attribution has run. Reuses [`WorldStateDelta`] and
/// [`AttributionConfidence`] rather than inventing parallel effect/confidence
/// representations.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum ObservedSummary {
    /// Only an [`ObservedOutcome`] was available: the raw window, before any
    /// attribution ran.
    Raw {
        effect: WorldStateDelta,
        quality: f64,
    },
    /// An [`AttributedOutcome`] was available for the same decision: the same
    /// effect [`credit_assignment::attribute`] does not adjust, but a
    /// confidence that now reflects confounders and competing actions
    /// instead of raw measurement quality.
    Attributed {
        effect: WorldStateDelta,
        confidence: AttributionConfidence,
    },
}

/// One correlation of a Janelia prediction with what actually happened.
///
/// Produced only by [`evaluate`] or [`from_envelope`] — always constructed,
/// never assembled from asserted fields, matching why
/// [`ObservedOutcome`]'s and [`JaneliaShadowProposal`]'s own fields are
/// private.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct JaneliaShadowEvaluation {
    proposal_summary: ProposalSummary,
    actual_decision: DecisionLifecycle,
    observed_summary: ObservedSummary,
    evaluable: bool,
    rejection: Option<EvaluationRejection>,
    agreement: Agreement,
    evidence_kind: EvidenceKind,
}

impl JaneliaShadowEvaluation {
    pub fn proposal_summary(&self) -> ProposalSummary {
        self.proposal_summary
    }

    pub fn actual_decision(&self) -> DecisionLifecycle {
        self.actual_decision
    }

    pub fn observed_summary(&self) -> ObservedSummary {
        self.observed_summary
    }

    /// Whether this pairing could be scored at all. `false` is a finding —
    /// see [`Self::rejection`] for which of the four reasons applied — never
    /// a silently dropped record.
    pub fn evaluable(&self) -> bool {
        self.evaluable
    }

    /// The named reason evaluation was refused, or `None` when it was not.
    pub fn rejection(&self) -> Option<EvaluationRejection> {
        self.rejection
    }

    pub fn agreement(&self) -> Agreement {
        self.agreement
    }

    /// Always [`EvidenceKind::Observational`] — there is no other value.
    pub fn evidence_kind(&self) -> EvidenceKind {
        self.evidence_kind
    }
}

/// Score one proposal against the outcome of the same decision.
///
/// `now_ms` is a reading of the same monotonic clock
/// [`crate::engine::janelia_proposal::JaneliaProvenance::stamp`] used to
/// stamp the proposal's own `event_timestamp` — the caller's `now`, not wall
/// time. `current_identity` is the [`WorldIdentity`] evaluation itself runs
/// under, read fresh rather than assumed equal to the proposal's.
///
/// Always returns a record: a pairing that cannot be scored is represented
/// with `evaluable: false` and a named [`EvaluationRejection`], never
/// withheld. See the module docs for why each of the four reasons exists.
pub fn evaluate(
    proposal: &JaneliaShadowProposal,
    current_identity: WorldIdentity,
    now_ms: u64,
    actual_decision: DecisionLifecycle,
    observed: &ObservedOutcome,
    attributed: Option<&AttributedOutcome>,
) -> JaneliaShadowEvaluation {
    let rejection = rejection_reason(proposal, current_identity, now_ms, observed);
    let proposal_summary = ProposalSummary {
        recommendation: proposal.recommendation(),
        confidence: proposal.confidence(),
        expected_effect: proposal.expected_effect(),
    };
    let observed_summary = match attributed {
        Some(attributed) => ObservedSummary::Attributed {
            effect: attributed.effect(),
            confidence: attributed.attribution_confidence(),
        },
        None => ObservedSummary::Raw {
            effect: observed.observed_metrics().state_delta,
            quality: observed.observed_metrics().quality,
        },
    };

    JaneliaShadowEvaluation {
        proposal_summary,
        actual_decision,
        observed_summary,
        evaluable: rejection.is_none(),
        rejection,
        agreement: agreement_between(proposal.recommendation(), actual_decision),
        evidence_kind: EvidenceKind::Observational,
    }
}

/// The same evaluation, read directly off a [`DecisionEnvelope`]: computed
/// only when both a `janelia_shadow_proposal` and an `observed_outcome` are
/// attached to it (and, when present, `attributed_outcome` is used too),
/// exactly as J3 stored them.
///
/// Returns `None` — not a fabricated evaluation — when either is missing,
/// including when the envelope the bounded queues held has already been
/// evicted or its restore-time sanitization dropped one of the two records.
/// That is the "ambiguous window" the spec names as never forcing an
/// evaluation: an evaluation needs both halves to exist before there is
/// anything to correlate at all.
pub fn from_envelope(
    envelope: &DecisionEnvelope,
    current_identity: WorldIdentity,
    now_ms: u64,
) -> Option<JaneliaShadowEvaluation> {
    let proposal = envelope.janelia_shadow_proposal.as_ref()?;
    let observed = envelope.observed_outcome.as_ref()?;
    Some(evaluate(
        proposal,
        current_identity,
        now_ms,
        envelope.lifecycle,
        observed,
        envelope.attributed_outcome.as_ref(),
    ))
}

fn rejection_reason(
    proposal: &JaneliaShadowProposal,
    current_identity: WorldIdentity,
    now_ms: u64,
    observed: &ObservedOutcome,
) -> Option<EvaluationRejection> {
    // Two records paired by a caller, not by the ledger's own lookup, must
    // still name the same decision — a defensive check for anything that
    // calls `evaluate` directly rather than through `from_envelope`.
    if proposal.decision_id() != observed.decision_id() {
        return Some(EvaluationRejection::AmbiguousWindow);
    }
    if !proposal.provenance().is_complete() {
        return Some(EvaluationRejection::ProvenanceIncomplete);
    }
    if now_ms < proposal.provenance().event_timestamp() {
        return Some(EvaluationRejection::TimestampRegression);
    }
    if !identity_matches(proposal.context_revision(), current_identity) {
        return Some(EvaluationRejection::RevisionMismatch);
    }
    None
}

/// The four fields the spec names, and only those four — see
/// [`EvaluationRejection::RevisionMismatch`] for why this is not
/// [`WorldIdentity::shares_authority_with`].
fn identity_matches(then: WorldIdentity, now: WorldIdentity) -> bool {
    then.daemon_epoch == now.daemon_epoch
        && then.session_revision == now.session_revision
        && then.capability_revision == now.capability_revision
        && then.workload_id == now.workload_id
}

fn agreement_between(
    recommendation: JaneliaRecommendation,
    actual: DecisionLifecycle,
) -> Agreement {
    let apollo_acted = matches!(actual, DecisionLifecycle::Applied);
    let janelia_endorsed = matches!(recommendation, JaneliaRecommendation::Intervene);
    if apollo_acted == janelia_endorsed {
        Agreement::Agreed
    } else {
        Agreement::Disagreed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{DecisionId, MeasurementWindow, TelemetryOutcomeSample};
    use crate::engine::janelia_proposal::JaneliaProvenance;
    use crate::engine::telemetry_medallion::{
        EvidenceProvenance, EvidenceTier, TelemetryContextSummary,
    };

    const LOAD_MS: u64 = 1_000;
    const EVENT_MS: u64 = 61_000;

    fn identity() -> WorldIdentity {
        WorldIdentity {
            daemon_epoch: 7_411,
            revision: 93,
            workload_id: 5,
            capability_revision: 2,
            thermal_revision: 3,
            process_revision: 4,
            session_revision: 6,
            kill_switch: false,
            sleeping: false,
        }
    }

    fn proposal_with(
        decision_id: DecisionId,
        context_revision: WorldIdentity,
    ) -> JaneliaShadowProposal {
        JaneliaShadowProposal::for_test(
            decision_id,
            JaneliaRecommendation::Intervene,
            0.6,
            WorldStateDelta {
                pressure: -0.2,
                ..WorldStateDelta::default()
            },
            context_revision,
            JaneliaProvenance::stamp(LOAD_MS, EVENT_MS),
        )
    }

    fn context(cycle: u64, memory_pressure: f64) -> TelemetryContextSummary {
        TelemetryContextSummary {
            cycle,
            timestamp_unix: 1_760_000_000 + cycle as i64,
            workload: "idle".to_string(),
            memory_pressure,
            fluidity_score: 1.0,
            ..TelemetryContextSummary::default()
        }
    }

    fn observed_outcome(decision_id: DecisionId) -> ObservedOutcome {
        let pre = context(10, 0.62);
        let post = context(13, 0.41);
        ObservedOutcome::measured(
            7,
            decision_id,
            TelemetryOutcomeSample::for_test(
                &pre,
                &post,
                MeasurementWindow {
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
        .expect("telemetry supplies both ends of the window")
    }

    /// User's claim #5 — a proposal correlates with its `ObservedOutcome`.
    #[test]
    fn a_proposal_correlates_with_its_observed_outcome() {
        let id = DecisionId(11);
        let proposal = proposal_with(id, identity());
        let observed = observed_outcome(id);

        let evaluation = evaluate(
            &proposal,
            identity(),
            EVENT_MS,
            DecisionLifecycle::Applied,
            &observed,
            None,
        );

        assert!(
            evaluation.evaluable(),
            "a matching proposal/outcome pair under an unmoved world must be evaluable"
        );
        assert_eq!(evaluation.rejection(), None);
        assert_eq!(
            evaluation.observed_summary(),
            ObservedSummary::Raw {
                effect: observed.observed_metrics().state_delta,
                quality: observed.observed_metrics().quality,
            },
            "with no attribution, the observed summary is the raw measurement"
        );
        assert_eq!(
            evaluation.proposal_summary().recommendation,
            JaneliaRecommendation::Intervene
        );
        assert_eq!(
            evaluation.evidence_kind(),
            EvidenceKind::Observational,
            "evidence_kind is always Observational"
        );
    }

    /// User's claim #6 — it evaluates against `AttributedOutcome` when
    /// present, and the causally-adjusted confidence replaces raw quality.
    #[test]
    fn it_evaluates_against_attributed_outcome_when_present() {
        let id = DecisionId(12);
        let proposal = proposal_with(id, identity());
        let observed = observed_outcome(id);
        let attributed =
            crate::engine::credit_assignment::attribute(&observed, &[observed.clone()]);

        let evaluation = evaluate(
            &proposal,
            identity(),
            EVENT_MS,
            DecisionLifecycle::Applied,
            &observed,
            Some(&attributed),
        );

        assert!(evaluation.evaluable());
        assert_eq!(
            evaluation.observed_summary(),
            ObservedSummary::Attributed {
                effect: attributed.effect(),
                confidence: attributed.attribution_confidence(),
            },
            "when attribution ran, the summary carries the attributed effect and confidence"
        );
    }

    /// User's claim #9 — stale data fails closed: the evaluation's own clock
    /// must not read earlier than the proposal's.
    #[test]
    fn stale_data_fails_closed() {
        let id = DecisionId(13);
        let proposal = proposal_with(id, identity());
        let observed = observed_outcome(id);

        let evaluation = evaluate(
            &proposal,
            identity(),
            EVENT_MS - 1,
            DecisionLifecycle::Applied,
            &observed,
            None,
        );

        assert!(!evaluation.evaluable());
        assert_eq!(
            evaluation.rejection(),
            Some(EvaluationRejection::TimestampRegression)
        );
        assert_eq!(
            evaluation.evidence_kind(),
            EvidenceKind::Observational,
            "a rejected evaluation is still recorded, not dropped, and still Observational"
        );
    }

    /// User's claim #10 — a `WorldIdentity` that moved on one of the four
    /// tracked fields fails closed.
    #[test]
    fn revision_mismatch_fails_closed() {
        let id = DecisionId(14);
        let proposal = proposal_with(id, identity());
        let observed = observed_outcome(id);
        let moved = WorldIdentity {
            capability_revision: identity().capability_revision + 1,
            ..identity()
        };

        let evaluation = evaluate(
            &proposal,
            moved,
            EVENT_MS,
            DecisionLifecycle::Applied,
            &observed,
            None,
        );

        assert!(!evaluation.evaluable());
        assert_eq!(
            evaluation.rejection(),
            Some(EvaluationRejection::RevisionMismatch)
        );
    }

    /// A field outside the spec's tracked four (`thermal_revision`, here) must
    /// not itself trigger a revision mismatch — the check is deliberately
    /// narrower than `WorldIdentity::shares_authority_with`.
    #[test]
    fn a_field_outside_the_tracked_four_does_not_trigger_a_mismatch() {
        let id = DecisionId(15);
        let proposal = proposal_with(id, identity());
        let observed = observed_outcome(id);
        let thermal_moved = WorldIdentity {
            thermal_revision: identity().thermal_revision + 5,
            ..identity()
        };

        let evaluation = evaluate(
            &proposal,
            thermal_moved,
            EVENT_MS,
            DecisionLifecycle::Applied,
            &observed,
            None,
        );

        assert!(evaluation.evaluable());
        assert_eq!(evaluation.rejection(), None);
    }

    /// User's claim #11 — incomplete provenance earns no credit.
    #[test]
    fn incomplete_provenance_earns_no_credit() {
        let id = DecisionId(16);
        let proposal = JaneliaShadowProposal::for_test(
            id,
            JaneliaRecommendation::Intervene,
            0.6,
            WorldStateDelta::default(),
            identity(),
            JaneliaProvenance::incomplete_for_test(EVENT_MS),
        );
        let observed = observed_outcome(id);

        let evaluation = evaluate(
            &proposal,
            identity(),
            EVENT_MS,
            DecisionLifecycle::Applied,
            &observed,
            None,
        );

        assert!(!evaluation.evaluable());
        assert_eq!(
            evaluation.rejection(),
            Some(EvaluationRejection::ProvenanceIncomplete)
        );
    }

    /// A proposal and an outcome naming different decisions must not be
    /// paired into one evaluation.
    #[test]
    fn a_proposal_and_an_outcome_for_different_decisions_is_an_ambiguous_window() {
        let proposal = proposal_with(DecisionId(20), identity());
        let observed = observed_outcome(DecisionId(21));

        let evaluation = evaluate(
            &proposal,
            identity(),
            EVENT_MS,
            DecisionLifecycle::Applied,
            &observed,
            None,
        );

        assert!(!evaluation.evaluable());
        assert_eq!(
            evaluation.rejection(),
            Some(EvaluationRejection::AmbiguousWindow)
        );
    }

    /// `from_envelope` is computed only when both records are attached to the
    /// same envelope; it never forces one into existence.
    #[test]
    fn from_envelope_is_none_when_either_record_is_missing() {
        let mut envelope = DecisionEnvelope::default();
        assert_eq!(from_envelope(&envelope, identity(), EVENT_MS), None);

        let id = DecisionId(30);
        envelope.id = id;
        envelope.janelia_shadow_proposal = Some(proposal_with(id, identity()));
        assert_eq!(
            from_envelope(&envelope, identity(), EVENT_MS),
            None,
            "a proposal with no observed outcome yet must not be forced into an evaluation"
        );

        envelope.observed_outcome = Some(observed_outcome(id));
        envelope.lifecycle = DecisionLifecycle::Applied;
        let evaluation = from_envelope(&envelope, identity(), EVENT_MS)
            .expect("both records are attached, so an evaluation is computed");
        assert!(evaluation.evaluable());
    }

    /// User's claim #13 — evidence_kind is always Observational, for both an
    /// evaluable and a fail-closed record.
    #[test]
    fn evidence_kind_is_always_observational() {
        let id = DecisionId(40);
        let proposal = proposal_with(id, identity());
        let observed = observed_outcome(id);

        for (now, expect_evaluable) in [(EVENT_MS, true), (EVENT_MS - 1, false)] {
            let evaluation = evaluate(
                &proposal,
                identity(),
                now,
                DecisionLifecycle::Applied,
                &observed,
                None,
            );
            assert_eq!(evaluation.evaluable(), expect_evaluable);
            assert_eq!(evaluation.evidence_kind(), EvidenceKind::Observational);
        }
    }

    #[test]
    fn agreement_reflects_whether_apollo_acted_on_the_recommendation() {
        let id = DecisionId(50);
        let proposal = proposal_with(id, identity()); // recommends Intervene
        let observed = observed_outcome(id);

        let applied = evaluate(
            &proposal,
            identity(),
            EVENT_MS,
            DecisionLifecycle::Applied,
            &observed,
            None,
        );
        assert_eq!(applied.agreement(), Agreement::Agreed);

        let rejected = evaluate(
            &proposal,
            identity(),
            EVENT_MS,
            DecisionLifecycle::Rejected,
            &observed,
            None,
        );
        assert_eq!(rejected.agreement(), Agreement::Disagreed);
    }
}

//! A Lab comparison is not yet knowledge.
//!
//! `PairGoldRecord` remains the compatibility artefact the daemon already
//! drains. This type is what moves forward: two attributed arms, compared,
//! still untrusted. Survival decides later whether anything may believe it.

use serde::{Deserialize, Serialize};

use crate::engine::credit_assignment::{
    AttributedOutcome, AttributionConfidence, AttributionContext,
};
use crate::engine::telemetry_medallion::{ActuatorFamily, EvidenceProvenance, WorldStateDelta};

/// Identity of one comparison. Distinct from the experiment that produced it;
/// C6 may later emit more than one candidate from the same experiment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EvidenceId(pub u128);

/// Stable causal identity for independent replications of the same Lab arm.
/// The experiment id identifies one randomized comparison; this key identifies
/// what was actually replicated so later adverse evidence can challenge an
/// older promotion without contaminating unrelated actions or strata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceReplicationKey {
    family: ActuatorFamily,
    action_key: String,
    stratum_hash: u64,
}

impl EvidenceReplicationKey {
    pub fn try_new(
        family: ActuatorFamily,
        action_key: impl Into<String>,
        stratum_hash: u64,
    ) -> Option<Self> {
        let action_key = action_key.into();
        (!action_key.is_empty() && action_key.len() <= 320 && stratum_hash != 0).then_some(Self {
            family,
            action_key,
            stratum_hash,
        })
    }

    pub fn structurally_valid(&self) -> bool {
        !self.action_key.is_empty() && self.action_key.len() <= 320 && self.stratum_hash != 0
    }

    /// Stable compact identity used by persisted Survival component evidence.
    /// The full key remains on the Lab candidate; Survival stores the digest so
    /// its bounded `Copy` proof can still establish independent replications
    /// across restart without retaining another action string.
    pub fn fingerprint(&self) -> u128 {
        fn fnv(seed: u64, bytes: impl IntoIterator<Item = u8>) -> u64 {
            bytes.into_iter().fold(seed, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
            })
        }
        let family = self.family.as_str().as_bytes().iter().copied();
        let action = self.action_key.as_bytes().iter().copied();
        let stratum = self.stratum_hash.to_le_bytes();
        let left = fnv(
            fnv(fnv(0xcbf2_9ce4_8422_2325, family.clone()), action.clone()),
            stratum,
        );
        let right = fnv(
            fnv(fnv(0x8422_2325_cbf2_9ce4, family), action),
            self.stratum_hash.to_be_bytes(),
        );
        (u128::from(left) << 64) | u128::from(right)
    }
}

/// A comparison of a treatment arm against its control. Produced by the Lab
/// after both arms have an [`AttributedOutcome`]. It does not enter as trusted:
/// a candidate is a claim awaiting Survival, not an edge the world model may
/// use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct EvidenceCandidate {
    evidence_id: EvidenceId,
    experiment_id: u128,
    intervention: AttributedOutcome,
    baseline: AttributedOutcome,
    observed_effect: WorldStateDelta,
    confidence: f64,
    repetitions: u32,
    contradictions: u32,
    environment_context: AttributionContext,
    #[serde(default)]
    replication_key: Option<EvidenceReplicationKey>,
}

impl EvidenceCandidate {
    /// Compare two attributed arms. Returns `None` when the treatment is not
    /// an intervention we may believe: unknown attribution, a non-local
    /// provenance, or a control arm that is itself unknown. A comparison
    /// whose treatment arm is Unknown is not knowledge.
    pub fn from_attributed_pair(
        experiment_id: u128,
        treatment: &AttributedOutcome,
        control: &AttributedOutcome,
    ) -> Option<Self> {
        if treatment.context().provenance != EvidenceProvenance::ObservedLocal {
            return None;
        }
        let AttributionConfidence::Known(treatment_confidence) = treatment.attribution_confidence()
        else {
            return None;
        };
        let AttributionConfidence::Known(control_confidence) = control.attribution_confidence()
        else {
            return None;
        };
        Some(Self {
            evidence_id: EvidenceId(experiment_id),
            experiment_id,
            intervention: treatment.clone(),
            baseline: control.clone(),
            observed_effect: treatment.effect().minus(control.effect()),
            confidence: treatment_confidence.min(control_confidence),
            repetitions: 1,
            contradictions: 0,
            environment_context: treatment.context().clone(),
            replication_key: None,
        })
    }

    pub fn with_replication_key(mut self, key: EvidenceReplicationKey) -> Self {
        self.replication_key = Some(key);
        self
    }

    /// A candidate is not trusted by construction. C7 is where an edge may
    /// earn that label; this type cannot.
    pub fn is_trusted(&self) -> bool {
        false
    }

    pub fn evidence_id(&self) -> EvidenceId {
        self.evidence_id
    }

    pub fn experiment_id(&self) -> u128 {
        self.experiment_id
    }

    pub fn intervention(&self) -> &AttributedOutcome {
        &self.intervention
    }

    pub fn baseline(&self) -> &AttributedOutcome {
        &self.baseline
    }

    pub fn observed_effect(&self) -> WorldStateDelta {
        self.observed_effect
    }

    pub fn confidence(&self) -> f64 {
        self.confidence
    }

    pub fn repetitions(&self) -> u32 {
        self.repetitions
    }

    pub fn contradictions(&self) -> u32 {
        self.contradictions
    }

    pub fn environment_context(&self) -> &AttributionContext {
        &self.environment_context
    }

    pub fn replication_key(&self) -> Option<&EvidenceReplicationKey> {
        self.replication_key.as_ref()
    }

    pub fn replication_fingerprint(&self) -> Option<u128> {
        self.replication_key
            .as_ref()
            .map(EvidenceReplicationKey::fingerprint)
    }

    /// Promotion's own structural gate. Survival already judged the candidate;
    /// this rejects records that cannot be stored as durable evidence.
    pub fn structurally_valid(&self) -> bool {
        self.evidence_id.0 != 0
            && self.experiment_id != 0
            && self.intervention.action_id() != 0
            && self.confidence.is_finite()
            && (0.0..=1.0).contains(&self.confidence)
            && self.repetitions > 0
            && self
                .replication_key
                .as_ref()
                .is_none_or(EvidenceReplicationKey::structurally_valid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{
        ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionId,
        DecisionLedger, MeasurementWindow, ObservedOutcome, TelemetryOutcomeSample,
    };
    use crate::engine::exploration_scheduler::{
        ActionClass, ExplorationArm, ExplorationContext, ExplorationOrigin, HardwareIdentity,
    };
    use crate::engine::microexperiment_lab::{
        ArmKind, ExecutionClosure, HorizonClosure, MicroexperimentLab, PairCandidate, PairEndpoint,
        PairGates, PairProgress, RollbackClosure,
    };
    use crate::engine::telemetry_medallion::{
        EvidenceProvenance, EvidenceTier, TelemetryContextSummary,
    };

    fn origin() -> ExplorationOrigin {
        ExplorationOrigin {
            installation_id: 0xA110,
            hardware: HardwareIdentity {
                p_core_count: 4,
                e_core_count: 6,
                ram_gib: 16,
            },
        }
    }

    fn qos_candidate(sequence: u64) -> PairCandidate {
        PairCandidate {
            sequence,
            origin: origin(),
            family: crate::engine::telemetry_medallion::ActuatorFamily::InteractionQos,
            action_class: ActionClass::InteractionForeground,
            treatment_arm: ExplorationArm::InteractionQosStandard,
            context: ExplorationContext::Interactive,
            action_key: "interaction_qos:foreground@standard".to_string(),
            stratum_hash: 0x51,
            horizon_cycles: 12,
            washout_cycles: 3,
            minimum_effect_micros: 500,
        }
    }

    fn endpoint(
        candidate: &PairCandidate,
        arm: ArmKind,
        decision_id: u64,
        utility: i64,
    ) -> PairEndpoint {
        PairEndpoint {
            arm,
            origin: candidate.origin,
            family: candidate.family,
            action_class: candidate.action_class,
            context: candidate.context,
            action_key: candidate.action_key.clone(),
            stratum_hash: candidate.stratum_hash,
            horizon_cycles: candidate.horizon_cycles,
            decision_id,
            observed_local: true,
            synthetic: false,
            execution: match arm {
                ArmKind::Control => ExecutionClosure::NoOp,
                ArmKind::Treatment => ExecutionClosure::Applied,
            },
            horizon: HorizonClosure::Complete,
            rollback: RollbackClosure::Succeeded,
            utility_micros: utility,
        }
    }

    fn record_closed_gold(
        lab: &mut MicroexperimentLab,
        candidate: &PairCandidate,
        control_decision_id: u64,
        treatment_decision_id: u64,
    ) {
        let assignment = lab
            .propose(candidate.clone(), PairGates::healthy_enabled())
            .expect("pair admitted");
        let first = match assignment.first {
            ArmKind::Control => endpoint(candidate, ArmKind::Control, control_decision_id, 1_000),
            ArmKind::Treatment => {
                endpoint(candidate, ArmKind::Treatment, treatment_decision_id, 2_000)
            }
        };
        assert_eq!(
            lab.record_endpoint(assignment.id, first).unwrap(),
            PairProgress::Washout
        );
        assert_eq!(
            lab.advance_washout(assignment.id, candidate.washout_cycles)
                .unwrap(),
            PairProgress::AwaitingComplement
        );
        let second = match assignment.second {
            ArmKind::Control => endpoint(candidate, ArmKind::Control, control_decision_id, 1_000),
            ArmKind::Treatment => {
                endpoint(candidate, ArmKind::Treatment, treatment_decision_id, 2_000)
            }
        };
        assert_eq!(
            lab.record_endpoint(assignment.id, second).unwrap(),
            PairProgress::ReadyToClose
        );
        lab.close_pair(assignment.id).expect("gold closed");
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

    fn measured(
        action_id: u64,
        decision_id: DecisionId,
        pre: &TelemetryContextSummary,
        post: &TelemetryContextSummary,
        provenance: EvidenceProvenance,
        proposed_tier: EvidenceTier,
    ) -> ObservedOutcome {
        ObservedOutcome::measured(
            action_id,
            decision_id,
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

    fn attributed_pair(
        treatment_provenance: EvidenceProvenance,
        treatment_tier: EvidenceTier,
    ) -> (MicroexperimentLab, DecisionLedger, DecisionId, DecisionId) {
        let mut ledger = DecisionLedger::new();
        let control_episode = applied_episode(&mut ledger, 10);
        let treatment_episode = applied_episode(&mut ledger, 20);
        let mut lab = MicroexperimentLab::cold_start(origin());
        record_closed_gold(
            &mut lab,
            &qos_candidate(1),
            control_episode.id.0,
            treatment_episode.id.0,
        );

        let control_pre = context(10, 0.62);
        let control_post = context(13, 0.55);
        let treatment_pre = context(20, 0.62);
        let treatment_post = context(23, 0.41);
        assert!(ledger.attach_observed_outcome(measured(
            7,
            control_episode.id,
            &control_pre,
            &control_post,
            EvidenceProvenance::ObservedLocal,
            EvidenceTier::Gold,
        )));
        assert!(ledger.attach_observed_outcome(measured(
            8,
            treatment_episode.id,
            &treatment_pre,
            &treatment_post,
            treatment_provenance,
            treatment_tier,
        )));
        ledger.attribute_attached_outcomes();
        (lab, ledger, control_episode.id, treatment_episode.id)
    }

    /// Test B. A Lab result does not enter as trusted.
    #[test]
    fn a_lab_result_does_not_enter_as_trusted() {
        let (mut lab, ledger, control_id, treatment_id) =
            attributed_pair(EvidenceProvenance::ObservedLocal, EvidenceTier::Gold);

        let gold = lab.drain_pair_gold();
        assert_eq!(gold.len(), 1, "PairGoldRecord remains for compatibility");
        assert_eq!(gold[0].control_decision_id, control_id.0);
        assert_eq!(gold[0].treatment_decision_id, treatment_id.0);

        let treatment = ledger
            .attributed_outcome(treatment_id)
            .expect("read attribution from the ledger after attach");
        let control = ledger
            .attributed_outcome(control_id)
            .expect("control arm is attributed too");
        assert!(
            matches!(
                treatment.attribution_confidence(),
                AttributionConfidence::Known(_)
            ),
            "the treatment arm of Test B is a local intervention we may compare"
        );
        let expected_effect = treatment.effect().minus(control.effect());
        assert_ne!(
            expected_effect,
            WorldStateDelta::default(),
            "the two arms measured different effects"
        );

        lab.consider_attributed_pairs(&ledger);
        let candidates = lab.drain_evidence_candidates();
        assert_eq!(
            candidates.len(),
            1,
            "AttributedOutcome (treatment) + control arm must produce an EvidenceCandidate"
        );
        let candidate = &candidates[0];
        assert!(
            !candidate.is_trusted(),
            "A Lab result does not enter as trusted"
        );
        assert_eq!(candidate.experiment_id(), gold[0].id.0);
        assert_eq!(candidate.intervention().action_id(), treatment.action_id());
        assert_eq!(candidate.baseline().action_id(), control.action_id());
        assert_eq!(
            candidate.observed_effect(),
            expected_effect,
            "observed_effect is the comparison of the two attributed arms, not PairGoldRecord.effect_micros"
        );
        assert_eq!(
            lab.drain_evidence_candidates().len(),
            0,
            "drain is destructive"
        );
    }

    #[test]
    fn a_comparison_whose_treatment_arm_is_unknown_is_not_knowledge() {
        let (mut lab, ledger, _, treatment_id) =
            attributed_pair(EvidenceProvenance::SyntheticCounter, EvidenceTier::Gold);
        let treatment = ledger
            .attributed_outcome(treatment_id)
            .expect("synthetic windows are still attributed, as unknown");
        assert_eq!(
            treatment.attribution_confidence(),
            AttributionConfidence::Unknown
        );

        lab.consider_attributed_pairs(&ledger);
        assert!(
            lab.drain_evidence_candidates().is_empty(),
            "a comparison whose treatment arm is Unknown is not knowledge"
        );
    }
}

//! Diagnostic-only Lab issuer → Ledger → utility proof.
//! A Lab PairId is NOT a MicroCanary ExperimentId. None of these records
//! authorize an actuator, advance a Lab phase or unlock causal Gold.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::engine::decision_ledger::{
    ExecutionDisposition, ReceiptAttribution, ResolvedDecisionEpisode,
};
use crate::engine::exploration_scheduler::{
    ActionClass, ExplorationArm, ExplorationContext, ExplorationOrigin, ProbeCorrelation,
};
pub use crate::engine::lab_randomization::LabPartition;
use crate::engine::lab_randomization::{LabAllocationReceipt, LabRandomizationPlan};
use crate::engine::microexperiment_actions::{
    canonical_action_key, family_horizon_cycles, parse_action_key,
};
use crate::engine::microexperiment_endpoints::EndpointUtilitySample;
use crate::engine::microexperiment_lab::{
    ArmKind, ExecutionClosure, HorizonClosure, LabPhase, PairDirective, PairId, RollbackClosure,
    TimedPairEndpoint,
};
use crate::engine::telemetry_medallion::ActuatorFamily;
use crate::engine::telemetry_medallion::LabWindowBaseline;

const SCHEMA: u16 = 1;

/// QoS restoration is a child receipt. The counts must match the disposition;
/// a partial rollback is never `Reverted`.
pub fn witnessed_lab_qos_restoration(
    issue: &LabArmIssue,
    source: &str,
    detail: &str,
    disposition: ExecutionDisposition,
) -> bool {
    if issue.family != ActuatorFamily::InteractionQos
        || issue.arm != ArmKind::Treatment
        || source != "acceleration-lease"
    {
        return false;
    }
    let Some((effects, skips)) = detail
        .strip_prefix("lab treatment: rollback ")
        .and_then(|value| value.split_once(" effects; identity_skips="))
    else {
        return false;
    };
    let Some((restored, required)) = effects.split_once('/') else {
        return false;
    };
    let (Ok(restored), Ok(required), Ok(skips)) = (
        restored.parse::<u64>(),
        required.parse::<u64>(),
        skips.parse::<u64>(),
    ) else {
        return false;
    };
    if required > 4096
        || restored > required
        || skips > 4096
        || detail
            != format!(
                "lab treatment: rollback {restored}/{required} effects; identity_skips={skips}"
            )
    {
        return false;
    }
    let verified = if required == 0 {
        ExecutionDisposition::NoOp
    } else if restored == required && skips == 0 {
        ExecutionDisposition::Reverted
    } else {
        ExecutionDisposition::Failed
    };
    disposition == verified
}
const MAX_ARMS: usize = 48;
const MAX_UTILITY: i64 = 1_000_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabArmIssue {
    pub pair_id: PairId,
    pub arm: ArmKind,
    pub correlation: ProbeCorrelation,
    pub origin: ExplorationOrigin,
    pub daemon_epoch: u64,
    pub family: ActuatorFamily,
    pub action_class: ActionClass,
    pub treatment_arm: ExplorationArm,
    pub context: ExplorationContext,
    pub action_key: String,
    pub stratum_hash: u64,
    pub policy_version: u32,
    pub phase: LabPhase,
    pub partition: LabPartition,
    /// Present only when the Lab committed a seeded pair-level assignment
    /// *before* issuing either arm. None on legacy and Shadow.
    #[serde(default)]
    pub prospective_allocation: Option<LabAllocationReceipt>,
    pub issued_cycle: u64,
    pub horizon_cycles: u64,
    pub washout_cycles: u32,
    pub expires_cycle: u64,
}

impl LabArmIssue {
    /// Only a mutable directive with a nonce already minted by the Lab may
    /// enter the journal. This code never synthesizes a control from Shadow.
    pub fn from_directive(
        d: &PairDirective,
        origin: ExplorationOrigin,
        epoch: u64,
        phase: LabPhase,
    ) -> Option<Self> {
        if d.observe_only || phase == LabPhase::Shadow {
            return None;
        }
        let sequence = d.pair_id.0 as u64;
        // Deterministic preallocation is exposed honestly as *planned*, not
        // randomized. Future operator-approved experiments need a real RNG.
        let partition = d
            .prospective_allocation
            .map(|r| r.partition)
            .unwrap_or_else(|| {
                if sequence.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(19) % 5 == 0 {
                    LabPartition::Holdout
                } else {
                    LabPartition::Train
                }
            });
        let issue = Self {
            pair_id: d.pair_id,
            arm: d.arm,
            correlation: d.issuer_correlation?,
            origin,
            daemon_epoch: epoch,
            family: d.family,
            action_class: d.action_class,
            treatment_arm: d.treatment_arm,
            context: d.context,
            action_key: d.action_key.clone(),
            stratum_hash: d.stratum_hash,
            policy_version: 1,
            phase,
            partition,
            prospective_allocation: d.prospective_allocation,
            issued_cycle: d.issued_cycle,
            horizon_cycles: d.complete_not_before_cycle.checked_sub(d.issued_cycle)?,
            washout_cycles: d.washout_cycles,
            expires_cycle: d.expires_after_cycle,
        };
        issue.valid().then_some(issue)
    }

    pub fn valid(&self) -> bool {
        let correlation = self.correlation.0;
        self.origin.is_known()
            && self.pair_id.0 >> 64 == u128::from(self.origin.installation_id)
            && (self.pair_id.0 as u64) != 0
            && self.daemon_epoch != 0
            && (1_u64 << 62..1_u64 << 63).contains(&correlation)
            && ((correlation >> 32) & 0x3fff_ffff) == (self.origin.installation_id & 0x3fff_ffff)
            && (correlation as u32) != 0
            && self.phase != LabPhase::Shadow
            && self.policy_version != 0
            && self.washout_cycles > 0
            && self.washout_cycles <= 120
            && self.stratum_hash != 0
            && self.issued_cycle != 0
            && self
                .expires_cycle
                .checked_sub(self.issued_cycle)
                .is_some_and(|delta| delta >= self.horizon_cycles && delta <= 10_000)
            && self.action_key.len() <= 96
            && parse_action_key(&self.action_key)
                .ok()
                .is_some_and(|action| {
                    action.family == self.family && action.action_class == self.action_class
                })
            && canonical_action_key(self.family, self.action_class, self.treatment_arm)
                == Some(self.action_key.as_str())
            && family_horizon_cycles(self.family).map(u64::from) == Some(self.horizon_cycles)
            && self.prospective_allocation.is_none_or(|allocation| {
                allocation.structural_valid()
                    && allocation.pair_id == self.pair_id
                    && allocation.origin == self.origin
                    && allocation.epoch == self.daemon_epoch
                    && allocation.stratum_hash == self.stratum_hash
                    && allocation.partition == self.partition
                    && allocation.phase_eligible(self.phase)
            })
            && (self.prospective_allocation.is_some()
                || self.partition
                    == if (self.pair_id.0 as u64)
                        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                        .rotate_left(19)
                        % 5
                        == 0
                    {
                        LabPartition::Holdout
                    } else {
                        LabPartition::Train
                    })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArmRecord {
    issued: LabArmIssue,
    decision_id: Option<u64>,
    receipt_cycle: Option<u64>,
    disposition: Option<ExecutionDisposition>,
    #[serde(default)]
    receipt_reason: String,
    measured_cycle: Option<u64>,
    utility_micros: Option<i64>,
    #[serde(default)]
    baseline: Option<LabWindowBaseline>,
    /// QoS treatment stays unmeasured until the owner restore child is bound
    /// to the original Applied DecisionId. Absent on Markov and on control.
    #[serde(default)]
    restore_decision_id: Option<u64>,
    censor: Option<String>,
}

impl ArmRecord {
    fn measured(&self) -> bool {
        self.decision_id.is_some()
            && self.receipt_cycle.is_some()
            && self.measured_cycle.is_some()
            && self.utility_micros.is_some()
            && self.censor.is_none()
            && (self.issued.arm != ArmKind::Treatment
                || self.issued.family != ActuatorFamily::InteractionQos
                || self.restore_decision_id.is_some())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LabPairProofPersisted {
    pub schema_version: u16,
    pub origin: ExplorationOrigin,
    /// Duplicate defensive witness: checked against the Lab's persisted plan
    /// by the daemon, and never used to grant actuation/Gold on restore.
    #[serde(default)]
    audit_plan: Option<LabRandomizationPlan>,
    entries: VecDeque<ArmRecord>,
    pub rejected_total: u64,
    pub censored_total: u64,
    pub replayed_total: u64,
    pub shadow_directives_skipped: u64,
}

impl LabPairProofPersisted {
    pub fn audit_plan(&self) -> Option<LabRandomizationPlan> {
        self.audit_plan
    }
    pub fn valid_for(&self, origin: ExplorationOrigin) -> bool {
        if self.schema_version == 0 {
            return self.entries.is_empty();
        }
        if self.schema_version != SCHEMA
            || !origin.is_known()
            || self.origin != origin
            || self.entries.len() > MAX_ARMS
            || self
                .audit_plan
                .is_some_and(|plan| !plan.valid() || plan.origin() != origin)
        {
            return false;
        }
        let mut issued = BTreeSet::new();
        let mut roles = BTreeSet::new();
        let mut decisions = BTreeSet::new();
        self.entries.iter().all(|r| {
            r.issued.valid()
                && r.issued.prospective_allocation.is_none_or(|allocation| {
                    self.audit_plan
                        .is_some_and(|plan| plan.verifies(&allocation))
                })
                && r.issued.origin == origin
                && issued.insert((r.issued.daemon_epoch, r.issued.correlation.0))
                && roles.insert((r.issued.daemon_epoch, r.issued.pair_id, r.issued.arm as u8))
                && r.decision_id
                    .is_none_or(|id| id != 0 && decisions.insert((r.issued.daemon_epoch, id)))
                && r.receipt_cycle.is_some() == r.disposition.is_some()
                && r.decision_id.is_some() == r.receipt_cycle.is_some()
                && r.receipt_cycle
                    .is_none_or(|c| c >= r.issued.issued_cycle && c <= r.issued.expires_cycle)
                && r.measured_cycle.is_some() == r.utility_micros.is_some()
                && r.measured_cycle.is_none_or(|c| {
                    c.checked_sub(r.issued.issued_cycle) == Some(r.issued.horizon_cycles)
                        && c <= r.issued.expires_cycle
                        && r.receipt_cycle.is_some_and(|receipt| receipt <= c)
                })
                && r.utility_micros
                    .is_none_or(|v| (-MAX_UTILITY..=MAX_UTILITY).contains(&v))
                && r.baseline.as_ref().is_none_or(|b| {
                    b.decision_id != 0
                        && r.decision_id == Some(b.decision_id)
                        && b.opened_cycle >= r.issued.issued_cycle
                        && b.opened_cycle <= r.issued.issued_cycle.saturating_add(2)
                        // Legacy checkpoints permitted a baseline from an
                        // earlier context cycle. Keep their history readable;
                        // restore explicitly censors it instead of granting
                        // experimental comparability or dropping the journal.
                        && b.context_cycle <= b.opened_cycle
                        && b.workload.len() <= 64
                        && !b.workload.chars().any(char::is_control)
                        && b.quality_milli <= 1000
                        && b.instantaneous_power_watts
                            .is_none_or(|w| w.is_finite() && (0.0..=1000.0).contains(&w))
                })
                && r.receipt_reason.len() <= 80
                && !r.receipt_reason.chars().any(char::is_control)
                && r.restore_decision_id.is_none_or(|id| {
                    id != 0
                        && r.decision_id.is_some_and(|parent| parent != id)
                        && r.issued.family == ActuatorFamily::InteractionQos
                        && r.issued.arm == ArmKind::Treatment
                })
                && r.censor
                    .as_deref()
                    .is_none_or(|s| s.len() <= 48 && !s.chars().any(char::is_control))
        })
    }

    pub fn trim_oldest_for_checkpoint(&mut self) -> bool {
        let Some(old) = self.entries.pop_front() else {
            return false;
        };
        if !old.measured() && old.censor.is_none() {
            self.censored_total = self.censored_total.saturating_add(1);
        }
        true
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LabProofExample {
    pub pair_id: String,
    pub arm: String,
    pub partition: String,
    pub allocation_fingerprint: Option<u64>,
    pub prospective_assignment: bool,
    pub baseline_workload: String,
    pub baseline_source_epoch: u64,
    pub baseline_quality_milli: Option<u16>,
    pub baseline_power_watts: Option<f64>,
    pub baseline_perceptual_proxy: bool,
    pub correlation: u64,
    pub decision_id: Option<u64>,
    pub daemon_epoch: u64,
    pub action_key: String,
    pub stratum_hash: u64,
    pub issued_cycle: u64,
    pub horizon_cycles: u64,
    pub washout_cycles: u32,
    pub expires_cycle: u64,
    pub disposition: String,
    pub recorded_reason: String,
    pub measured_cycle: Option<u64>,
    pub utility_micros: Option<i64>,
    pub censor: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LabPairProofStatus {
    pub schema_version: u16,
    pub daemon_epoch: u64,
    pub retained_arms: u64,
    pub joined_decisions: u64,
    pub measured_arms: u64,
    pub comparable_pairs_internal: u64,
    pub negative_pairs_internal: u64,
    pub train_arms: u64,
    pub planned_holdout_arms: u64,
    pub prospective_arms_audited: u64,
    pub legacy_unrandomized_arms: u64,
    pub baseline_records: u64,
    pub baseline_comparable_pairs: u64,
    pub censored_retained: u64,
    pub censored_total: u64,
    pub rejected_total: u64,
    pub replayed_total: u64,
    pub shadow_directives_skipped: u64,
    pub censor_reasons: BTreeMap<String, u64>,
    pub examples: Vec<LabProofExample>,
    pub randomization_verified: bool,
    pub lab_gold_unlocked: bool,
    pub blocker: String,
}

#[derive(Debug, Clone)]
pub struct LabPairProof {
    origin: ExplorationOrigin,
    epoch: u64,
    state: LabPairProofPersisted,
}

impl LabPairProof {
    pub fn new(origin: ExplorationOrigin, epoch: u64) -> Self {
        Self {
            origin,
            epoch,
            state: LabPairProofPersisted {
                schema_version: SCHEMA,
                origin,
                ..Default::default()
            },
        }
    }

    pub fn restore(origin: ExplorationOrigin, epoch: u64, state: LabPairProofPersisted) -> Self {
        if epoch == 0 || !state.valid_for(origin) || state.schema_version == 0 {
            return Self::new(origin, epoch);
        }
        let mut journal = Self {
            origin,
            epoch,
            state,
        };
        for r in &mut journal.state.entries {
            if r.baseline
                .as_ref()
                .is_some_and(|baseline| baseline.context_cycle != baseline.opened_cycle)
                && r.censor.is_none()
            {
                r.censor = Some("restored-stale-baseline".into());
                journal.state.censored_total = journal.state.censored_total.saturating_add(1);
            }
            if r.issued.daemon_epoch != epoch && !r.measured() && r.censor.is_none() {
                r.censor = Some("restart-pending-quarantined".into());
                journal.state.censored_total = journal.state.censored_total.saturating_add(1);
            }
        }
        journal
    }

    pub fn persisted(&self) -> LabPairProofPersisted {
        self.state.clone()
    }

    /// Attach the already persisted Lab plan before any evidence arrives.
    /// A journal cannot retroactively make preexisting arm outcomes randomized.
    pub fn register_allocation_plan(&mut self, plan: LabRandomizationPlan) -> bool {
        if !plan.valid()
            || plan.origin() != self.origin
            || plan.epoch() != self.epoch
            || !self.state.entries.is_empty()
            || self.state.audit_plan.is_some()
        {
            return false;
        }
        self.state.audit_plan = Some(plan);
        true
    }

    /// The one gate a future Lab endpoint consumer must pass. An adapter's
    /// action/time match alone can never qualify an endpoint for Gold.
    pub fn verified_endpoint(&self, endpoint: &TimedPairEndpoint) -> bool {
        self.state.entries.iter().any(|r| {
            r.issued.daemon_epoch == self.epoch
                && r.measured()
                && r.issued.pair_id == endpoint.pair_id
                && r.issued.arm == endpoint.endpoint.arm
                && r.issued.origin == endpoint.endpoint.origin
                && r.issued.family == endpoint.endpoint.family
                && r.issued.action_class == endpoint.endpoint.action_class
                && r.issued.context == endpoint.endpoint.context
                && r.issued.action_key == endpoint.endpoint.action_key
                && r.issued.stratum_hash == endpoint.endpoint.stratum_hash
                && r.issued.issued_cycle == endpoint.issued_cycle
                && r.measured_cycle == Some(endpoint.completed_cycle)
                && r.decision_id == Some(endpoint.endpoint.decision_id)
                && r.utility_micros == Some(endpoint.endpoint.utility_micros)
                && endpoint.endpoint.horizon == HorizonClosure::Complete
                && !endpoint.endpoint.synthetic
                && endpoint.endpoint.observed_local
                && match r.issued.arm {
                    ArmKind::Control => {
                        endpoint.endpoint.execution == ExecutionClosure::NoOp
                            && endpoint.endpoint.rollback == RollbackClosure::NotRequiredNonKernel
                    }
                    ArmKind::Treatment => {
                        endpoint.endpoint.execution == ExecutionClosure::Applied
                            && match r.issued.family {
                                ActuatorFamily::MarkovPrewarm => {
                                    endpoint.endpoint.rollback
                                        == RollbackClosure::NotRequiredNonKernel
                                }
                                ActuatorFamily::InteractionQos => {
                                    r.restore_decision_id.is_some()
                                        && endpoint.endpoint.rollback == RollbackClosure::Succeeded
                                }
                                _ => false,
                            }
                    }
                }
        })
    }

    pub fn observe_directives(&mut self, directives: &[PairDirective], phase: LabPhase) {
        for directive in directives {
            let Some(issue) =
                LabArmIssue::from_directive(directive, self.origin, self.epoch, phase)
            else {
                if directive.observe_only {
                    self.state.shadow_directives_skipped =
                        self.state.shadow_directives_skipped.saturating_add(1);
                } else {
                    self.state.rejected_total = self.state.rejected_total.saturating_add(1);
                }
                continue;
            };
            self.issue(issue);
        }
    }

    pub fn issue(&mut self, issued: LabArmIssue) -> bool {
        if self.epoch == 0
            || !issued.valid()
            || issued.daemon_epoch != self.epoch
            || issued.origin != self.origin
            || issued.prospective_allocation.is_some_and(|allocation| {
                !self
                    .state
                    .audit_plan
                    .is_some_and(|plan| plan.verifies(&allocation))
            })
        {
            self.state.rejected_total = self.state.rejected_total.saturating_add(1);
            return false;
        }
        if let Some(old) = self.state.entries.iter().find(|r| {
            r.issued.daemon_epoch == self.epoch
                && (r.issued.correlation == issued.correlation
                    || (r.issued.pair_id == issued.pair_id && r.issued.arm == issued.arm))
        }) {
            if old.issued == issued {
                self.state.replayed_total = self.state.replayed_total.saturating_add(1);
            } else {
                self.state.rejected_total = self.state.rejected_total.saturating_add(1);
            }
            return false;
        }
        if self.state.entries.len() >= MAX_ARMS {
            self.state.trim_oldest_for_checkpoint();
        }
        self.state.entries.push_back(ArmRecord {
            issued,
            decision_id: None,
            receipt_cycle: None,
            disposition: None,
            receipt_reason: String::new(),
            measured_cycle: None,
            utility_micros: None,
            baseline: None,
            restore_decision_id: None,
            censor: None,
        });
        true
    }

    /// Persist only a baseline the Medallion captured before this exact
    /// DecisionId's outcome. Missing/old-epoch/poor-quality baselines remain
    /// visible but cannot make a pair Gold or a claimed UX/energy benefit.
    pub fn observe_baseline(&mut self, baseline: LabWindowBaseline) -> bool {
        let Some(record) = self.state.entries.iter_mut().find(|r| {
            r.issued.daemon_epoch == self.epoch && r.decision_id == Some(baseline.decision_id)
        }) else {
            return false;
        };
        if record.censor.is_some()
            || record.measured_cycle.is_some()
            || record.baseline.is_some()
            || baseline.decision_id == 0
            || baseline.opened_cycle < record.issued.issued_cycle
            || baseline.opened_cycle > record.issued.issued_cycle.saturating_add(2)
            || baseline.context_cycle != baseline.opened_cycle
            || baseline.workload.is_empty()
            || baseline.workload.len() > 64
            || baseline.workload.chars().any(char::is_control)
            || baseline.quality_milli > 1000
            || baseline
                .instantaneous_power_watts
                .is_some_and(|w| !w.is_finite() || !(0.0..=1000.0).contains(&w))
        {
            return false;
        }
        record.baseline = Some(baseline);
        true
    }

    pub fn observe_decisions(&mut self, episodes: &[ResolvedDecisionEpisode]) {
        for episode in episodes {
            let Some(correlation) = episode.envelope.ledger_correlation else {
                continue;
            };
            let Some(index) = self.state.entries.iter().position(|r| {
                r.issued.daemon_epoch == self.epoch
                    && r.issued.correlation.ledger_correlation_id() == correlation
            }) else {
                continue;
            };
            let duplicated_id = self.state.entries.iter().enumerate().any(|(i, r)| {
                i != index
                    && r.issued.daemon_epoch == self.epoch
                    && (r.decision_id == Some(episode.id.0)
                        || r.restore_decision_id == Some(episode.id.0))
            });
            if self.state.entries[index].censor.is_some() {
                continue;
            }
            if self.bind_qos_restoration(index, episode, duplicated_id) {
                continue;
            }
            let record = &mut self.state.entries[index];
            let accepted = !episode.envelope.empirical_conflict
                && episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                    receipt.receipt_id != 0
                        && receipt
                            .attribution
                            .as_ref()
                            .is_some_and(ReceiptAttribution::grants_local_authority)
                        && receipt.observed_cycle >= record.issued.issued_cycle
                        && receipt.observed_cycle <= record.issued.expires_cycle
                        && episode.envelope.proposed_cycle == record.issued.issued_cycle
                        && (record.issued.arm != ArmKind::Control
                            || episode.envelope.lab_holdout_honoured)
                        && match record.issued.arm {
                            ArmKind::Control => {
                                receipt.disposition == ExecutionDisposition::Blocked
                            }
                            // QoS requires a separately authenticated rollback,
                            // not an Applied receipt alone. Stay descriptive there.
                            ArmKind::Treatment => {
                                matches!(
                                    record.issued.family,
                                    ActuatorFamily::MarkovPrewarm | ActuatorFamily::InteractionQos
                                ) && receipt.disposition == ExecutionDisposition::Applied
                                    && episode.envelope.hierarchy.parent.is_none()
                            }
                        }
                })
                && episode.id.0 != 0
                && record.decision_id.is_none()
                && !duplicated_id
                && episode.envelope.action_key == record.issued.action_key
                && episode.envelope.lab_issuer.as_ref() == Some(&record.issued);
            if !accepted {
                record.censor = Some(
                    if duplicated_id {
                        "duplicate-decision-id"
                    } else {
                        "unverified-local-receipt"
                    }
                    .into(),
                );
                self.state.censored_total = self.state.censored_total.saturating_add(1);
                self.state.rejected_total = self.state.rejected_total.saturating_add(1);
                continue;
            }
            if let Some(receipt) = episode.envelope.receipt.as_ref() {
                record.decision_id = Some(episode.id.0);
                record.receipt_cycle = Some(receipt.observed_cycle);
                record.disposition = Some(receipt.disposition);
                record.receipt_reason = receipt
                    .detail
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(80)
                    .collect();
            }
        }
    }

    /// Returns true when this episode was consumed as a QoS restore child.
    /// An Applied receipt alone never reaches this path.
    fn bind_qos_restoration(
        &mut self,
        index: usize,
        episode: &ResolvedDecisionEpisode,
        duplicated_id: bool,
    ) -> bool {
        let issued = self.state.entries[index].issued.clone();
        if issued.family != ActuatorFamily::InteractionQos || issued.arm != ArmKind::Treatment {
            return false;
        }
        let Some(receipt) = episode.envelope.receipt.as_ref() else {
            return false;
        };
        let shaped = episode.envelope.hierarchy.parent.is_some()
            || matches!(
                receipt.disposition,
                ExecutionDisposition::Reverted
                    | ExecutionDisposition::Failed
                    | ExecutionDisposition::NoOp
            );
        if !shaped {
            return false;
        }
        let parent = self.state.entries[index].decision_id;
        let accepted = !duplicated_id
            && episode.id.0 != 0
            && parent.is_some()
            && episode.envelope.hierarchy.parent.map(|id| id.0) == parent
            && parent != Some(episode.id.0)
            && self.state.entries[index]
                .restore_decision_id
                .is_none_or(|prior| prior == episode.id.0)
            && episode.envelope.lab_issuer.as_ref() == Some(&issued)
            && episode.envelope.ledger_correlation
                == Some(issued.correlation.ledger_correlation_id())
            && episode.envelope.action_key == issued.action_key
            && episode.envelope.proposed_cycle == receipt.observed_cycle
            && receipt.observed_cycle > issued.issued_cycle
            && receipt.observed_cycle <= issued.expires_cycle
            && receipt.observed_cycle < issued.issued_cycle.saturating_add(issued.horizon_cycles)
            && receipt.receipt_id != 0
            && !episode.envelope.empirical_conflict
            && receipt.disposition == ExecutionDisposition::Reverted
            && receipt.attribution.as_ref().is_some_and(|attribution| {
                matches!(attribution, ReceiptAttribution::Local { source }
                if witnessed_lab_qos_restoration(
                    &issued,
                    source,
                    &receipt.detail,
                    receipt.disposition,
                ))
            });
        if accepted {
            self.state.entries[index].restore_decision_id = Some(episode.id.0);
        } else {
            self.state.entries[index].censor = Some("unverified-qos-restoration".into());
            self.state.censored_total = self.state.censored_total.saturating_add(1);
            self.state.rejected_total = self.state.rejected_total.saturating_add(1);
        }
        true
    }

    pub fn observe_utilities(&mut self, samples: &[EndpointUtilitySample], cycle: u64) {
        for sample in samples {
            let Some(r) = self.state.entries.iter_mut().find(|r| {
                r.issued.daemon_epoch == self.epoch
                    // The Medallion opens windows on the *actual Ledger
                    // DecisionId*. Its emitter's correlation is only the
                    // pre-decision join key, never the measurement key.
                    && r.decision_id == Some(sample.decision_id)
            }) else {
                continue;
            };
            if r.censor.is_some() {
                continue;
            }
            if r.measured()
                && r.measured_cycle == Some(sample.resolved_cycle)
                && r.utility_micros == Some(sample.utility_micros)
                && !sample.confounded
            {
                self.state.replayed_total = self.state.replayed_total.saturating_add(1);
                continue;
            }
            if r.decision_id.is_none()
                || r.measured_cycle.is_some()
                || sample.confounded
                || sample.resolved_cycle > cycle
                || sample.resolved_cycle > r.issued.expires_cycle
                || sample.resolved_cycle.checked_sub(r.issued.issued_cycle)
                    != Some(r.issued.horizon_cycles)
                || r.receipt_cycle.is_none_or(|c| c > sample.resolved_cycle)
                || !(-MAX_UTILITY..=MAX_UTILITY).contains(&sample.utility_micros)
            {
                r.censor = Some("invalid-or-confounded-window".into());
                self.state.censored_total = self.state.censored_total.saturating_add(1);
                continue;
            }
            r.measured_cycle = Some(sample.resolved_cycle);
            r.utility_micros = Some(sample.utility_micros);
        }
    }

    pub fn expire(&mut self, cycle: u64) {
        for r in &mut self.state.entries {
            if r.issued.daemon_epoch == self.epoch
                && !r.measured()
                && r.censor.is_none()
                && cycle > r.issued.expires_cycle
            {
                r.censor = Some("issuer-ttl-expired".into());
                self.state.censored_total = self.state.censored_total.saturating_add(1);
            }
        }
    }

    pub fn snapshot(&self) -> LabPairProofStatus {
        let mut result = LabPairProofStatus {
            schema_version: SCHEMA,
            daemon_epoch: self.epoch,
            retained_arms: self.state.entries.len() as u64,
            censored_total: self.state.censored_total,
            rejected_total: self.state.rejected_total,
            replayed_total: self.state.replayed_total,
            shadow_directives_skipped: self.state.shadow_directives_skipped,
            randomization_verified: false,
            lab_gold_unlocked: false,
            blocker: "no-randomized-lab-issuer-to-actuator-and-direct-user-metrics".into(),
            ..Default::default()
        };
        let mut pairs = BTreeMap::<(u64, PairId), [Option<&ArmRecord>; 2]>::new();
        for r in &self.state.entries {
            if r.baseline.is_some() {
                result.baseline_records += 1;
            }
            if r.decision_id.is_some() {
                result.joined_decisions += 1;
            }
            if r.measured() {
                result.measured_arms += 1;
            }
            match r.issued.partition {
                LabPartition::Train => result.train_arms += 1,
                LabPartition::Holdout => result.planned_holdout_arms += 1,
            }
            if r.issued.prospective_allocation.is_some() {
                result.prospective_arms_audited += 1;
            } else {
                result.legacy_unrandomized_arms += 1;
            }
            if let Some(reason) = &r.censor {
                result.censored_retained += 1;
                *result.censor_reasons.entry(reason.clone()).or_default() += 1;
            }
            if r.decision_id.is_some() || r.censor.is_some() {
                result.examples.push(LabProofExample {
                    pair_id: format!("{:032x}", r.issued.pair_id.0),
                    arm: match r.issued.arm {
                        ArmKind::Control => "control",
                        ArmKind::Treatment => "treatment",
                    }
                    .into(),
                    partition: match r.issued.partition {
                        LabPartition::Train => "train",
                        LabPartition::Holdout => "holdout-planned",
                    }
                    .into(),
                    allocation_fingerprint: r
                        .issued
                        .prospective_allocation
                        .map(|a| a.seed_fingerprint),
                    prospective_assignment: r.issued.prospective_allocation.is_some(),
                    baseline_workload: r
                        .baseline
                        .as_ref()
                        .map_or(String::new(), |b| b.workload.clone()),
                    baseline_source_epoch: r.baseline.as_ref().map_or(0, |b| b.source_epoch),
                    baseline_quality_milli: r.baseline.as_ref().map(|b| b.quality_milli),
                    baseline_power_watts: r
                        .baseline
                        .as_ref()
                        .and_then(|b| b.instantaneous_power_watts),
                    baseline_perceptual_proxy: r
                        .baseline
                        .as_ref()
                        .is_some_and(|b| b.perceptual_proxy_available),
                    correlation: r.issued.correlation.ledger_correlation_id(),
                    decision_id: r.decision_id,
                    daemon_epoch: r.issued.daemon_epoch,
                    action_key: r.issued.action_key.clone(),
                    stratum_hash: r.issued.stratum_hash,
                    issued_cycle: r.issued.issued_cycle,
                    horizon_cycles: r.issued.horizon_cycles,
                    washout_cycles: r.issued.washout_cycles,
                    expires_cycle: r.issued.expires_cycle,
                    disposition: r
                        .disposition
                        .map_or("none".into(), |v| format!("{v:?}").to_ascii_lowercase()),
                    recorded_reason: r.receipt_reason.clone(),
                    measured_cycle: r.measured_cycle,
                    utility_micros: r.utility_micros,
                    censor: r.censor.clone().unwrap_or_default(),
                });
                if result.examples.len() > 8 {
                    result.examples.remove(0);
                }
            }
            if r.measured() && r.issued.daemon_epoch == self.epoch {
                pairs
                    .entry((r.issued.daemon_epoch, r.issued.pair_id))
                    .or_insert([None, None])[usize::from(r.issued.arm == ArmKind::Treatment)] =
                    Some(r);
            }
        }
        for (_, pair) in pairs {
            let [Some(c), Some(t)] = pair else {
                continue;
            };
            let a = &c.issued;
            let b = &t.issued;
            if a.action_key != b.action_key
                || a.family != b.family
                || a.action_class != b.action_class
                || a.treatment_arm != b.treatment_arm
                || a.context != b.context
                || a.stratum_hash != b.stratum_hash
                || a.policy_version != b.policy_version
                || a.phase != b.phase
                || a.partition != b.partition
                || a.prospective_allocation != b.prospective_allocation
                || a.horizon_cycles != b.horizon_cycles
                || a.washout_cycles != b.washout_cycles
            {
                continue;
            }
            let c_end = c.measured_cycle.unwrap_or(0);
            let t_end = t.measured_cycle.unwrap_or(0);
            if a.issued_cycle < t_end && b.issued_cycle < c_end {
                continue;
            }
            let carryover = if a.issued_cycle <= b.issued_cycle {
                b.issued_cycle.checked_sub(c_end)
            } else {
                a.issued_cycle.checked_sub(t_end)
            };
            if carryover.is_none_or(|gap| gap < u64::from(a.washout_cycles)) {
                continue;
            }
            result.comparable_pairs_internal += 1;
            if let (Some(cb), Some(tb)) = (c.baseline.as_ref(), t.baseline.as_ref()) {
                if cb.source_epoch != 0
                    && cb.source_epoch == tb.source_epoch
                    && cb.context_cycle == cb.opened_cycle
                    && tb.context_cycle == tb.opened_cycle
                    && cb.workload == tb.workload
                    && cb.quality_milli >= 850
                    && tb.quality_milli >= 850
                    && a.prospective_allocation.is_some()
                    && a.prospective_allocation == b.prospective_allocation
                {
                    result.baseline_comparable_pairs += 1;
                }
            }
            if t.utility_micros.unwrap_or(0) < c.utility_micros.unwrap_or(0) {
                result.negative_pairs_internal += 1;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{
        ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
    };
    use crate::engine::exploration_scheduler::{
        ActionClass, ExplorationArm, ExplorationContext, HardwareIdentity,
    };
    use crate::engine::lab_randomization::LabRandomizationPlan;
    use crate::engine::microexperiment_lab::{
        ExecutionClosure, MicroexperimentLab, PairCandidate, PairEndpoint, PairGates, PairProgress,
        RollbackClosure, TimedEndpointDisposition,
    };

    fn origin() -> ExplorationOrigin {
        ExplorationOrigin {
            installation_id: 43,
            hardware: HardwareIdentity {
                p_core_count: 4,
                e_core_count: 4,
                ram_gib: 8,
            },
        }
    }

    fn candidate() -> PairCandidate {
        PairCandidate {
            sequence: 8,
            origin: origin(),
            family: ActuatorFamily::MarkovPrewarm,
            action_class: ActionClass::MarkovPredictedApp,
            treatment_arm: ExplorationArm::MarkovCacheOnly,
            context: ExplorationContext::Background,
            action_key: "markov_prewarm:predicted_app".into(),
            stratum_hash: 99,
            horizon_cycles: 120,
            washout_cycles: 3,
            minimum_effect_micros: 500,
        }
    }

    fn lab() -> MicroexperimentLab {
        let mut lab = MicroexperimentLab::cold_start(origin());
        lab.force_phase_for_test(LabPhase::Canary);
        lab.propose(candidate(), PairGates::healthy_enabled())
            .unwrap();
        lab
    }

    fn receipt(
        ledger: &mut DecisionLedger,
        issue: &LabArmIssue,
        authenticated: bool,
        honoured: bool,
    ) -> ResolvedDecisionEpisode {
        let outcome = if issue.arm == ArmKind::Control {
            ActuatorDecisionOutcome::Blocked
        } else {
            ActuatorDecisionOutcome::Applied
        };
        let mut event = ActuatorDecisionEvent::local(
            issue.action_key.clone(),
            "app:opaque",
            issue.issued_cycle,
            outcome,
            "lab-actor-test",
            "actual local action/holdout simulated",
        )
        .with_correlation(issue.correlation.ledger_correlation_id());
        if authenticated {
            event = event.with_lab_issuer(Some(issue.clone()), honoured);
        }
        let mut events = CycleDecisionEvents::default();
        events.push(event);
        ledger.ingest_cycle_events(&mut events).remove(0)
    }

    fn qos_restore(
        ledger: &mut DecisionLedger,
        issue: &LabArmIssue,
        parent: crate::engine::decision_ledger::DecisionId,
    ) -> ResolvedDecisionEpisode {
        let event = ActuatorDecisionEvent::local(
            issue.action_key.clone(),
            "pid:7",
            issue.issued_cycle + 1,
            ActuatorDecisionOutcome::Reverted,
            "acceleration-lease",
            "lab treatment: rollback 1/1 effects; identity_skips=0",
        )
        .with_correlation(issue.correlation.ledger_correlation_id())
        .with_lab_restoration(Some(issue.clone()), Some(parent));
        let mut events = CycleDecisionEvents::default();
        events.push(event);
        ledger.ingest_cycle_events(&mut events).remove(0)
    }

    fn sample(issue: &LabArmIssue, decision_id: u64, utility: i64) -> EndpointUtilitySample {
        EndpointUtilitySample {
            decision_id,
            utility_micros: utility,
            resolved_cycle: issue.issued_cycle + issue.horizon_cycles,
            confounded: false,
        }
    }

    fn lab_endpoint(d: &PairDirective, decision_id: u64, utility: i64) -> TimedPairEndpoint {
        TimedPairEndpoint {
            pair_id: d.pair_id,
            issued_cycle: d.issued_cycle,
            completed_cycle: d.complete_not_before_cycle,
            endpoint: PairEndpoint {
                arm: d.arm,
                origin: origin(),
                family: d.family,
                action_class: d.action_class,
                context: d.context,
                action_key: d.action_key.clone(),
                stratum_hash: d.stratum_hash,
                horizon_cycles: 120,
                decision_id,
                observed_local: true,
                synthetic: false,
                execution: if d.arm == ArmKind::Control {
                    ExecutionClosure::NoOp
                } else {
                    ExecutionClosure::Applied
                },
                horizon: HorizonClosure::Complete,
                rollback: RollbackClosure::NotRequiredNonKernel,
                utility_micros: utility,
            },
        }
    }

    #[test]
    fn shadow_remains_natural_not_a_fake_control_and_real_issuer_is_distinct() {
        let mut shadow = MicroexperimentLab::cold_start(origin());
        shadow
            .evaluate_shadow(candidate(), PairGates::healthy_enabled())
            .unwrap();
        let shadow_directives = shadow.issue_shadow_arms(10, PairGates::healthy_enabled());
        assert_eq!(shadow_directives.len(), 1);
        assert!(shadow_directives[0].observe_only);
        assert!(shadow_directives[0].issuer_correlation.is_none());
        let mut proof = LabPairProof::new(origin(), 778);
        proof.observe_directives(&shadow_directives, LabPhase::Shadow);
        assert_eq!(proof.snapshot().retained_arms, 0);
        assert_eq!(proof.snapshot().shadow_directives_skipped, 1);
        assert!(!proof.snapshot().lab_gold_unlocked);

        let mut lab = lab();
        let arm = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .remove(0);
        let issue = LabArmIssue::from_directive(&arm, origin(), 778, LabPhase::Canary).unwrap();
        assert!(issue.valid());
        assert_ne!(
            issue.correlation.ledger_correlation_id(),
            issue.pair_id.0 as u64
        );
        assert_eq!(issue.pair_id, arm.pair_id);
        assert!(proof.issue(issue.clone()));
        assert!(!proof.issue(issue));
        assert_eq!(proof.snapshot().replayed_total, 1);
        assert_eq!(proof.snapshot().joined_decisions, 0);
    }

    #[test]
    fn real_lab_pair_control_first_treatment_after_washout_binds_two_ids_without_gold() {
        let mut lab = lab();
        let gates = PairGates::healthy_enabled();
        let first = lab.issue_ready_arms(10, gates).remove(0);
        assert_eq!(first.arm, ArmKind::Control);
        let issued_a =
            LabArmIssue::from_directive(&first, origin(), 778, LabPhase::Canary).unwrap();
        let mut proof = LabPairProof::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        proof.issue(issued_a.clone());
        let control = receipt(&mut ledger, &issued_a, true, true);
        assert_ne!(control.id.0, issued_a.correlation.ledger_correlation_id());
        proof.observe_decisions(&[control.clone()]);
        proof.observe_utilities(&[sample(&issued_a, control.id.0, 150_000)], 130);
        assert!(proof.verified_endpoint(&lab_endpoint(&first, control.id.0, 150_000)));
        assert!(matches!(
            lab.record_timed_endpoint(lab_endpoint(&first, control.id.0, 150_000)),
            Ok(TimedEndpointDisposition::Progress(PairProgress::Washout))
        ));
        let mut second = None;
        for cycle in 131..=150 {
            lab.advance_cycle(cycle, cycle, gates);
            if let Some(directive) = lab.issue_ready_arms(cycle, gates).pop() {
                second = Some(directive);
                break;
            }
        }
        let second = second.expect("complement after washout");
        assert_eq!(second.arm, ArmKind::Treatment);
        assert!(second.issued_cycle >= first.complete_not_before_cycle);
        let issued_b =
            LabArmIssue::from_directive(&second, origin(), 778, LabPhase::Canary).unwrap();
        assert_ne!(issued_a.correlation, issued_b.correlation);
        assert_eq!(issued_a.pair_id, issued_b.pair_id);
        assert!(proof.issue(issued_b.clone()));
        let treatment = receipt(&mut ledger, &issued_b, true, false);
        assert_ne!(control.id, treatment.id);
        proof.observe_decisions(&[treatment.clone()]);
        let negative = sample(&issued_b, treatment.id.0, -220_000);
        proof.observe_utilities(&[negative], negative.resolved_cycle);
        assert!(proof.verified_endpoint(&lab_endpoint(&second, treatment.id.0, -220_000)));
        let status = proof.snapshot();
        assert_eq!(status.joined_decisions, 2);
        assert_eq!(status.measured_arms, 2);
        assert_eq!(status.comparable_pairs_internal, 1);
        assert_eq!(status.negative_pairs_internal, 1);
        assert_eq!(status.train_arms + status.planned_holdout_arms, 2);
        assert!(!status.randomization_verified);
        assert!(!status.lab_gold_unlocked);
    }

    #[test]
    fn missing_issuer_and_control_not_honoured_censor_instead_of_gold() {
        let mut lab = lab();
        let first = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .remove(0);
        let issue = LabArmIssue::from_directive(&first, origin(), 778, LabPhase::Canary).unwrap();
        let mut ledger = DecisionLedger::new();
        let mut no_witness = LabPairProof::new(origin(), 778);
        assert!(no_witness.issue(issue.clone()));
        no_witness.observe_decisions(&[receipt(&mut ledger, &issue, false, true)]);
        assert_eq!(no_witness.snapshot().joined_decisions, 0);
        assert_eq!(no_witness.snapshot().censored_retained, 1);
        let mut refused = LabPairProof::new(origin(), 778);
        refused.issue(issue.clone());
        refused.observe_decisions(&[receipt(&mut ledger, &issue, true, false)]);
        assert_eq!(refused.snapshot().joined_decisions, 0);
        assert_eq!(refused.snapshot().censored_retained, 1);
        assert_eq!(refused.snapshot().comparable_pairs_internal, 0);
    }

    #[test]
    fn conflicted_restored_decision_with_matching_issuer_never_becomes_lab_evidence() {
        let mut lab = lab();
        let directive = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .remove(0);
        let issued = LabArmIssue::from_directive(&directive, origin(), 778, LabPhase::Canary)
            .expect("typed issuer");
        let mut proof = LabPairProof::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        assert!(proof.issue(issued.clone()));
        let mut conflicted = receipt(&mut ledger, &issued, true, true);
        assert!(conflicted.envelope.receipt.is_some());
        conflicted.envelope.empirical_conflict = true;
        proof.observe_decisions(&[conflicted.clone()]);
        proof.observe_utilities(
            &[sample(&issued, conflicted.id.0, 100_000)],
            issued.issued_cycle + issued.horizon_cycles,
        );
        let status = proof.snapshot();
        assert_eq!(status.joined_decisions, 0);
        assert_eq!(status.measured_arms, 0);
        assert_eq!(status.censored_retained, 1);
        assert_eq!(status.comparable_pairs_internal, 0);
        assert!(!status.lab_gold_unlocked);
    }

    #[test]
    fn zero_receipt_identity_cannot_become_lab_arm_evidence() {
        let mut lab = lab();
        let directive = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .remove(0);
        let issued = LabArmIssue::from_directive(&directive, origin(), 778, LabPhase::Canary)
            .expect("valid lab issue");
        let mut proof = LabPairProof::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        assert!(proof.issue(issued.clone()));
        let mut restored = receipt(&mut ledger, &issued, true, true);
        restored.envelope.receipt.as_mut().unwrap().receipt_id = 0;
        proof.observe_decisions(&[restored]);
        let status = proof.snapshot();
        assert_eq!(status.joined_decisions, 0);
        assert_eq!(status.measured_arms, 0);
        assert_eq!(status.comparable_pairs_internal, 0);
        assert!(!status.lab_gold_unlocked);
    }

    #[test]
    fn confounding_short_horizon_wrong_epoch_restart_and_legacy_are_fail_closed() {
        let mut lab = lab();
        let directive = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .remove(0);
        let issue =
            LabArmIssue::from_directive(&directive, origin(), 778, LabPhase::Canary).unwrap();
        let mut ledger = DecisionLedger::new();
        let episode = receipt(&mut ledger, &issue, true, true);
        let mut proof = LabPairProof::new(origin(), 778);
        proof.issue(issue.clone());
        proof.observe_decisions(&[episode.clone()]);
        let mut early = sample(&issue, episode.id.0, 123);
        early.resolved_cycle -= 1;
        proof.observe_utilities(&[early], 129);
        assert_eq!(
            proof.snapshot().censor_reasons["invalid-or-confounded-window"],
            1
        );
        assert!(!proof.snapshot().lab_gold_unlocked);

        let mut pristine = LabPairProof::new(origin(), 778);
        pristine.issue(issue.clone());
        let serialized = serde_json::to_string(&pristine.persisted()).unwrap();
        let persisted: LabPairProofPersisted = serde_json::from_str(&serialized).unwrap();
        assert!(persisted.valid_for(origin()));
        let resumed = LabPairProof::restore(origin(), 999, persisted.clone());
        assert_eq!(
            resumed.snapshot().censor_reasons["restart-pending-quarantined"],
            1
        );
        assert_eq!(resumed.snapshot().joined_decisions, 0);
        let mismatched = ExplorationOrigin {
            installation_id: 44,
            ..origin()
        };
        assert!(!persisted.valid_for(mismatched));
        assert_eq!(
            LabPairProof::restore(mismatched, 999, persisted)
                .snapshot()
                .retained_arms,
            0
        );
        let legacy = serde_json::from_str::<LabPairProofPersisted>("{}").unwrap();
        assert!(legacy.valid_for(origin()));
        assert_eq!(
            LabPairProof::restore(origin(), 999, legacy)
                .snapshot()
                .retained_arms,
            0
        );
    }

    #[test]
    fn conflicting_persisted_roles_and_bad_nonce_cannot_be_restored() {
        let mut lab = lab();
        let d = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .remove(0);
        let issue = LabArmIssue::from_directive(&d, origin(), 778, LabPhase::Canary).unwrap();
        let mut proof = LabPairProof::new(origin(), 778);
        proof.issue(issue);
        let saved = proof.persisted();
        let mut duplicate = saved.clone();
        duplicate.entries.push_back(saved.entries[0].clone());
        assert!(!duplicate.valid_for(origin()));
        let mut hostile = saved;
        hostile.entries[0].issued.correlation = ProbeCorrelation(1);
        assert!(!hostile.valid_for(origin()));
        assert_eq!(
            LabPairProof::restore(origin(), 778, hostile)
                .snapshot()
                .retained_arms,
            0
        );
    }

    #[test]
    fn overlap_washout_and_different_workload_never_create_a_pair() {
        let mut lab = lab();
        let directive = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .remove(0);
        let control =
            LabArmIssue::from_directive(&directive, origin(), 778, LabPhase::Canary).unwrap();
        for (second_cycle, divergent_load, should_compare) in [
            (20, false, false),  // overlapping windows
            (131, false, false), // only one cycle of carryover, needs three
            (133, false, true),  // complete + exactly three cycles washout
            (133, true, false),  // different workload class
        ] {
            let mut treatment = control.clone();
            treatment.arm = ArmKind::Treatment;
            treatment.correlation = ProbeCorrelation(control.correlation.0 + 1);
            treatment.issued_cycle = second_cycle;
            treatment.expires_cycle = second_cycle + 132;
            if divergent_load {
                treatment.stratum_hash += 1;
            }
            assert!(treatment.valid());
            let mut journal = LabPairProof::new(origin(), 778);
            let mut ledger = DecisionLedger::new();
            assert!(journal.issue(control.clone()));
            assert!(journal.issue(treatment.clone()));
            let control_receipt = receipt(&mut ledger, &control, true, true);
            let treatment_receipt = receipt(&mut ledger, &treatment, true, false);
            journal.observe_decisions(&[control_receipt.clone(), treatment_receipt.clone()]);
            journal.observe_utilities(&[sample(&control, control_receipt.id.0, 100_000)], 130);
            journal.observe_utilities(
                &[sample(&treatment, treatment_receipt.id.0, -250_000)],
                treatment.issued_cycle + 120,
            );
            let status = journal.snapshot();
            assert_eq!(status.measured_arms, 2);
            assert_eq!(status.comparable_pairs_internal == 1, should_compare);
            assert!(!status.lab_gold_unlocked);
        }
    }

    #[test]
    fn qos_applied_without_rollback_cannot_claim_a_gold_ready_endpoint() {
        let mut qos = candidate();
        qos.family = ActuatorFamily::InteractionQos;
        qos.action_class = ActionClass::InteractionForeground;
        qos.treatment_arm = ExplorationArm::InteractionQosStandard;
        qos.context = ExplorationContext::Interactive;
        qos.action_key = "interaction_qos:foreground@standard".into();
        qos.horizon_cycles = 30;
        let mut lab = MicroexperimentLab::cold_start(origin());
        lab.force_phase_for_test(LabPhase::Canary);
        // Second pair gets treatment-first assignment.
        lab.propose(qos.clone(), PairGates::healthy_enabled())
            .unwrap();
        lab.propose(qos, PairGates::healthy_enabled()).unwrap();
        let treatment_directive = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .into_iter()
            .find(|d| d.arm == ArmKind::Treatment)
            .unwrap();
        let issued =
            LabArmIssue::from_directive(&treatment_directive, origin(), 778, LabPhase::Canary)
                .unwrap();
        let mut journal = LabPairProof::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        journal.issue(issued.clone());
        let episode = receipt(&mut ledger, &issued, true, false);
        journal.observe_decisions(&[episode.clone()]);
        assert_eq!(journal.snapshot().joined_decisions, 1);
        assert_eq!(journal.snapshot().censored_retained, 0);
        journal.observe_utilities(&[sample(&issued, episode.id.0, 100_000)], 40);
        assert_eq!(journal.snapshot().measured_arms, 0);
        assert!(!journal.verified_endpoint(&TimedPairEndpoint {
            pair_id: issued.pair_id,
            issued_cycle: issued.issued_cycle,
            completed_cycle: 40,
            endpoint: PairEndpoint {
                arm: ArmKind::Treatment,
                origin: origin(),
                family: issued.family,
                action_class: issued.action_class,
                context: issued.context,
                action_key: issued.action_key.clone(),
                stratum_hash: issued.stratum_hash,
                horizon_cycles: 30,
                decision_id: episode.id.0,
                observed_local: true,
                synthetic: false,
                execution: ExecutionClosure::Applied,
                horizon: HorizonClosure::Complete,
                rollback: RollbackClosure::Succeeded,
                utility_micros: 100_000,
            },
        }));
        let restore = qos_restore(&mut ledger, &issued, episode.id);
        journal.observe_decisions(&[restore]);
        assert_eq!(journal.snapshot().measured_arms, 1);
        assert!(journal.verified_endpoint(&TimedPairEndpoint {
            pair_id: issued.pair_id,
            issued_cycle: issued.issued_cycle,
            completed_cycle: 40,
            endpoint: PairEndpoint {
                arm: ArmKind::Treatment,
                origin: origin(),
                family: issued.family,
                action_class: issued.action_class,
                context: issued.context,
                action_key: issued.action_key.clone(),
                stratum_hash: issued.stratum_hash,
                horizon_cycles: 30,
                decision_id: episode.id.0,
                observed_local: true,
                synthetic: false,
                execution: ExecutionClosure::Applied,
                horizon: HorizonClosure::Complete,
                rollback: RollbackClosure::Succeeded,
                utility_micros: 100_000,
            },
        }));
        assert!(!journal.snapshot().lab_gold_unlocked);
        assert!(!journal.verified_endpoint(&TimedPairEndpoint {
            pair_id: issued.pair_id,
            issued_cycle: issued.issued_cycle,
            completed_cycle: 40,
            endpoint: PairEndpoint {
                arm: ArmKind::Treatment,
                origin: origin(),
                family: issued.family,
                action_class: issued.action_class,
                context: issued.context,
                action_key: issued.action_key.clone(),
                stratum_hash: issued.stratum_hash,
                horizon_cycles: 30,
                decision_id: episode.id.0,
                observed_local: true,
                synthetic: false,
                execution: ExecutionClosure::Applied,
                horizon: HorizonClosure::Complete,
                rollback: RollbackClosure::NotRequiredNonKernel,
                utility_micros: 100_000,
            },
        }));
        assert!(!journal.snapshot().lab_gold_unlocked);
    }

    #[test]
    fn seeded_lab_to_ledger_to_real_decision_id_and_baseline_is_persisted_not_gold() {
        let mut lab = MicroexperimentLab::cold_start(origin());
        let plan = LabRandomizationPlan::for_simulation(origin(), 778, [0xabc, 0xdef]).unwrap();
        assert!(lab.arm_prospective_for_simulation(plan));
        lab.force_phase_for_test(LabPhase::Canary);
        let assigned = lab
            .propose(candidate(), PairGates::healthy_enabled())
            .unwrap();
        let directive = lab
            .issue_ready_arms(10, PairGates::healthy_enabled())
            .remove(0);
        assert_eq!(directive.pair_id, assigned.id);
        let allocation = directive.prospective_allocation.unwrap();
        assert!(plan.verifies(&allocation));
        assert_eq!(allocation.order, assigned.order);
        let issued =
            LabArmIssue::from_directive(&directive, origin(), 778, LabPhase::Canary).unwrap();
        assert_eq!(issued.partition, allocation.partition);
        let mut proof = LabPairProof::new(origin(), 778);
        assert!(proof.register_allocation_plan(plan));
        assert!(proof.issue(issued.clone()));
        let mut ledger = DecisionLedger::new();
        let episode = receipt(&mut ledger, &issued, true, issued.arm == ArmKind::Control);
        assert_ne!(episode.id.0, issued.correlation.ledger_correlation_id());
        proof.observe_decisions(&[episode.clone()]);
        let wrong_key = sample(&issued, issued.correlation.ledger_correlation_id(), 200);
        proof.observe_utilities(&[wrong_key], 130);
        assert_eq!(proof.snapshot().measured_arms, 0);
        let baseline = LabWindowBaseline {
            decision_id: episode.id.0,
            opened_cycle: 10,
            context_cycle: 10,
            source_epoch: 778,
            workload: "build".into(),
            quality_milli: 930,
            perceptual_proxy_available: false,
            instantaneous_power_watts: Some(5.8),
        };
        assert!(
            !proof.observe_baseline(LabWindowBaseline {
                context_cycle: baseline.opened_cycle - 1,
                ..baseline.clone()
            }),
            "a stale pre-action context never proves a prospective arm"
        );
        assert!(proof.observe_baseline(baseline.clone()));
        assert!(!proof.observe_baseline(baseline.clone()));
        let foreign = LabWindowBaseline {
            decision_id: 998,
            ..baseline.clone()
        };
        assert!(!proof.observe_baseline(foreign));
        proof.observe_utilities(&[sample(&issued, episode.id.0, -300)], 130);
        let status = proof.snapshot();
        assert_eq!(status.joined_decisions, 1);
        assert_eq!(status.measured_arms, 1);
        assert_eq!(status.baseline_records, 1);
        assert_eq!(status.prospective_arms_audited, 1);
        assert_eq!(status.legacy_unrandomized_arms, 0);
        assert!(!status.randomization_verified);
        assert!(!status.lab_gold_unlocked);
        let checkpoint = proof.persisted();
        assert!(checkpoint.valid_for(origin()));
        let restored = LabPairProof::restore(
            origin(),
            778,
            serde_json::from_slice(&serde_json::to_vec(&checkpoint).unwrap()).unwrap(),
        );
        assert_eq!(restored.snapshot().measured_arms, 1);
        assert_eq!(restored.snapshot().baseline_records, 1);
        // Older serialized records legitimately carried an earlier Gold
        // context. Keep the negative receipt and its measured utility as
        // auditable history, but never promote the stale baseline to evidence
        // of an authenticated contemporaneous control/treatment pair.
        let mut legacy = checkpoint.clone();
        legacy
            .entries
            .front_mut()
            .unwrap()
            .baseline
            .as_mut()
            .unwrap()
            .context_cycle -= 1;
        assert!(
            legacy.valid_for(origin()),
            "legacy checkpoint stays readable"
        );
        let quarantined = LabPairProof::restore(origin(), 778, legacy);
        assert_eq!(quarantined.snapshot().retained_arms, 1);
        assert_eq!(quarantined.snapshot().censored_retained, 1);
        assert_eq!(quarantined.snapshot().measured_arms, 0);
        assert_eq!(
            quarantined.snapshot().censor_reasons["restored-stale-baseline"],
            1
        );
        assert!(!quarantined.snapshot().lab_gold_unlocked);
        assert!(quarantined.persisted().valid_for(origin()));
        let restarted = LabPairProof::restore(origin(), 778, quarantined.persisted());
        assert_eq!(
            restarted.snapshot().censored_total,
            1,
            "duplicate restore cannot count a second censor"
        );
        let mut tampered = checkpoint;
        tampered.audit_plan =
            Some(LabRandomizationPlan::for_simulation(origin(), 778, [51, 52]).unwrap());
        assert!(!tampered.valid_for(origin()));
        assert_eq!(
            LabPairProof::restore(origin(), 778, tampered)
                .snapshot()
                .retained_arms,
            0
        );
    }
}

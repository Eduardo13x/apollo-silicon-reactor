//! Persistent, observational join for MicroCanary issuer -> actual DecisionId.
//!
//! This is NOT an actuation path or Lab Gold admission. The producer witnesses
//! each arm before the Ledger mints a DecisionId; an independently recorded,
//! typed Ledger witness must match it exactly. Medallion utility arrives later
//! by namespaced ProbeCorrelation, so correlation is never mistaken for ID.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::engine::decision_ledger::{
    ExecutionDisposition, ReceiptAttribution, ResolvedDecisionEpisode,
};
use crate::engine::exploration_pair::ExperimentId;
use crate::engine::exploration_scheduler::{ExplorationOrigin, ProbeCorrelation};
use crate::engine::microexperiment_actions::{family_horizon_cycles, parse_action_key};
use crate::engine::microexperiment_endpoints::EndpointUtilitySample;
use crate::engine::sequential_benefit::{
    BenefitEstimate, BenefitObservation, SequentialBenefitVerifier,
};
use crate::engine::telemetry_medallion::ActuatorFamily;

pub const MAX_RECEIPT_ARMS: usize = 128;
pub const JOURNAL_SCHEMA: u16 = 1;
const MAX_SAMPLE_MICROS: i64 = 1_000_000;

/// Emitted by the real MicroCanary randomizer, before the Ledger sees an event.
/// The same typed token must also travel with the actuator's terminal event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanaryArmIssue {
    pub experiment_id: ExperimentId,
    pub correlation: ProbeCorrelation,
    pub treatment: bool,
    pub family: ActuatorFamily,
    pub action_key: String,
    pub stratum_hash: u64,
    pub policy_version: u32,
    pub issued_cycle: u64,
    pub horizon_cycles: u64,
    /// Pair-level deadline fixed at original randomization, not chosen after the result.
    pub opened_cycle: u64,
    pub expires_cycle: u64,
}

impl CanaryArmIssue {
    pub fn structurally_valid(&self) -> bool {
        self.experiment_id.boot_epoch() != 0
            && self.correlation.0 != 0
            && self.correlation.0 < (1_u64 << 63)
            && self.stratum_hash != 0
            && self.policy_version != 0
            && self.issued_cycle != 0
            && self.opened_cycle != 0
            && self.opened_cycle <= self.issued_cycle
            && self.issued_cycle <= self.expires_cycle
            && self
                .expires_cycle
                .checked_sub(self.opened_cycle)
                .is_some_and(|span| span >= self.horizon_cycles && span <= 10_000)
            && self.action_key.len() <= 96
            && parse_action_key(&self.action_key)
                .ok()
                .is_some_and(|action| action.family == self.family)
            && family_horizon_cycles(self.family).map(u64::from) == Some(self.horizon_cycles)
    }
}

/// The *producer-specific* terminal receipt is an additional witness beyond
/// a typed issuer and namespaced correlation. A safety Blocked from the same
/// process is NOT a deliberate control; an Applied with zero observed work
/// is NOT an executed treatment. No string alone grants authority: the exact
/// typed issuer, DecisionId, epoch and local receipt gates still apply.
pub(crate) fn witnessed_canary_arm_execution(
    issue: &CanaryArmIssue,
    source: &str,
    detail: &str,
) -> bool {
    match (issue.family, issue.treatment) {
        (ActuatorFamily::MarkovPrewarm, false) => {
            source == "focus-markov"
                && detail == "micro-canary deliberate control: admitted prewarm withheld"
        }
        (ActuatorFamily::InteractionQos, false) => {
            source == "acceleration-lease"
                && detail == "micro-canary control: acceleration withheld"
        }
        (ActuatorFamily::MarkovPrewarm, true) => {
            // The Markov owner emits this only after processing actual
            // members; accepting a claimed zero is a non-applied treatment.
            source == "focus-markov"
                && detail
                    .strip_prefix("coalition_members=")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|count| count.parse::<usize>().ok())
                    .is_some_and(|count| count > 0)
        }
        (ActuatorFamily::InteractionQos, true) => {
            source == "acceleration-lease"
                && detail == "micro-canary treatment: acceleration attempted"
        }
        // Unwired experimental families have no authenticated execution
        // protocol; a generic local receipt cannot fill that gap.
        _ => false,
    }
}

/// QoS restoration belongs to a second, child Ledger DecisionId. The
/// correlated summary must be an exact owner-local effect-level count:
/// recovering one of two mutations is never a full `Reverted`. The caller
/// separately verifies the parent DecisionId, immutable arm and receipt ID.
pub(crate) fn witnessed_qos_arm_restoration(
    issue: &CanaryArmIssue,
    source: &str,
    detail: &str,
    disposition: ExecutionDisposition,
) -> bool {
    if issue.family != ActuatorFamily::InteractionQos
        || !issue.treatment
        || source != "acceleration-lease"
    {
        return false;
    }
    let Some((effects, skips)) = detail
        .strip_prefix("micro-canary treatment: rollback ")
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
    if required > 4096 || restored > required || skips > 4096
        || detail != format!("micro-canary treatment: rollback {restored}/{required} effects; identity_skips={skips}")
    { return false; }
    let verified = if required == 0 {
        ExecutionDisposition::NoOp
    } else if restored == required && skips == 0 {
        ExecutionDisposition::Reverted
    } else {
        ExecutionDisposition::Failed
    };
    disposition == verified
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ArmRestoreReceipt {
    decision_id: u64,
    /// Exact original Applied DecisionId authenticated from the child's
    /// Ledger parent at live ingest. Older schema-1 checkpoints omitted this
    /// witness and remain readable, but cannot certify complete restoration.
    #[serde(default)]
    parent_decision_id: Option<u64>,
    receipt_id: u64,
    receipt_cycle: u64,
    disposition: ExecutionDisposition,
    source: String,
    detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ArmEntry {
    issue: CanaryArmIssue,
    daemon_epoch: u64,
    decision_id: Option<u64>,
    /// Immutable receipt identity, not synthesized from correlation. Legacy
    /// checkpoints without this field remain readable but cannot create new
    /// authenticated evidence.
    #[serde(default)]
    receipt_id: Option<u64>,
    receipt_cycle: Option<u64>,
    disposition: Option<ExecutionDisposition>,
    /// Original local receipt detail; an empty string means it was not recorded.
    #[serde(default)]
    receipt_detail: String,
    #[serde(default)]
    receipt_source: String,
    /// Authenticated at ORIGINAL Ledger ingress: this issuer's Applied or
    /// deliberately withheld control had no parent DecisionId. An old schema-1
    /// checkpoint cannot recover the omitted parent field from its summary;
    /// default it to false and retain that history without causal authority.
    #[serde(default)]
    original_root_witnessed: bool,
    /// Optional child of the original Applied DecisionId. Older checkpoints
    /// remain readable but cannot turn an undocumented QoS release into proof.
    #[serde(default)]
    restoration: Option<ArmRestoreReceipt>,
    sample_cycle: Option<u64>,
    utility_micros: Option<i64>,
    censor: Option<String>,
}

impl ArmEntry {
    fn complete(&self) -> bool {
        self.censor.is_none()
            && self.original_root_witnessed
            && (self.issue.family != ActuatorFamily::InteractionQos
                || !self.issue.treatment
                || self.restoration.as_ref().is_some_and(|restore| {
                    self.decision_id.is_some()
                        && restore.parent_decision_id == self.decision_id
                        && restore.disposition == ExecutionDisposition::Reverted
                        && witnessed_qos_arm_restoration(
                            &self.issue,
                            &restore.source,
                            &restore.detail,
                            restore.disposition,
                        )
                }))
            && self.decision_id.is_some()
            && self.receipt_id.is_some_and(|id| id > 0)
            && self.receipt_cycle.is_some()
            && self.sample_cycle.is_some()
            && self.utility_micros.is_some()
            && !self.receipt_source.is_empty()
            && witnessed_canary_arm_execution(
                &self.issue,
                &self.receipt_source,
                &self.receipt_detail,
            )
            && self.disposition
                == Some(if self.issue.treatment {
                    ExecutionDisposition::Applied
                } else {
                    ExecutionDisposition::Blocked
                })
    }
}

/// Added to Lab's existing origin-scoped persisted schema. These are data
/// records, not pending instructions; reboots never resume an unclosed arm.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PairReceiptJournalPersisted {
    pub schema_version: u16,
    pub origin: ExplorationOrigin,
    entries: VecDeque<ArmEntry>,
    pub rejected_total: u64,
    pub censored_total: u64,
    pub replayed_total: u64,
}

impl PairReceiptJournalPersisted {
    /// On checkpoint pressure, evict only observational history, never Lab
    /// policy or pending actions. Count unresolved loss as attrition.
    pub fn trim_oldest_for_checkpoint(&mut self) -> bool {
        let Some(evicted) = self.entries.pop_front() else {
            return false;
        };
        if !evicted.complete() && evicted.censor.is_none() {
            self.censored_total = self.censored_total.saturating_add(1);
        }
        true
    }

    pub fn valid_for(&self, origin: ExplorationOrigin) -> bool {
        if self.schema_version == 0 {
            return self.entries.is_empty();
        }
        if self.schema_version != JOURNAL_SCHEMA
            || !origin.is_known()
            || self.origin != origin
            || self.entries.len() > MAX_RECEIPT_ARMS
        {
            return false;
        }
        let mut correlation_ids = BTreeSet::new();
        let mut decision_ids = BTreeSet::new();
        let mut receipt_ids = BTreeSet::new();
        let mut pair_roles = BTreeSet::new();
        self.entries.iter().all(|entry| {
            let issue = &entry.issue;
            issue.structurally_valid()
                && entry.daemon_epoch != 0
                && correlation_ids.insert((entry.daemon_epoch, issue.correlation.0))
                && pair_roles.insert((entry.daemon_epoch, issue.experiment_id.0, issue.treatment))
                && entry
                    .decision_id
                    .is_none_or(|id| id != 0 && decision_ids.insert((entry.daemon_epoch, id)))
                && entry
                    .receipt_id
                    .is_none_or(|id| id > 0 && receipt_ids.insert((entry.daemon_epoch, id)))
                && entry
                    .receipt_cycle
                    .is_none_or(|cycle| cycle >= issue.issued_cycle && cycle <= issue.expires_cycle)
                && entry.sample_cycle.is_none_or(|cycle| {
                    cycle.checked_sub(issue.issued_cycle) == Some(issue.horizon_cycles)
                        && cycle <= issue.expires_cycle
                })
                && entry
                    .utility_micros
                    .is_none_or(|value| (-MAX_SAMPLE_MICROS..=MAX_SAMPLE_MICROS).contains(&value))
                && entry
                    .censor
                    .as_ref()
                    .is_none_or(|reason| reason.len() <= 40)
                && entry.receipt_detail.len() <= 96
                && entry.receipt_source.len() <= 40
                && (!entry.original_root_witnessed
                    || (entry.decision_id.is_some()
                        && entry.receipt_cycle == Some(issue.issued_cycle)))
                && entry.restoration.as_ref().is_none_or(|restore| {
                    issue.treatment
                        && issue.family == ActuatorFamily::InteractionQos
                        && entry.decision_id.is_some()
                        && restore.decision_id > 0
                        && Some(restore.decision_id) != entry.decision_id
                        // An old checkpoint without this field stays
                        // readable as censored historical evidence. A
                        // contradictory explicit parent is invalid data.
                        && restore
                            .parent_decision_id
                            .is_none_or(|parent| Some(parent) == entry.decision_id)
                        && decision_ids.insert((entry.daemon_epoch, restore.decision_id))
                        && restore.receipt_id > 0
                        && Some(restore.receipt_id) != entry.receipt_id
                        && receipt_ids.insert((entry.daemon_epoch, restore.receipt_id))
                        && entry
                            .receipt_cycle
                            .is_some_and(|prior| prior < restore.receipt_cycle)
                        && restore.receipt_cycle > issue.issued_cycle
                        && restore.receipt_cycle <= issue.expires_cycle
                    // A restore received on the closing measurement cycle
                    // has no authenticated subcycle order against the physical
                    // after-snapshot. It cannot certify a clean entire arm.
                    && restore.receipt_cycle
                        < issue.issued_cycle.saturating_add(issue.horizon_cycles)
                        && restore.source.len() <= 40
                        && restore.detail.len() <= 96
                        && !restore.source.chars().any(char::is_control)
                        && !restore.detail.chars().any(char::is_control)
                        && witnessed_qos_arm_restoration(
                            issue,
                            &restore.source,
                            &restore.detail,
                            restore.disposition,
                        )
                })
                && !entry.receipt_detail.chars().any(char::is_control)
                && !entry.receipt_source.chars().any(char::is_control)
                && (entry.decision_id.is_some() || entry.receipt_cycle.is_none())
                && (entry.receipt_id.is_none() || entry.decision_id.is_some())
                && (entry.sample_cycle.is_none() || entry.decision_id.is_some())
                && (entry.sample_cycle.is_some() == entry.utility_micros.is_some())
                && (entry.receipt_cycle.is_some() == entry.disposition.is_some())
                && entry.disposition.is_none_or(|disposition| {
                    disposition
                        == if issue.treatment {
                            ExecutionDisposition::Applied
                        } else {
                            ExecutionDisposition::Blocked
                        }
                })
                && entry
                    .sample_cycle
                    .is_none_or(|cycle| entry.receipt_cycle.is_some_and(|receipt| receipt <= cycle))
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PairReceiptJournalStatus {
    pub schema_version: u16,
    pub daemon_epoch: u64,
    pub retained_arms: u64,
    pub joined_decisions: u64,
    pub measured_arms: u64,
    pub certified_internal_pairs: u64,
    pub censored_arms: u64,
    /// Lifetime count includes entries evicted from the bounded window.
    pub censored_total: u64,
    pub censor_reasons: BTreeMap<String, u64>,
    pub decision_examples: Vec<PairReceiptExample>,
    pub rejected_total: u64,
    pub replayed_total: u64,
    /// Lab issuer proof is a separate protocol; never automatically true.
    pub lab_gold_unlocked: bool,
    pub blocker: String,
    pub latest_internal_estimate: Option<BenefitEstimate>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PairReceiptExample {
    /// Explicit MicroCanary namespace; not interchangeable with Lab PairId.
    pub experiment_id: String,
    pub arm: String,
    pub correlation_id: u64,
    pub decision_id: Option<u64>,
    pub epoch: u64,
    pub issued_cycle: u64,
    pub opened_cycle: u64,
    pub expires_cycle: u64,
    pub receipt_cycle: Option<u64>,
    pub closed_cycle: Option<u64>,
    pub horizon_cycles: u64,
    pub utility_micros: Option<i64>,
    pub action_key: String,
    pub stratum_hash: u64,
    pub policy_version: u32,
    pub disposition: String,
    pub recorded_reason: String,
    pub receipt_source: String,
    /// Exact child of the original Applied DecisionId, never a rewrite of it.
    #[serde(default)]
    pub restoration_decision_id: Option<u64>,
    #[serde(default)]
    pub restoration_cycle: Option<u64>,
    #[serde(default)]
    pub restoration_disposition: String,
    pub censor_reason: String,
}

#[derive(Debug, Clone)]
pub struct PairReceiptJournal {
    origin: ExplorationOrigin,
    epoch: u64,
    state: PairReceiptJournalPersisted,
}

impl PairReceiptJournal {
    pub fn new(origin: ExplorationOrigin, epoch: u64) -> Self {
        Self {
            origin,
            epoch,
            state: PairReceiptJournalPersisted {
                schema_version: JOURNAL_SCHEMA,
                origin,
                ..PairReceiptJournalPersisted::default()
            },
        }
    }

    /// Every incomplete, previously issued arm becomes a censored historical
    /// record. It cannot receive a decision on this boot, even if cycle wraps.
    pub fn restore(
        origin: ExplorationOrigin,
        epoch: u64,
        persisted: PairReceiptJournalPersisted,
    ) -> Self {
        if epoch == 0 || !persisted.valid_for(origin) || persisted.schema_version == 0 {
            return Self::new(origin, epoch);
        }
        let mut journal = Self {
            origin,
            epoch,
            state: persisted,
        };
        for entry in &mut journal.state.entries {
            if entry.decision_id.is_some()
                && entry.censor.is_none()
                && (!entry.original_root_witnessed
                    || !witnessed_canary_arm_execution(
                        &entry.issue,
                        &entry.receipt_source,
                        &entry.receipt_detail,
                    ))
            {
                // Legacy checkpoints accepted arbitrary local Blocked/Applied
                // as arms. Keep their real, possibly negative, utility for
                // audit instead of dropping all history; never rehabilitate
                // it as a comparable experiment after restarting.
                entry.censor = Some("censored-restored-unproven-arm".into());
                journal.state.censored_total = journal.state.censored_total.saturating_add(1);
            }
            if entry.censor.is_none()
                && entry.restoration.as_ref().is_some_and(|restore| {
                    entry.decision_id.is_none() || restore.parent_decision_id != entry.decision_id
                })
            {
                // An earlier schema-1 writer did not persist the verified
                // restoration parent. A claimed rollback ratio and child ID
                // alone cannot recreate that causal witness after restart.
                entry.censor = Some("censored-restored-unproven-parent".into());
                journal.state.censored_total = journal.state.censored_total.saturating_add(1);
            }
            if entry.daemon_epoch != epoch && !entry.complete() && entry.censor.is_none() {
                entry.censor = Some("censored-restart".into());
                journal.state.censored_total = journal.state.censored_total.saturating_add(1);
            }
        }
        journal
    }

    pub fn persisted(&self) -> PairReceiptJournalPersisted {
        self.state.clone()
    }

    pub fn issue(&mut self, issued: CanaryArmIssue, epoch: u64) -> bool {
        if epoch == 0
            || epoch != self.epoch
            || !self.origin.is_known()
            || !issued.structurally_valid()
        {
            self.reject();
            return false;
        }
        if let Some(existing) = self.state.entries.iter().find(|entry| {
            entry.daemon_epoch == epoch
                && (entry.issue.correlation == issued.correlation
                    || (entry.issue.experiment_id == issued.experiment_id
                        && entry.issue.treatment == issued.treatment))
        }) {
            if existing.issue == issued {
                self.state.replayed_total = self.state.replayed_total.saturating_add(1);
            } else {
                self.reject();
            }
            return false;
        }
        if self.state.entries.len() == MAX_RECEIPT_ARMS {
            // Dropping a pending arm silently biases comparisons toward pairs
            // that happened to close quickly. Count the loss as censoring.
            if let Some(evicted) = self.state.entries.pop_front() {
                if !evicted.complete() {
                    self.state.censored_total = self.state.censored_total.saturating_add(1);
                }
            }
        }
        let expired_before_full_horizon = issued
            .issued_cycle
            .checked_add(issued.horizon_cycles)
            .is_none_or(|end| end > issued.expires_cycle);
        self.state.entries.push_back(ArmEntry {
            issue: issued,
            daemon_epoch: epoch,
            decision_id: None,
            receipt_id: None,
            receipt_cycle: None,
            disposition: None,
            receipt_detail: String::new(),
            receipt_source: String::new(),
            original_root_witnessed: false,
            restoration: None,
            sample_cycle: None,
            utility_micros: None,
            censor: expired_before_full_horizon.then(|| "censored-horizon-after-expiry".into()),
        });
        if expired_before_full_horizon {
            self.state.censored_total = self.state.censored_total.saturating_add(1);
        }
        true
    }

    pub fn observe_decisions(&mut self, episodes: &[ResolvedDecisionEpisode]) {
        for episode in episodes {
            let Some(correlation) = episode.envelope.ledger_correlation else {
                continue;
            };
            let Some(index) = self.state.entries.iter().position(|entry| {
                entry.daemon_epoch == self.epoch
                    && entry.issue.correlation.ledger_correlation_id() == correlation
            }) else {
                continue;
            };
            // A restored child DecisionId / receipt ID is as unique as the
            // original Applied receipt. The persisted schema enforced this
            // only at checkpoint restore, leaving a live window in which two
            // arms could both receive causal credit from the same evidence.
            // Censor BOTH sides of a collision, not just whichever arrived
            // second; neither receipt can certify an independent comparison.
            if let Some(receipt) = episode.envelope.receipt.as_ref() {
                let conflicting =
                    self.state
                        .entries
                        .iter()
                        .enumerate()
                        .filter_map(|(other_index, other)| {
                            if other_index == index || other.daemon_epoch != self.epoch {
                                return None;
                            }
                            let duplicate_decision = episode.id.0 > 0
                                && (other.decision_id == Some(episode.id.0)
                                    || other.restoration.as_ref().is_some_and(|restore| {
                                        restore.decision_id == episode.id.0
                                    }));
                            let duplicate_receipt = receipt.receipt_id > 0
                                && (other.receipt_id == Some(receipt.receipt_id)
                                    || other.restoration.as_ref().is_some_and(|restore| {
                                        restore.receipt_id == receipt.receipt_id
                                    }));
                            (duplicate_decision || duplicate_receipt)
                                .then_some((other_index, duplicate_decision))
                        })
                        .collect::<Vec<_>>();
                if !conflicting.is_empty() {
                    let reason = if conflicting.iter().any(|(_, decision)| *decision) {
                        "censored-duplicate-decision"
                    } else {
                        "censored-duplicate-receipt"
                    };
                    for affected in conflicting
                        .into_iter()
                        .map(|(other_index, _)| other_index)
                        .chain(std::iter::once(index))
                    {
                        let other = &mut self.state.entries[affected];
                        if other.censor.is_none() {
                            other.censor = Some(reason.into());
                            self.state.censored_total = self.state.censored_total.saturating_add(1);
                        }
                    }
                    self.reject();
                    continue;
                }
            }
            let already_bound_elsewhere =
                self.state
                    .entries
                    .iter()
                    .enumerate()
                    .any(|(other_index, other)| {
                        other_index != index
                            && other.daemon_epoch == self.epoch
                            && other.decision_id == Some(episode.id.0)
                    });
            let entry = &mut self.state.entries[index];
            if entry.censor.is_some() {
                continue;
            }
            let Some(receipt) = episode.envelope.receipt.as_ref() else {
                // A rejected or vetoed proposal never becomes a control.
                entry.censor = Some("censored-no-receipt".into());
                self.state.censored_total = self.state.censored_total.saturating_add(1);
                continue;
            };
            if entry.issue.family == ActuatorFamily::InteractionQos
                && entry.issue.treatment
                && matches!(
                    receipt.disposition,
                    ExecutionDisposition::Reverted
                        | ExecutionDisposition::Failed
                        | ExecutionDisposition::NoOp
                )
            {
                // This event is the owner-local *child restoration*, not a
                // second Applied treatment. Require the actual already-bound
                // parent before recording even negative restoration evidence.
                let source = match receipt.attribution.as_ref() {
                    Some(ReceiptAttribution::Local { source }) => source.as_str(),
                    _ => "",
                };
                let proven = episode.coherent_terminal_receipt()
                    && !already_bound_elsewhere
                    && episode.id.0 != 0
                    && receipt.receipt_id > 0
                    && entry.decision_id.is_some()
                    && entry.decision_id != Some(episode.id.0)
                    && entry.receipt_id != Some(receipt.receipt_id)
                    && episode.envelope.hierarchy.parent.map(|id| id.0) == entry.decision_id
                    && episode.envelope.canary_issuer.as_ref() == Some(&entry.issue)
                    && episode.envelope.ledger_correlation
                        == Some(entry.issue.correlation.ledger_correlation_id())
                    && episode.envelope.action_key == entry.issue.action_key
                    && receipt.observed_cycle == episode.envelope.proposed_cycle
                    && receipt.observed_cycle > entry.issue.issued_cycle
                    && entry
                        .receipt_cycle
                        .is_some_and(|prior| prior < receipt.observed_cycle)
                    && receipt.observed_cycle <= entry.issue.expires_cycle
                    && receipt.observed_cycle
                        < entry
                            .issue
                            .issued_cycle
                            .saturating_add(entry.issue.horizon_cycles)
                    && witnessed_qos_arm_restoration(
                        &entry.issue,
                        source,
                        &receipt.detail,
                        receipt.disposition,
                    )
                    && receipt.detail.len() <= 96;
                if !proven {
                    entry.censor = Some("censored-restore-lineage".into());
                    self.state.censored_total = self.state.censored_total.saturating_add(1);
                    self.reject();
                    continue;
                }
                let restoration = ArmRestoreReceipt {
                    decision_id: episode.id.0,
                    parent_decision_id: entry.decision_id,
                    receipt_id: receipt.receipt_id,
                    receipt_cycle: receipt.observed_cycle,
                    disposition: receipt.disposition,
                    source: source.to_string(),
                    detail: receipt.detail.clone(),
                };
                match entry.restoration.as_ref() {
                    None => entry.restoration = Some(restoration),
                    Some(previous) if previous == &restoration => {
                        self.state.replayed_total = self.state.replayed_total.saturating_add(1);
                    }
                    Some(_) => {
                        entry.censor = Some("censored-restore-conflict".into());
                        self.state.censored_total = self.state.censored_total.saturating_add(1);
                        self.reject();
                    }
                }
                continue;
            }
            let correct_role = if entry.issue.treatment {
                receipt.disposition == ExecutionDisposition::Applied
            } else {
                receipt.disposition == ExecutionDisposition::Blocked
            };
            let accepted = episode.coherent_terminal_receipt()
                && receipt.receipt_id != 0
                // The original arm MUST be a root. A restoration is a
                // different DecisionId with an exact Applied parent, never
                // an original treatment/control masquerading as its child.
                && episode.envelope.hierarchy.parent.is_none()
                && entry.decision_id.is_none_or(|id| id == episode.id.0)
                && episode.envelope.canary_issuer.as_ref() == Some(&entry.issue)
                && episode.envelope.action_key == entry.issue.action_key
                // Both currently wired owners emit their original local
                // Applied / deliberate-withheld receipt at issuance. A later
                // cycle with an old typed issuer is a delayed or replayed
                // event, never proof of a prospective preaction decision.
                && episode.envelope.proposed_cycle == entry.issue.issued_cycle
                && receipt.observed_cycle == entry.issue.issued_cycle
                && receipt.observed_cycle
                    <= entry
                        .issue
                        .issued_cycle
                        .saturating_add(entry.issue.horizon_cycles)
                && receipt
                    .attribution
                    .as_ref()
                    .is_some_and(ReceiptAttribution::grants_local_authority)
                && receipt.attribution.as_ref().is_some_and(|attribution| {
                    matches!(attribution, ReceiptAttribution::Local { source }
                    if witnessed_canary_arm_execution(
                        &entry.issue, source, &receipt.detail,
                    ))
                })
                && correct_role;
            if !accepted {
                entry.censor = Some("censored-issuer-or-receipt".into());
                self.state.censored_total = self.state.censored_total.saturating_add(1);
                self.reject();
                continue;
            }
            if already_bound_elsewhere {
                entry.censor = Some("censored-duplicate-decision".into());
                self.state.censored_total = self.state.censored_total.saturating_add(1);
                self.reject();
                continue;
            }
            if entry.decision_id.is_some() {
                let same_receipt = entry.decision_id == Some(episode.id.0)
                    && entry.receipt_id == Some(receipt.receipt_id)
                    && entry.receipt_cycle == Some(receipt.observed_cycle)
                    && entry.disposition == Some(receipt.disposition)
                    && entry.receipt_detail
                        == receipt
                            .detail
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(96)
                            .collect::<String>()
                    && receipt.attribution.as_ref().is_some_and(|source| {
                        matches!(source, ReceiptAttribution::Local { source }
                            if entry.receipt_source
                                == source.chars().filter(|c| !c.is_control()).take(40).collect::<String>())
                    });
                if same_receipt {
                    self.state.replayed_total = self.state.replayed_total.saturating_add(1);
                } else {
                    // A second receipt with the same DecisionId but changed
                    // immutable provenance cannot overwrite a verified arm.
                    entry.censor = Some("censored-receipt-conflict".into());
                    self.state.censored_total = self.state.censored_total.saturating_add(1);
                    self.reject();
                }
                continue;
            }
            entry.decision_id = Some(episode.id.0);
            entry.receipt_id = Some(receipt.receipt_id);
            entry.receipt_cycle = Some(receipt.observed_cycle);
            entry.disposition = Some(receipt.disposition);
            entry.receipt_detail = receipt
                .detail
                .chars()
                .filter(|c| !c.is_control())
                .take(96)
                .collect();
            entry.receipt_source = match receipt.attribution.as_ref() {
                Some(ReceiptAttribution::Local { source }) => source
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(40)
                    .collect(),
                _ => String::new(),
            };
            entry.original_root_witnessed = true;
        }
    }

    /// Utility's source identifier is the issued correlation, NOT DecisionId.
    pub fn observe_utilities(&mut self, samples: &[EndpointUtilitySample], cycle: u64) {
        for sample in samples {
            let Some(entry) = self.state.entries.iter_mut().find(|entry| {
                entry.daemon_epoch == self.epoch
                    && entry.issue.correlation.ledger_correlation_id() == sample.decision_id
            }) else {
                continue;
            };
            if entry.censor.is_some() {
                continue;
            }
            // Identical utility delivery is a replay even before a QoS arm
            // has its independent restoration child. Requiring `complete()`
            // here would misclassify an at-least-once delivery as contradictory
            // and destroy a still-pending but otherwise authentic arm.
            if entry.decision_id.is_some()
                && entry.sample_cycle == Some(sample.resolved_cycle)
                && entry.utility_micros == Some(sample.utility_micros)
                && sample.resolved_cycle <= cycle
                && !sample.confounded
            {
                self.state.replayed_total = self.state.replayed_total.saturating_add(1);
                continue;
            }
            if entry.decision_id.is_none()
                || entry.utility_micros.is_some()
                || sample.resolved_cycle > cycle
                || sample.confounded
                || sample.resolved_cycle.checked_sub(entry.issue.issued_cycle)
                    != Some(entry.issue.horizon_cycles)
                || sample.resolved_cycle > entry.issue.expires_cycle
                || !(-MAX_SAMPLE_MICROS..=MAX_SAMPLE_MICROS).contains(&sample.utility_micros)
            {
                entry.censor = Some("censored-measurement".into());
                self.state.censored_total = self.state.censored_total.saturating_add(1);
                continue;
            }
            entry.sample_cycle = Some(sample.resolved_cycle);
            entry.utility_micros = Some(sample.utility_micros);
        }
    }

    /// Only a same-epoch, role-correct, locally received and prospectively
    /// measured arm may reach the internal canary estimator. Never derive
    /// this from a generic Ledger correlation or from imported provenance.
    pub fn authenticated_sample(&self, sample: &EndpointUtilitySample) -> Option<CanaryArmIssue> {
        if sample.confounded {
            return None;
        }
        self.state.entries.iter().find_map(|entry| {
            (entry.daemon_epoch == self.epoch
                && entry.issue.correlation.ledger_correlation_id() == sample.decision_id
                && entry.complete()
                && entry.sample_cycle == Some(sample.resolved_cycle)
                && entry.utility_micros == Some(sample.utility_micros))
            .then(|| entry.issue.clone())
        })
    }

    pub fn expire(&mut self, cycle: u64) {
        for entry in &mut self.state.entries {
            if entry.daemon_epoch == self.epoch
                && !entry.complete()
                && entry.censor.is_none()
                && cycle
                    > entry
                        .issue
                        .issued_cycle
                        .saturating_add(entry.issue.horizon_cycles.saturating_mul(3))
                        .min(entry.issue.expires_cycle)
            {
                entry.censor = Some("censored-ttl".into());
                self.state.censored_total = self.state.censored_total.saturating_add(1);
            }
        }
    }

    fn reject(&mut self) {
        self.state.rejected_total = self.state.rejected_total.saturating_add(1);
    }

    pub fn snapshot(&self) -> PairReceiptJournalStatus {
        let mut status = PairReceiptJournalStatus {
            schema_version: JOURNAL_SCHEMA,
            daemon_epoch: self.epoch,
            retained_arms: self.state.entries.len() as u64,
            rejected_total: self.state.rejected_total,
            replayed_total: self.state.replayed_total,
            censored_total: self.state.censored_total,
            lab_gold_unlocked: false,
            blocker: "lab-issuer-pair-receipt-unavailable".into(),
            ..Default::default()
        };
        let mut paired = BTreeMap::<(u64, u128), [Option<&ArmEntry>; 2]>::new();
        for entry in &self.state.entries {
            if entry.decision_id.is_some() {
                status.joined_decisions += 1;
            }
            if entry.complete() {
                status.measured_arms += 1;
            }
            if entry.censor.is_some() {
                status.censored_arms += 1;
                let cause = entry.censor.as_ref().expect("present");
                *status.censor_reasons.entry(cause.clone()).or_default() += 1;
            }
            if entry.decision_id.is_some() || entry.censor.is_some() {
                status.decision_examples.push(PairReceiptExample {
                    experiment_id: format!("{:032x}", entry.issue.experiment_id.0),
                    arm: if entry.issue.treatment {
                        "treatment"
                    } else {
                        "control"
                    }
                    .into(),
                    correlation_id: entry.issue.correlation.ledger_correlation_id(),
                    decision_id: entry.decision_id,
                    epoch: entry.daemon_epoch,
                    issued_cycle: entry.issue.issued_cycle,
                    opened_cycle: entry.issue.opened_cycle,
                    expires_cycle: entry.issue.expires_cycle,
                    receipt_cycle: entry.receipt_cycle,
                    closed_cycle: entry.sample_cycle,
                    horizon_cycles: entry.issue.horizon_cycles,
                    utility_micros: entry.utility_micros,
                    action_key: entry.issue.action_key.clone(),
                    stratum_hash: entry.issue.stratum_hash,
                    policy_version: entry.issue.policy_version,
                    disposition: entry.disposition.map_or("no-receipt".into(), |d| {
                        format!("{d:?}").to_ascii_lowercase()
                    }),
                    recorded_reason: entry.receipt_detail.clone(),
                    receipt_source: entry.receipt_source.clone(),
                    restoration_decision_id: entry.restoration.as_ref().map(|r| r.decision_id),
                    restoration_cycle: entry.restoration.as_ref().map(|r| r.receipt_cycle),
                    restoration_disposition: entry
                        .restoration
                        .as_ref()
                        .map_or(String::new(), |r| {
                            format!("{:?}", r.disposition).to_ascii_lowercase()
                        }),
                    censor_reason: entry.censor.clone().unwrap_or_default(),
                });
                if status.decision_examples.len() > 8 {
                    status.decision_examples.remove(0);
                }
            }
            if entry.daemon_epoch == self.epoch && entry.complete() {
                let pair = paired
                    .entry((entry.daemon_epoch, entry.issue.experiment_id.0))
                    .or_insert([None, None]);
                pair[usize::from(entry.issue.treatment)] = Some(entry);
            }
        }
        let mut verifier = SequentialBenefitVerifier::new(self.epoch);
        for (_, arms) in paired {
            let [Some(control), Some(treatment)] = arms else {
                continue;
            };
            let c = &control.issue;
            let t = &treatment.issue;
            if c.action_key != t.action_key
                || c.family != t.family
                || c.policy_version != t.policy_version
                || c.stratum_hash != t.stratum_hash
                || c.horizon_cycles != t.horizon_cycles
            {
                continue;
            }
            let c_end = control.sample_cycle.unwrap_or(0);
            let t_end = treatment.sample_cycle.unwrap_or(0);
            if c.issued_cycle < t_end && t.issued_cycle < c_end {
                continue;
            }
            if c.opened_cycle != t.opened_cycle
                || c.expires_cycle != t.expires_cycle
                || c_end.max(t_end) > c.expires_cycle
            {
                continue;
            }
            let observation = BenefitObservation {
                boot_epoch: self.epoch,
                sequence: (c.experiment_id.0 & u128::from(u64::MAX)) as u64,
                action_key: c.action_key.clone(),
                stratum_hash: c.stratum_hash,
                policy_version: c.policy_version,
                horizon_cycles: c.horizon_cycles,
                deadline_cycles: c.expires_cycle - c.opened_cycle,
                control_start: c.issued_cycle,
                control_end: c_end,
                treatment_start: t.issued_cycle,
                treatment_end: t_end,
                control_utility_micros: control.utility_micros.unwrap_or(0),
                treatment_utility_micros: treatment.utility_micros.unwrap_or(0),
            };
            if verifier.record(observation) {
                status.certified_internal_pairs += 1;
            }
        }
        // Only internal objective utility; never a UX / net-energy certificate.
        let estimate = verifier.snapshot();
        // Retained snapshots are not a prospectively complete alpha ledger.
        // Lost arms or unavailable decisions can make apparent positive pairs
        // selection-biased; never emit a CI while any attrition remains.
        let prospective_complete = self.state.rejected_total == 0
            && self.state.censored_total == 0
            && self.state.entries.len() < MAX_RECEIPT_ARMS
            && self.state.entries.iter().all(ArmEntry::complete);
        status.latest_internal_estimate = estimate
            .latest
            .filter(|_| estimate.blocker.is_empty() && prospective_complete);
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decision_ledger::{
        ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
    };
    use crate::engine::exploration_scheduler::HardwareIdentity;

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

    fn qos_issue() -> CanaryArmIssue {
        let mut issued = issue(true, 10, 101);
        issued.family = ActuatorFamily::InteractionQos;
        issued.action_key = "interaction_qos:foreground@standard".into();
        issued.horizon_cycles = 30;
        issued
    }

    fn qos_applied(
        ledger: &mut DecisionLedger,
        issued: &CanaryArmIssue,
    ) -> ResolvedDecisionEpisode {
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                issued.action_key.clone(),
                "pid:42",
                issued.issued_cycle,
                ActuatorDecisionOutcome::Applied,
                "acceleration-lease",
                "micro-canary treatment: acceleration attempted",
            )
            .with_correlation(issued.correlation.ledger_correlation_id())
            .with_canary_issuer(Some(issued.clone())),
        );
        ledger.ingest_cycle_events(&mut events).remove(0)
    }

    fn qos_restore(
        ledger: &mut DecisionLedger,
        issued: &CanaryArmIssue,
        parent: Option<crate::engine::decision_ledger::DecisionId>,
        outcome: ActuatorDecisionOutcome,
        detail: &str,
        source: &str,
    ) -> ResolvedDecisionEpisode {
        let mut events = CycleDecisionEvents::default();
        events.push(
            ActuatorDecisionEvent::local(
                issued.action_key.clone(),
                "pid:42",
                20,
                outcome,
                source,
                detail,
            )
            .with_correlation(issued.correlation.ledger_correlation_id())
            .with_canary_restoration(Some(issued.clone()), parent),
        );
        ledger.ingest_cycle_events(&mut events).remove(0)
    }

    #[test]
    fn exact_qos_applied_parent_and_distinct_complete_restore_are_required_for_a_measured_arm() {
        let issued = qos_issue();
        let sample = EndpointUtilitySample {
            decision_id: issued.correlation.ledger_correlation_id(),
            utility_micros: -250_000,
            resolved_cycle: 40,
            confounded: false,
        };
        let mut ledger = DecisionLedger::new();
        let parent = qos_applied(&mut ledger, &issued);
        let restore = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        assert_eq!(restore.envelope.hierarchy.parent, Some(parent.id));
        assert_ne!(restore.id, parent.id);
        assert_eq!(restore.envelope.canary_issuer.as_ref(), Some(&issued));
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued.clone(), 778));
        journal.observe_decisions(&[parent.clone()]);
        journal.observe_utilities(&[sample], 40);
        assert_eq!(
            journal.snapshot().measured_arms,
            0,
            "Applied alone cannot prove restore"
        );
        assert!(journal.authenticated_sample(&sample).is_none());
        journal.observe_decisions(&[restore.clone()]);
        assert_eq!(journal.snapshot().measured_arms, 1);
        assert_eq!(journal.authenticated_sample(&sample), Some(issued.clone()));
        journal.observe_decisions(&[restore]);
        assert_eq!(journal.snapshot().replayed_total, 1);
        assert_eq!(journal.snapshot().measured_arms, 1);
        assert!(journal.persisted().valid_for(origin()));
        assert_eq!(
            PairReceiptJournal::restore(origin(), 778, journal.persisted())
                .snapshot()
                .measured_arms,
            1,
            "bounded historical receipt retains exact restoration evidence, never live permission",
        );
        assert!(!journal.snapshot().lab_gold_unlocked);
    }

    #[test]
    fn schema_one_restoration_without_authenticated_parent_remains_readable_but_censored() {
        let issued = qos_issue();
        let mut ledger = DecisionLedger::new();
        let parent = qos_applied(&mut ledger, &issued);
        let restoration = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        let sample = EndpointUtilitySample {
            decision_id: issued.correlation.ledger_correlation_id(),
            utility_micros: -250_000,
            resolved_cycle: 40,
            confounded: false,
        };
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued.clone(), 778));
        journal.observe_decisions(&[parent.clone(), restoration]);
        journal.observe_utilities(&[sample], 40);
        assert_eq!(journal.snapshot().measured_arms, 1);

        let authentic = journal.persisted();
        assert!(authentic.valid_for(origin()));
        assert_eq!(
            PairReceiptJournal::restore(origin(), 778, authentic.clone())
                .snapshot()
                .measured_arms,
            1
        );

        // Preserve the numeric u128 ExperimentId exactly: serde_json::Value
        // may round it. Schema-1 writers omitted only this child-parent witness.
        let saved_json = serde_json::to_string(&authentic).unwrap();
        let parent_witness = format!("\"parent_decision_id\":{},", parent.id.0);
        assert!(saved_json.contains(&parent_witness));
        let legacy_json = saved_json.replacen(&parent_witness, "", 1);
        let legacy: PairReceiptJournalPersisted =
            serde_json::from_str(&legacy_json).expect("old schema-1 remains readable");
        assert!(legacy.valid_for(origin()));
        let censored = PairReceiptJournal::restore(origin(), 778, legacy);
        assert_eq!(censored.snapshot().measured_arms, 0);
        assert_eq!(censored.snapshot().censored_arms, 1);
        assert_eq!(
            censored.snapshot().censor_reasons["censored-restored-unproven-parent"],
            1
        );
        assert!(censored.authenticated_sample(&sample).is_none());
        let twice = PairReceiptJournal::restore(origin(), 778, censored.persisted());
        assert_eq!(twice.snapshot().censored_total, 1);

        let mut foreign = authentic;
        foreign.entries[0]
            .restoration
            .as_mut()
            .unwrap()
            .parent_decision_id = Some(parent.id.0 + 10);
        assert!(!foreign.valid_for(origin()));
    }

    #[test]
    fn original_arms_must_be_root_decisions_even_with_valid_issuer_and_restore_child() {
        for treatment in [false, true] {
            let issued = issue(treatment, 10, 101);
            let mut ledger = DecisionLedger::new();
            let mut original = episode(
                &mut ledger,
                &issued,
                if treatment {
                    ActuatorDecisionOutcome::Applied
                } else {
                    ActuatorDecisionOutcome::Blocked
                },
                true,
            );
            original.envelope.hierarchy.parent =
                Some(crate::engine::decision_ledger::DecisionId(8_888));
            let mut journal = PairReceiptJournal::new(origin(), 778);
            assert!(journal.issue(issued.clone(), 778));
            journal.observe_decisions(&[original.clone()]);
            journal.observe_utilities(
                &[EndpointUtilitySample {
                    decision_id: issued.correlation.ledger_correlation_id(),
                    utility_micros: 10,
                    resolved_cycle: 130,
                    confounded: false,
                }],
                130,
            );
            let state = journal.snapshot();
            assert_eq!(state.censored_arms, 1, "role treatment={treatment}");
            assert_eq!(state.joined_decisions, 0);
            assert_eq!(state.measured_arms, 0);
            assert_eq!(state.certified_internal_pairs, 0);
            assert_eq!(state.censor_reasons["censored-issuer-or-receipt"], 1);
            assert!(journal.persisted().valid_for(origin()));
            let restored = PairReceiptJournal::restore(origin(), 778, journal.persisted());
            assert_eq!(restored.snapshot().censored_arms, 1);
        }

        let issued = qos_issue();
        let mut ledger = DecisionLedger::new();
        let mut child_as_original = qos_applied(&mut ledger, &issued);
        child_as_original.envelope.hierarchy.parent =
            Some(crate::engine::decision_ledger::DecisionId(42));
        let restore = qos_restore(
            &mut ledger,
            &issued,
            Some(child_as_original.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued.clone(), 778));
        journal.observe_decisions(&[child_as_original, restore]);
        let sample = EndpointUtilitySample {
            decision_id: issued.correlation.ledger_correlation_id(),
            utility_micros: -500,
            resolved_cycle: issued.issued_cycle + issued.horizon_cycles,
            confounded: false,
        };
        journal.observe_utilities(&[sample], sample.resolved_cycle);
        assert_eq!(journal.snapshot().measured_arms, 0);
        assert!(journal.authenticated_sample(&sample).is_none());
        assert_eq!(journal.snapshot().censored_arms, 1);
    }

    #[test]
    fn outer_decision_id_must_match_envelope_for_original_and_restoration() {
        for treatment in [false, true] {
            let issued = issue(treatment, 10, 101);
            let mut ledger = DecisionLedger::new();
            let mut original = episode(
                &mut ledger,
                &issued,
                if treatment {
                    ActuatorDecisionOutcome::Applied
                } else {
                    ActuatorDecisionOutcome::Blocked
                },
                true,
            );
            original.envelope.id = crate::engine::decision_ledger::DecisionId(original.id.0 + 99);
            let mut journal = PairReceiptJournal::new(origin(), 778);
            assert!(journal.issue(issued.clone(), 778));
            journal.observe_decisions(&[original]);
            journal.observe_utilities(
                &[EndpointUtilitySample {
                    decision_id: issued.correlation.ledger_correlation_id(),
                    utility_micros: 100,
                    resolved_cycle: 130,
                    confounded: false,
                }],
                130,
            );
            assert_eq!(journal.snapshot().joined_decisions, 0);
            assert_eq!(journal.snapshot().measured_arms, 0);
            assert_eq!(journal.snapshot().censored_arms, 1);
        }

        let issued = qos_issue();
        let mut ledger = DecisionLedger::new();
        let parent = qos_applied(&mut ledger, &issued);
        let mut restore = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        restore.envelope.id = crate::engine::decision_ledger::DecisionId(restore.id.0 + 99);
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued.clone(), 778));
        journal.observe_decisions(&[parent]);
        journal.observe_decisions(&[restore]);
        assert_eq!(journal.snapshot().measured_arms, 0);
        assert_eq!(journal.snapshot().censored_arms, 1);
    }

    #[test]
    fn inconsistent_terminal_lifecycle_or_future_settlement_never_authenticates_arm_or_restore() {
        use crate::engine::decision_ledger::DecisionLifecycle;
        for treatment in [false, true] {
            let issued = issue(treatment, 10, 101);
            let mut ledger = DecisionLedger::new();
            let original = episode(
                &mut ledger,
                &issued,
                if treatment {
                    ActuatorDecisionOutcome::Applied
                } else {
                    ActuatorDecisionOutcome::Blocked
                },
                true,
            );
            for future_settlement in [false, true] {
                let mut inconsistent = original.clone();
                if future_settlement {
                    inconsistent.settled_cycle = inconsistent
                        .envelope
                        .receipt
                        .as_ref()
                        .unwrap()
                        .observed_cycle
                        - 1;
                } else {
                    inconsistent.envelope.lifecycle = DecisionLifecycle::Failed;
                }
                let mut journal = PairReceiptJournal::new(origin(), 778);
                assert!(journal.issue(issued.clone(), 778));
                journal.observe_decisions(&[inconsistent]);
                let sample = EndpointUtilitySample {
                    decision_id: issued.correlation.ledger_correlation_id(),
                    utility_micros: 120,
                    resolved_cycle: 130,
                    confounded: false,
                };
                journal.observe_utilities(&[sample], 130);
                assert_eq!(journal.snapshot().measured_arms, 0);
                assert_eq!(journal.snapshot().censored_arms, 1);
                assert!(journal.authenticated_sample(&sample).is_none());
                assert_eq!(
                    PairReceiptJournal::restore(origin(), 778, journal.persisted())
                        .snapshot()
                        .measured_arms,
                    0
                );
            }
        }
        let issued = qos_issue();
        let mut ledger = DecisionLedger::new();
        let parent = qos_applied(&mut ledger, &issued);
        let mut restoration = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        restoration.envelope.lifecycle = DecisionLifecycle::Applied;
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued, 778));
        journal.observe_decisions(&[parent]);
        journal.observe_decisions(&[restoration]);
        assert_eq!(journal.snapshot().measured_arms, 0);
        assert_eq!(journal.snapshot().censored_arms, 1);
    }

    #[test]
    fn legacy_schema_one_checkpoint_missing_root_witness_keeps_history_without_credit() {
        let issued = issue(false, 10, 101);
        let mut ledger = DecisionLedger::new();
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued.clone(), 778));
        journal.observe_decisions(&[episode(
            &mut ledger,
            &issued,
            ActuatorDecisionOutcome::Blocked,
            true,
        )]);
        let sample = EndpointUtilitySample {
            decision_id: issued.correlation.ledger_correlation_id(),
            utility_micros: -100,
            resolved_cycle: 130,
            confounded: false,
        };
        journal.observe_utilities(&[sample], 130);
        assert_eq!(journal.snapshot().measured_arms, 1);
        // JSON Value cannot hold this u128 ExperimentId on all builds.
        // Preserve its original numeric encoding; strip only the optional
        // field that prior schema-1 checkpoint writers never recorded.
        let saved_json = serde_json::to_string(&journal.persisted()).unwrap();
        assert!(saved_json.contains("\"original_root_witnessed\":true,"));
        let legacy_json = saved_json.replace("\"original_root_witnessed\":true,", "");
        let legacy: PairReceiptJournalPersisted =
            serde_json::from_str(&legacy_json).expect("old schema-1 remains readable");
        assert!(legacy.valid_for(origin()));
        let restored = PairReceiptJournal::restore(origin(), 778, legacy);
        assert_eq!(restored.snapshot().measured_arms, 0);
        assert_eq!(restored.snapshot().censored_arms, 1);
        assert_eq!(
            restored.snapshot().censor_reasons["censored-restored-unproven-arm"],
            1
        );
        assert_eq!(restored.persisted().entries[0].utility_micros, Some(-100));
        assert!(restored.authenticated_sample(&sample).is_none());
        let twice = PairReceiptJournal::restore(origin(), 778, restored.persisted());
        assert_eq!(twice.snapshot().censored_total, 1);
    }

    #[test]
    fn qos_restoration_rejects_unauthenticated_parent_partial_and_conflicting_children() {
        let issued = qos_issue();
        let cases = [
            (
                false,
                ActuatorDecisionOutcome::Reverted,
                "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
                "acceleration-lease",
            ),
            (
                true,
                ActuatorDecisionOutcome::Reverted,
                "micro-canary treatment: rollback 1/2 effects; identity_skips=0",
                "acceleration-lease",
            ),
            (
                true,
                ActuatorDecisionOutcome::Reverted,
                "micro-canary treatment: rollback 2/2 effects; identity_skips=1",
                "acceleration-lease",
            ),
            (
                true,
                ActuatorDecisionOutcome::Reverted,
                "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
                "actuation-broker",
            ),
            (
                true,
                ActuatorDecisionOutcome::Reverted,
                "micro-canary treatment: rollback 2/2 effects; identity_skips=0 extra",
                "acceleration-lease",
            ),
        ];
        for (has_parent, outcome, detail, source) in cases {
            let mut ledger = DecisionLedger::new();
            let parent = qos_applied(&mut ledger, &issued);
            let restoration = qos_restore(
                &mut ledger,
                &issued,
                has_parent.then_some(parent.id),
                outcome,
                detail,
                source,
            );
            let mut journal = PairReceiptJournal::new(origin(), 778);
            assert!(journal.issue(issued.clone(), 778));
            journal.observe_decisions(&[parent]);
            journal.observe_decisions(&[restoration]);
            assert!(
                journal.snapshot().censored_arms >= 1,
                "{has_parent} {detail} {source}"
            );
            assert_eq!(journal.snapshot().measured_arms, 0);
        }

        let mut ledger = DecisionLedger::new();
        let parent = qos_applied(&mut ledger, &issued);
        let valid = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 1/1 effects; identity_skips=0",
            "acceleration-lease",
        );
        let duplicate_child = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued.clone(), 778));
        journal.observe_decisions(&[parent]);
        journal.observe_decisions(&[valid]);
        journal.observe_decisions(&[duplicate_child]);
        assert_eq!(
            journal.snapshot().censor_reasons["censored-restore-conflict"],
            1
        );
        assert_eq!(journal.snapshot().measured_arms, 0);

        let mut ledger = DecisionLedger::new();
        let parent = qos_applied(&mut ledger, &issued);
        let partial = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Failed,
            "micro-canary treatment: rollback 1/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued, 778));
        journal.observe_decisions(&[parent, partial]);
        assert_eq!(
            journal.snapshot().measured_arms,
            0,
            "negative real restore remains descriptive"
        );
        assert_eq!(
            journal.snapshot().censored_arms,
            0,
            "a witnessed failure is not a fabricated success"
        );
    }

    #[test]
    fn live_receipt_id_and_decision_id_collisions_censor_both_arms_before_any_credit() {
        for reuse_receipt_id in [false, true] {
            let mut journal = PairReceiptJournal::new(origin(), 778);
            let mut ledger = DecisionLedger::new();
            let control = issue(false, 10, 101);
            let treatment = issue(true, 130, 102);
            assert!(journal.issue(control.clone(), 778));
            assert!(journal.issue(treatment.clone(), 778));
            let original = episode(
                &mut ledger,
                &control,
                ActuatorDecisionOutcome::Blocked,
                true,
            );
            let mut competing = episode(
                &mut ledger,
                &treatment,
                ActuatorDecisionOutcome::Applied,
                true,
            );
            if reuse_receipt_id {
                competing.envelope.receipt.as_mut().unwrap().receipt_id =
                    original.envelope.receipt.as_ref().unwrap().receipt_id;
            } else {
                competing.id = original.id;
            }
            journal.observe_decisions(&[original, competing]);
            assert_eq!(journal.snapshot().censored_arms, 2);
            assert_eq!(journal.snapshot().joined_decisions, 1);
            journal.observe_utilities(
                &[EndpointUtilitySample {
                    decision_id: control.correlation.ledger_correlation_id(),
                    utility_micros: -100,
                    resolved_cycle: 130,
                    confounded: false,
                }],
                130,
            );
            assert_eq!(journal.snapshot().measured_arms, 0);
            assert!(journal
                .authenticated_sample(&EndpointUtilitySample {
                    decision_id: control.correlation.ledger_correlation_id(),
                    utility_micros: -100,
                    resolved_cycle: 130,
                    confounded: false,
                })
                .is_none());
            assert!(journal.persisted().valid_for(origin()));
        }
    }

    #[test]
    fn restoration_child_cannot_alias_another_arms_original_or_restore_receipt() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let first = qos_issue();
        let mut second = qos_issue();
        second.experiment_id = ExperimentId::new(123, 2).unwrap();
        second.correlation = ProbeCorrelation(102);
        assert!(journal.issue(first.clone(), 778));
        assert!(journal.issue(second.clone(), 778));
        let first_parent = qos_applied(&mut ledger, &first);
        let second_parent = qos_applied(&mut ledger, &second);
        journal.observe_decisions(&[first_parent.clone(), second_parent.clone()]);
        let mut child = qos_restore(
            &mut ledger,
            &first,
            Some(first_parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        child.envelope.receipt.as_mut().unwrap().receipt_id =
            second_parent.envelope.receipt.as_ref().unwrap().receipt_id;
        journal.observe_decisions(&[child]);
        assert_eq!(journal.snapshot().censored_arms, 2);
        assert_eq!(journal.snapshot().measured_arms, 0);
        assert!(journal.persisted().valid_for(origin()));
    }

    #[test]
    fn stale_local_applied_and_nonprospective_restored_checkpoint_never_certify() {
        let issued = qos_issue();
        let mut ledger = DecisionLedger::new();
        let mut delayed = qos_applied(&mut ledger, &issued);
        delayed.envelope.proposed_cycle = issued.issued_cycle + 1;
        delayed.envelope.receipt.as_mut().unwrap().observed_cycle = issued.issued_cycle + 1;
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued.clone(), 778));
        journal.observe_decisions(&[delayed]);
        assert_eq!(
            journal.snapshot().censor_reasons["censored-issuer-or-receipt"],
            1
        );

        let mut genuine = PairReceiptJournal::new(origin(), 778);
        assert!(genuine.issue(issued.clone(), 778));
        let parent = qos_applied(&mut ledger, &issued);
        let child = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        genuine.observe_decisions(&[parent]);
        genuine.observe_decisions(&[child]);
        assert!(genuine.persisted().valid_for(origin()));
        let mut forged_checkpoint = genuine.persisted();
        forged_checkpoint
            .entries
            .front_mut()
            .unwrap()
            .restoration
            .as_mut()
            .unwrap()
            .receipt_cycle = issued.issued_cycle;
        assert!(!forged_checkpoint.valid_for(origin()));
    }

    #[test]
    fn repeated_pre_restore_utility_is_idempotent_but_changed_value_is_a_conflict() {
        let issued = qos_issue();
        let mut ledger = DecisionLedger::new();
        let parent = qos_applied(&mut ledger, &issued);
        let restored = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        let sample = EndpointUtilitySample {
            decision_id: issued.correlation.ledger_correlation_id(),
            utility_micros: -35_000,
            resolved_cycle: issued.issued_cycle + issued.horizon_cycles,
            confounded: false,
        };
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued.clone(), 778));
        journal.observe_decisions(&[parent.clone()]);
        journal.observe_utilities(&[sample], 40);
        assert_eq!(journal.snapshot().measured_arms, 0);
        journal.observe_utilities(&[sample], 41);
        assert_eq!(journal.snapshot().replayed_total, 1);
        assert_eq!(journal.snapshot().censored_arms, 0);
        journal.observe_decisions(&[restored.clone()]);
        assert_eq!(journal.authenticated_sample(&sample), Some(issued));
        journal.observe_utilities(&[sample], 42);
        assert_eq!(journal.snapshot().replayed_total, 2);

        let mut conflicting = PairReceiptJournal::new(origin(), 778);
        assert!(conflicting.issue(qos_issue(), 778));
        conflicting.observe_decisions(&[parent, restored]);
        conflicting.observe_utilities(&[sample], 40);
        conflicting.observe_utilities(
            &[EndpointUtilitySample {
                utility_micros: sample.utility_micros + 1,
                ..sample
            }],
            41,
        );
        assert_eq!(conflicting.snapshot().measured_arms, 0);
        assert_eq!(
            conflicting.snapshot().censor_reasons["censored-measurement"],
            1
        );
    }

    #[test]
    fn same_cycle_as_after_snapshot_restoration_cannot_be_ordered_without_physical_cut() {
        let issued = qos_issue();
        let mut ledger = DecisionLedger::new();
        let parent = qos_applied(&mut ledger, &issued);
        let mut closing_cycle_child = qos_restore(
            &mut ledger,
            &issued,
            Some(parent.id),
            ActuatorDecisionOutcome::Reverted,
            "micro-canary treatment: rollback 2/2 effects; identity_skips=0",
            "acceleration-lease",
        );
        let close = issued.issued_cycle + issued.horizon_cycles;
        closing_cycle_child.envelope.proposed_cycle = close;
        closing_cycle_child
            .envelope
            .receipt
            .as_mut()
            .unwrap()
            .observed_cycle = close;
        let mut journal = PairReceiptJournal::new(origin(), 778);
        assert!(journal.issue(issued, 778));
        journal.observe_decisions(&[parent, closing_cycle_child]);
        assert_eq!(
            journal.snapshot().censor_reasons["censored-restore-lineage"],
            1
        );
        assert_eq!(journal.snapshot().measured_arms, 0);
    }

    fn issue(treatment: bool, cycle: u64, correlation: u64) -> CanaryArmIssue {
        CanaryArmIssue {
            experiment_id: ExperimentId::new(123, 1).unwrap(),
            correlation: ProbeCorrelation(correlation),
            treatment,
            family: ActuatorFamily::MarkovPrewarm,
            action_key: "markov_prewarm:predicted_app".into(),
            stratum_hash: 99,
            policy_version: 1,
            issued_cycle: cycle,
            horizon_cycles: 120,
            opened_cycle: 10,
            expires_cycle: 250,
        }
    }

    fn episode(
        ledger: &mut DecisionLedger,
        issued: &CanaryArmIssue,
        outcome: ActuatorDecisionOutcome,
        typed: bool,
    ) -> ResolvedDecisionEpisode {
        let mut event = ActuatorDecisionEvent::local(
            issued.action_key.clone(),
            "app:opaque",
            issued.issued_cycle,
            outcome,
            "focus-markov",
            if issued.treatment {
                "coalition_members=1 cache_bytes=4096 conflict_skips=0"
            } else {
                "micro-canary deliberate control: admitted prewarm withheld"
            },
        )
        .with_correlation(issued.correlation.ledger_correlation_id());
        if typed {
            event = event.with_canary_issuer(Some(issued.clone()));
        }
        let mut events = CycleDecisionEvents::default();
        events.push(event);
        ledger.ingest_cycle_events(&mut events).remove(0)
    }

    #[test]
    fn issued_pair_binds_actual_decision_ids_and_measured_correlation_not_ids() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let control = issue(false, 10, 101);
        let treatment = issue(true, 130, 102);
        assert!(journal.issue(control.clone(), 778));
        assert!(journal.issue(treatment.clone(), 778));
        let control_receipt = episode(
            &mut ledger,
            &control,
            ActuatorDecisionOutcome::Blocked,
            true,
        );
        let treatment_receipt = episode(
            &mut ledger,
            &treatment,
            ActuatorDecisionOutcome::Applied,
            true,
        );
        journal.observe_decisions(&[control_receipt.clone(), treatment_receipt.clone()]);
        let bound = journal.snapshot();
        assert_eq!(bound.joined_decisions, 2);
        assert_ne!(
            control_receipt.id.0,
            control.correlation.ledger_correlation_id(),
            "DecisionId and correlation are deliberately separate namespaces"
        );
        journal.observe_utilities(
            &[
                EndpointUtilitySample {
                    decision_id: control.correlation.ledger_correlation_id(),
                    utility_micros: -100_000,
                    resolved_cycle: 130,
                    confounded: false,
                },
                EndpointUtilitySample {
                    decision_id: treatment.correlation.ledger_correlation_id(),
                    utility_micros: 200_000,
                    resolved_cycle: 250,
                    confounded: false,
                },
            ],
            250,
        );
        let proof = journal.snapshot();
        assert_eq!(proof.measured_arms, 2);
        assert_eq!(proof.certified_internal_pairs, 1);
        assert_eq!(proof.latest_internal_estimate.as_ref().unwrap().samples, 1);
        assert!(!proof.lab_gold_unlocked);
        assert_eq!(proof.decision_examples.len(), 2);
        assert!(proof
            .decision_examples
            .iter()
            .all(|sample| sample.decision_id.is_some()));
    }

    #[test]
    fn typed_safety_blocked_is_not_deliberate_control_even_with_exact_issuer_and_decision_id() {
        for (source, detail) in [
            ("focus-markov", "protected process: safety blocked"),
            (
                "actuation-broker",
                "micro-canary deliberate control: admitted prewarm withheld",
            ),
            ("focus-markov", "recorded execution"),
        ] {
            let mut journal = PairReceiptJournal::new(origin(), 778);
            let mut ledger = DecisionLedger::new();
            let control = issue(false, 10, 101);
            assert!(journal.issue(control.clone(), 778));
            let mut outcome = episode(
                &mut ledger,
                &control,
                ActuatorDecisionOutcome::Blocked,
                true,
            );
            let receipt = outcome.envelope.receipt.as_mut().unwrap();
            receipt.detail = detail.into();
            receipt.attribution = Some(ReceiptAttribution::local(source));
            assert_eq!(outcome.envelope.canary_issuer.as_ref(), Some(&control));
            journal.observe_decisions(&[outcome]);
            journal.observe_utilities(
                &[EndpointUtilitySample {
                    decision_id: control.correlation.ledger_correlation_id(),
                    utility_micros: -777,
                    resolved_cycle: 130,
                    confounded: false,
                }],
                130,
            );
            let proof = journal.snapshot();
            assert_eq!(proof.joined_decisions, 0, "{source}: {detail}");
            assert_eq!(proof.measured_arms, 0, "{source}: {detail}");
            assert_eq!(proof.certified_internal_pairs, 0);
            assert_eq!(proof.censor_reasons["censored-issuer-or-receipt"], 1);
        }
    }

    #[test]
    fn nonexecuted_treatment_and_restored_legacy_control_cannot_gain_causal_credit() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let treatment = issue(true, 10, 101);
        assert!(journal.issue(treatment.clone(), 778));
        let mut claimed = episode(
            &mut ledger,
            &treatment,
            ActuatorDecisionOutcome::Applied,
            true,
        );
        claimed.envelope.receipt.as_mut().unwrap().detail =
            "coalition_members=0 cache_bytes=0 conflict_skips=0".into();
        journal.observe_decisions(&[claimed]);
        assert_eq!(
            journal.snapshot().censor_reasons["censored-issuer-or-receipt"],
            1
        );

        let mut original = PairReceiptJournal::new(origin(), 778);
        let control = issue(false, 10, 101);
        assert!(original.issue(control.clone(), 778));
        original.observe_decisions(&[episode(
            &mut ledger,
            &control,
            ActuatorDecisionOutcome::Blocked,
            true,
        )]);
        original.observe_utilities(
            &[EndpointUtilitySample {
                decision_id: control.correlation.ledger_correlation_id(),
                utility_micros: -500_000,
                resolved_cycle: 130,
                confounded: false,
            }],
            130,
        );
        assert_eq!(original.snapshot().measured_arms, 1);
        let mut legacy = original.persisted();
        legacy.entries.front_mut().unwrap().receipt_detail = "blocked-by-safety".into();
        assert!(
            legacy.valid_for(origin()),
            "prior persisted schema remains readable"
        );
        let retired = PairReceiptJournal::restore(origin(), 778, legacy);
        let proof = retired.snapshot();
        assert_eq!(proof.retained_arms, 1);
        assert_eq!(proof.measured_arms, 0);
        assert_eq!(proof.certified_internal_pairs, 0);
        assert_eq!(proof.censor_reasons["censored-restored-unproven-arm"], 1);
        assert_eq!(
            retired.persisted().entries[0].utility_micros,
            Some(-500_000),
            "negative measured history is not discarded"
        );
        let restarted = PairReceiptJournal::restore(origin(), 778, retired.persisted());
        assert_eq!(
            restarted.snapshot().censored_total,
            1,
            "restoring a quarantined receipt never counts an extra censor"
        );
        assert!(!restarted.snapshot().lab_gold_unlocked);
    }

    #[test]
    fn restored_conflicted_receipt_cannot_bind_or_gain_utility_proof() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let issued = issue(true, 10, 101);
        assert!(journal.issue(issued.clone(), 778));
        let mut conflicted = episode(&mut ledger, &issued, ActuatorDecisionOutcome::Applied, true);
        assert!(conflicted.envelope.receipt.is_some());
        conflicted.envelope.empirical_conflict = true;
        journal.observe_decisions(&[conflicted]);
        journal.observe_utilities(
            &[EndpointUtilitySample {
                decision_id: issued.correlation.ledger_correlation_id(),
                utility_micros: 100_000,
                resolved_cycle: 130,
                confounded: false,
            }],
            130,
        );
        let status = journal.snapshot();
        assert_eq!(status.joined_decisions, 0);
        assert_eq!(status.measured_arms, 0);
        assert_eq!(status.certified_internal_pairs, 0);
        assert_eq!(status.censor_reasons["censored-issuer-or-receipt"], 1);
        assert!(!status.lab_gold_unlocked);
    }

    #[test]
    fn zero_receipt_identity_never_binds_issued_canary_arm() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let issued = issue(true, 10, 101);
        assert!(journal.issue(issued.clone(), 778));
        let mut restored = episode(&mut ledger, &issued, ActuatorDecisionOutcome::Applied, true);
        restored.envelope.receipt.as_mut().unwrap().receipt_id = 0;
        journal.observe_decisions(&[restored]);
        journal.observe_utilities(
            &[EndpointUtilitySample {
                decision_id: issued.correlation.ledger_correlation_id(),
                utility_micros: 100_000,
                resolved_cycle: 130,
                confounded: false,
            }],
            130,
        );
        let status = journal.snapshot();
        assert_eq!(status.joined_decisions, 0);
        assert_eq!(status.measured_arms, 0);
        assert_eq!(status.certified_internal_pairs, 0);
        assert!(!status.lab_gold_unlocked);
    }

    #[test]
    fn identical_repeated_utility_preserves_previous_measured_arm() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let issued = issue(true, 10, 101);
        assert!(journal.issue(issued.clone(), 778));
        journal.observe_decisions(&[episode(
            &mut ledger,
            &issued,
            ActuatorDecisionOutcome::Applied,
            true,
        )]);
        let sample = EndpointUtilitySample {
            decision_id: issued.correlation.ledger_correlation_id(),
            utility_micros: -100_000,
            resolved_cycle: 130,
            confounded: false,
        };
        journal.observe_utilities(&[sample], 130);
        assert_eq!(journal.snapshot().measured_arms, 1);
        journal.observe_utilities(&[sample], 131);
        let status = journal.snapshot();
        assert_eq!(status.measured_arms, 1);
        assert_eq!(status.censored_total, 0);
        assert_eq!(status.replayed_total, 1);
    }

    #[test]
    fn exact_receipt_replay_is_idempotent_but_changed_local_receipt_is_censored() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let issued = issue(true, 10, 101);
        assert!(journal.issue(issued.clone(), 778));
        let original = episode(&mut ledger, &issued, ActuatorDecisionOutcome::Applied, true);
        journal.observe_decisions(&[original.clone()]);
        assert_eq!(journal.snapshot().joined_decisions, 1);
        journal.observe_decisions(&[original.clone()]);
        assert_eq!(journal.snapshot().replayed_total, 1);
        assert_eq!(journal.snapshot().joined_decisions, 1);
        let mut changed = original;
        changed.envelope.receipt.as_mut().unwrap().receipt_id += 999;
        journal.observe_decisions(&[changed]);
        // The historical binding stays countable, but is permanently
        // censored: dropping it would conceal the contradictory receipt.
        assert_eq!(journal.snapshot().joined_decisions, 1);
        assert_eq!(
            journal.snapshot().censor_reasons["censored-receipt-conflict"],
            1
        );
        let sample = EndpointUtilitySample {
            decision_id: issued.correlation.ledger_correlation_id(),
            utility_micros: -400_000,
            resolved_cycle: 130,
            confounded: false,
        };
        journal.observe_utilities(&[sample], 130);
        assert!(journal.authenticated_sample(&sample).is_none());
        assert_eq!(journal.snapshot().certified_internal_pairs, 0);
        assert!(!journal.snapshot().lab_gold_unlocked);
    }

    #[test]
    fn restored_wrong_role_or_legacy_missing_receipt_id_cannot_authenticate() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let issued = issue(true, 10, 101);
        journal.issue(issued.clone(), 778);
        journal.observe_decisions(&[episode(
            &mut ledger,
            &issued,
            ActuatorDecisionOutcome::Applied,
            true,
        )]);
        let sample = EndpointUtilitySample {
            decision_id: issued.correlation.ledger_correlation_id(),
            utility_micros: -55_000,
            resolved_cycle: 130,
            confounded: false,
        };
        journal.observe_utilities(&[sample], 130);
        assert!(journal.authenticated_sample(&sample).is_some());
        let saved = journal.persisted();
        let mut wrong_role = saved.clone();
        wrong_role.entries[0].disposition = Some(ExecutionDisposition::Failed);
        assert!(!wrong_role.valid_for(origin()));
        assert_eq!(
            PairReceiptJournal::restore(origin(), 778, wrong_role)
                .snapshot()
                .retained_arms,
            0
        );
        let mut legacy = saved;
        legacy.entries[0].receipt_id = None;
        assert!(legacy.valid_for(origin()), "old schema remains readable");
        let restored = PairReceiptJournal::restore(origin(), 778, legacy);
        assert!(restored.authenticated_sample(&sample).is_none());
        assert_eq!(restored.snapshot().certified_internal_pairs, 0);
    }

    #[test]
    fn weak_join_wrong_issuer_imported_early_and_replay_fail_closed() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let original = issue(true, 10, 101);
        assert!(journal.issue(original.clone(), 778));
        assert!(!journal.issue(original.clone(), 778));
        assert_eq!(journal.snapshot().replayed_total, 1);
        let mut contradictory = original.clone();
        contradictory.action_key = "interaction_qos:foreground@standard".into();
        assert!(!journal.issue(contradictory, 778));
        journal.observe_decisions(&[episode(
            &mut ledger,
            &original,
            ActuatorDecisionOutcome::Applied,
            false,
        )]);
        journal.observe_utilities(
            &[EndpointUtilitySample {
                decision_id: original.correlation.ledger_correlation_id(),
                utility_micros: 100_000,
                resolved_cycle: 130,
                confounded: false,
            }],
            130,
        );
        let status = journal.snapshot();
        assert_eq!(status.joined_decisions, 0);
        assert_eq!(status.measured_arms, 0);
        assert!(status.censored_arms > 0);
        assert_eq!(status.certified_internal_pairs, 0);
        assert!(!status.lab_gold_unlocked);

        let mut early = PairReceiptJournal::new(origin(), 778);
        assert!(early.issue(original.clone(), 778));
        early.observe_decisions(&[episode(
            &mut ledger,
            &original,
            ActuatorDecisionOutcome::Applied,
            true,
        )]);
        early.observe_utilities(
            &[EndpointUtilitySample {
                decision_id: original.correlation.ledger_correlation_id(),
                utility_micros: -300_000,
                resolved_cycle: 30,
                confounded: false,
            }],
            30,
        );
        assert_eq!(early.snapshot().censor_reasons["censored-measurement"], 1);
        assert_eq!(early.snapshot().certified_internal_pairs, 0);
    }

    #[test]
    fn restart_quarantines_pending_and_preserves_closed_negative_windows() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let control = issue(false, 10, 101);
        let pending = issue(true, 130, 102);
        assert!(journal.issue(control.clone(), 778));
        assert!(journal.issue(pending.clone(), 778));
        journal.observe_decisions(&[episode(
            &mut ledger,
            &control,
            ActuatorDecisionOutcome::Blocked,
            true,
        )]);
        journal.observe_utilities(
            &[EndpointUtilitySample {
                decision_id: control.correlation.ledger_correlation_id(),
                utility_micros: -300_000,
                resolved_cycle: 130,
                confounded: false,
            }],
            130,
        );
        let saved = journal.persisted();
        let serialized = serde_json::to_vec(&saved).unwrap();
        let decoded: PairReceiptJournalPersisted = serde_json::from_slice(&serialized).unwrap();
        assert!(decoded.valid_for(origin()));
        let mut resumed = PairReceiptJournal::restore(origin(), 999, decoded);
        assert_eq!(resumed.snapshot().measured_arms, 1);
        assert_eq!(resumed.snapshot().censor_reasons["censored-restart"], 1);
        assert!(!resumed.issue(pending.clone(), 778));
        resumed.observe_decisions(&[episode(
            &mut ledger,
            &pending,
            ActuatorDecisionOutcome::Applied,
            true,
        )]);
        assert_eq!(resumed.snapshot().certified_internal_pairs, 0);
        assert_eq!(resumed.snapshot().joined_decisions, 1);
        let mut hostile = saved;
        hostile.entries[0].daemon_epoch = 0;
        assert!(!hostile.valid_for(origin()));
        assert_eq!(
            PairReceiptJournal::restore(origin(), 999, hostile)
                .snapshot()
                .retained_arms,
            0
        );
    }

    #[test]
    fn overlapping_arms_and_confounded_samples_cannot_certify_pairs() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let control = issue(false, 10, 101);
        let treatment = issue(true, 20, 102);
        journal.issue(control.clone(), 778);
        journal.issue(treatment.clone(), 778);
        journal.observe_decisions(&[
            episode(
                &mut ledger,
                &control,
                ActuatorDecisionOutcome::Blocked,
                true,
            ),
            episode(
                &mut ledger,
                &treatment,
                ActuatorDecisionOutcome::Applied,
                true,
            ),
        ]);
        journal.observe_utilities(
            &[
                EndpointUtilitySample {
                    decision_id: control.correlation.ledger_correlation_id(),
                    utility_micros: -50_000,
                    resolved_cycle: 130,
                    confounded: false,
                },
                EndpointUtilitySample {
                    decision_id: treatment.correlation.ledger_correlation_id(),
                    utility_micros: 200_000,
                    resolved_cycle: 140,
                    confounded: false,
                },
            ],
            140,
        );
        assert_eq!(journal.snapshot().measured_arms, 2);
        assert_eq!(journal.snapshot().certified_internal_pairs, 0);
        let mut broken = PairReceiptJournal::new(origin(), 778);
        broken.issue(control.clone(), 778);
        broken.observe_decisions(&[episode(
            &mut ledger,
            &control,
            ActuatorDecisionOutcome::Blocked,
            true,
        )]);
        broken.observe_utilities(
            &[EndpointUtilitySample {
                decision_id: control.correlation.ledger_correlation_id(),
                utility_micros: 123,
                resolved_cycle: 130,
                confounded: true,
            }],
            130,
        );
        assert_eq!(broken.snapshot().censor_reasons["censored-measurement"], 1);
    }

    #[test]
    fn treatment_first_negative_pair_is_kept_as_internal_utility_not_gold() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let treatment = issue(true, 10, 101);
        let control = issue(false, 130, 102);
        assert!(journal.issue(treatment.clone(), 778));
        assert!(journal.issue(control.clone(), 778));
        journal.observe_decisions(&[
            episode(
                &mut ledger,
                &treatment,
                ActuatorDecisionOutcome::Applied,
                true,
            ),
            episode(
                &mut ledger,
                &control,
                ActuatorDecisionOutcome::Blocked,
                true,
            ),
        ]);
        journal.observe_utilities(
            &[
                EndpointUtilitySample {
                    decision_id: treatment.correlation.ledger_correlation_id(),
                    utility_micros: -500_000,
                    resolved_cycle: 130,
                    confounded: false,
                },
                EndpointUtilitySample {
                    decision_id: control.correlation.ledger_correlation_id(),
                    utility_micros: 100_000,
                    resolved_cycle: 250,
                    confounded: false,
                },
            ],
            250,
        );
        let status = journal.snapshot();
        assert_eq!(status.certified_internal_pairs, 1);
        let estimate = status.latest_internal_estimate.as_ref().unwrap();
        assert!(estimate.mean < 0.0);
        assert_eq!(
            estimate.verdict,
            crate::engine::sequential_benefit::BenefitVerdict::Insufficient
        );
        assert!(!status.lab_gold_unlocked);
    }

    #[test]
    fn contradictory_decision_id_and_incomplete_experiment_deadline_fail_closed() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let control = issue(false, 10, 101);
        let treatment = issue(true, 130, 102);
        journal.issue(control.clone(), 778);
        journal.issue(treatment.clone(), 778);
        let true_control = episode(
            &mut ledger,
            &control,
            ActuatorDecisionOutcome::Blocked,
            true,
        );
        let mut forged = true_control.clone();
        forged.envelope.ledger_correlation = Some(treatment.correlation.ledger_correlation_id());
        forged.envelope.canary_issuer = Some(treatment.clone());
        forged.envelope.proposed_cycle = treatment.issued_cycle;
        forged.envelope.receipt.as_mut().unwrap().observed_cycle = treatment.issued_cycle;
        forged.envelope.receipt.as_mut().unwrap().disposition = ExecutionDisposition::Applied;
        forged.envelope.receipt.as_mut().unwrap().detail =
            "coalition_members=1 cache_bytes=4096 conflict_skips=0".into();
        journal.observe_decisions(&[true_control, forged]);
        assert_eq!(journal.snapshot().joined_decisions, 1);
        assert_eq!(
            journal.snapshot().censor_reasons["censored-duplicate-decision"],
            2,
            "both arms sharing one DecisionId are untrustworthy, including the first"
        );
        assert_eq!(journal.snapshot().certified_internal_pairs, 0);

        let mut deadline = PairReceiptJournal::new(origin(), 778);
        let late = issue(true, 200, 103);
        assert!(deadline.issue(late, 778));
        assert_eq!(
            deadline.snapshot().censor_reasons["censored-horizon-after-expiry"],
            1
        );
        assert!(deadline.snapshot().latest_internal_estimate.is_none());
    }

    #[test]
    fn corrupt_persisted_windows_and_roles_are_rejected_without_resurrection() {
        let mut journal = PairReceiptJournal::new(origin(), 778);
        let mut ledger = DecisionLedger::new();
        let control = issue(false, 10, 101);
        journal.issue(control.clone(), 778);
        journal.observe_decisions(&[episode(
            &mut ledger,
            &control,
            ActuatorDecisionOutcome::Blocked,
            true,
        )]);
        journal.observe_utilities(
            &[EndpointUtilitySample {
                decision_id: control.correlation.ledger_correlation_id(),
                utility_micros: -100,
                resolved_cycle: 130,
                confounded: false,
            }],
            130,
        );
        let saved = journal.persisted();
        let mut corrupted = saved.clone();
        corrupted.entries[0].sample_cycle = Some(11);
        assert!(!corrupted.valid_for(origin()));
        let mut corrupted = saved.clone();
        corrupted.entries[0].receipt_cycle = None;
        assert!(!corrupted.valid_for(origin()));
        let mut corrupted = saved.clone();
        corrupted.entries.push_back(saved.entries[0].clone());
        assert!(!corrupted.valid_for(origin()));
        let other = ExplorationOrigin {
            installation_id: 44,
            ..origin()
        };
        assert!(!saved.valid_for(other));
        assert_eq!(
            PairReceiptJournal::restore(other, 999, saved)
                .snapshot()
                .retained_arms,
            0
        );
    }
}

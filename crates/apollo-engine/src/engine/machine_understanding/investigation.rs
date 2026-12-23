//! Prospective, read-only investigation of an existing technical series.
//!
//! This is deliberately NOT an action experiment: "no intervention" denotes
//! a previously committed persistence *prediction* of the natural signal,
//! not an observed counterfactual about what an Apollo action would cause.
//! No candidate can alter a permit, a decision, Gold or the active predictor.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::types::{
    DescriptorId, EntityId, MachineFact, ObservationQuality, SourceId, UnderstandingIdentity, Unit,
    WorkloadClass,
};

pub const MAX_INVESTIGATION_HISTORY: usize = 16;
const MAX_OBSERVATIONS: u16 = 64;
const MIN_INDEPENDENT_OUTCOMES: u16 = 12;
const BUCKET_NS: u64 = 5_000_000_000;
const MIN_HORIZON_NS: u64 = 100_000_000;
const MAX_HORIZON_NS: u64 = 10_000_000_000;
const MAX_LIFETIME_NS: u64 = 15 * 60_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InvestigationVerdict {
    Collecting,
    BetterThanPersistence,
    WorseThanPersistence,
    Inconclusive,
    Censored,
}

/// Exploratory winner on a shared prospective holdout. A later independent
/// holdout is required for any real model admission by the existing owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExploratoryMethod {
    OneStepTrend,
    TwoPointMean,
}

/// A second, prospective holdout in a technical workload that was never
/// sampled while choosing the exploratory method. No stage grants authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransferVerdict {
    AwaitingNewContext,
    Collecting,
    Supported,
    Rejected,
    Inconclusive,
    Censored,
}

/// A technical-only, prequential receipt.  Never records a raw host value,
/// personal identifier or a causal action effect. Issued before resolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchOutcomeReceipt {
    pub transfer: bool,
    pub source: SourceId,
    pub source_generation: u64,
    pub entity: EntityId,
    pub descriptor: DescriptorId,
    pub daemon_epoch: u64,
    pub workload_id: u64,
    pub workload: WorkloadClass,
    pub issued_sequence: u64,
    pub resolved_sequence: u64,
    pub resolved_fact: super::types::FactId,
    pub issued_ns: u64,
    pub resolved_ns: u64,
    pub ingested_ns: u64,
    pub baseline_abs_error: f64,
    pub trend_abs_error: f64,
    pub mean_abs_error: f64,
}

/// A bounded, predeclared two-method comparison against an independently
/// issued observational persistence baseline. No causal or RSI authority.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvestigationSummary {
    pub id: u64,
    pub source: SourceId,
    pub source_generation: u64,
    pub entity: EntityId,
    pub descriptor: DescriptorId,
    pub unit: Unit,
    pub started_ns: u64,
    pub updated_ns: u64,
    pub issue_context: WorkloadClass,
    /// Technical classes examined while choosing the exploratory method.
    /// No process IDs, host identity or personal content are persisted.
    #[serde(default)]
    pub explored_contexts: Vec<WorkloadClass>,
    /// Workload identifiers actually witnessed during method selection.
    /// Required to validate distinct heldout provenance after restart.
    #[serde(default)]
    pub explored_workload_ids: Vec<u64>,
    pub status: InvestigationVerdict,
    pub observations: u16,
    pub independent_outcomes: u16,
    pub censored_outcomes: u16,
    pub contexts_evaluated: u8,
    /// Number of independent outcomes in a different, genuinely observed
    /// workload context. Not transfer to a new host or OS.
    pub different_context_outcomes: u16,
    pub trend_mae: Option<f64>,
    pub two_point_mean_mae: Option<f64>,
    pub persistence_mae: Option<f64>,
    /// Paired improvement (persistence error minus trend error) lower bound.
    pub improvement_lower_95: Option<f64>,
    pub improvement_upper_95: Option<f64>,
    #[serde(default)]
    pub two_point_improvement_lower_95: Option<f64>,
    #[serde(default)]
    pub two_point_improvement_upper_95: Option<f64>,
    #[serde(default)]
    pub exploratory_method: Option<ExploratoryMethod>,
    /// A truly distinct prospective workload holdout, never exploratory
    /// selection data, and never a causal or cross-host experiment.
    #[serde(default)]
    pub transfer_status: Option<TransferVerdict>,
    #[serde(default)]
    pub transfer_context: Option<WorkloadClass>,
    #[serde(default)]
    pub transfer_workload_id: Option<u64>,
    #[serde(default)]
    pub transfer_observations: u16,
    #[serde(default)]
    pub transfer_independent_outcomes: u16,
    #[serde(default)]
    pub transfer_censored_outcomes: u16,
    #[serde(default)]
    pub transfer_method_mae: Option<f64>,
    #[serde(default)]
    pub transfer_persistence_mae: Option<f64>,
    #[serde(default)]
    pub transfer_improvement_lower_95: Option<f64>,
    #[serde(default)]
    pub transfer_improvement_upper_95: Option<f64>,
    /// Completely explicit: neither prediction nor synthetic evidence may
    /// authorize an intervention or claim benefit caused by Apollo.
    pub causal_verified: bool,
    pub admitted: bool,
    /// Bounded live read-only receipts. Never restored as runnable evidence,
    /// never part of the private aggregate checkpoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcome_receipts: Vec<ResearchOutcomeReceipt>,
    /// Both methods were prospectively measured in the selected heldout
    /// workload; only exploratory_method can determine transfer_status.
    #[serde(default)]
    pub transfer_trend_mae: Option<f64>,
    #[serde(default)]
    pub transfer_mean_mae: Option<f64>,
    #[serde(default)]
    pub transfer_trend_lower: Option<f64>,
    #[serde(default)]
    pub transfer_mean_lower: Option<f64>,
}

impl InvestigationSummary {
    pub fn well_formed_historical(&self) -> bool {
        let paired_transfer = [
            self.transfer_trend_mae,
            self.transfer_mean_mae,
            self.transfer_trend_lower,
            self.transfer_mean_lower,
        ];
        let paired_shape = paired_transfer.iter().all(Option::is_none)
            || (paired_transfer.iter().all(Option::is_some)
                && self.transfer_status.is_some_and(|status| {
                    matches!(
                        status,
                        TransferVerdict::Supported
                            | TransferVerdict::Rejected
                            | TransferVerdict::Inconclusive
                    )
                })
                && self
                    .transfer_trend_mae
                    .is_some_and(|v| v.is_finite() && v >= 0.0)
                && self
                    .transfer_mean_mae
                    .is_some_and(|v| v.is_finite() && v >= 0.0)
                && self.transfer_trend_lower.is_some_and(f64::is_finite)
                && self.transfer_mean_lower.is_some_and(f64::is_finite)
                && self.exploratory_method.is_some_and(|method| {
                    self.transfer_method_mae
                        .zip(match method {
                            ExploratoryMethod::OneStepTrend => self.transfer_trend_mae,
                            ExploratoryMethod::TwoPointMean => self.transfer_mean_mae,
                        })
                        .is_some_and(|(chosen, measured)| (chosen - measured).abs() <= 1e-9)
                }));
        let transferable = match self.transfer_status {
            None => {
                self.transfer_context.is_none()
                    && self.transfer_workload_id.is_none()
                    && self.transfer_observations == 0
                    && self.transfer_independent_outcomes == 0
                    && self.transfer_censored_outcomes == 0
                    && self.transfer_method_mae.is_none()
                    && self.transfer_persistence_mae.is_none()
                    && self.transfer_improvement_lower_95.is_none()
                    && self.transfer_improvement_upper_95.is_none()
            }
            Some(TransferVerdict::AwaitingNewContext | TransferVerdict::Collecting) => false,
            Some(TransferVerdict::Censored | TransferVerdict::Inconclusive) => {
                self.exploratory_method.is_some()
                    && u32::from(self.transfer_independent_outcomes)
                        + u32::from(self.transfer_censored_outcomes)
                        <= u32::from(self.transfer_observations)
            }
            Some(TransferVerdict::Supported | TransferVerdict::Rejected) => {
                let (Some(mae), Some(baseline), Some(low), Some(high)) = (
                    self.transfer_method_mae,
                    self.transfer_persistence_mae,
                    self.transfer_improvement_lower_95,
                    self.transfer_improvement_upper_95,
                ) else {
                    return false;
                };
                self.exploratory_method.is_some()
                    && self.transfer_context.is_some_and(|c| {
                        c != WorkloadClass::Unknown
                            && c != self.issue_context
                            && !self.explored_contexts.contains(&c)
                    })
                    && !self.explored_contexts.is_empty()
                    && !self.explored_workload_ids.is_empty()
                    && self
                        .transfer_workload_id
                        .is_some_and(|id| id > 0 && !self.explored_workload_ids.contains(&id))
                    && self.transfer_independent_outcomes >= MIN_INDEPENDENT_OUTCOMES
                    && u32::from(self.transfer_independent_outcomes)
                        + u32::from(self.transfer_censored_outcomes)
                        <= u32::from(self.transfer_observations)
                    && mae >= 0.0
                    && baseline >= 0.0
                    && low <= high
                    && match self.transfer_status {
                        Some(TransferVerdict::Supported) => {
                            baseline > 1e-9 && baseline - mae >= baseline * 0.10 && low > 0.0
                        }
                        Some(TransferVerdict::Rejected) => high < 0.0,
                        _ => false,
                    }
            }
        };
        let bounds_valid = [
            (self.improvement_lower_95, self.improvement_upper_95),
            (
                self.two_point_improvement_lower_95,
                self.two_point_improvement_upper_95,
            ),
        ]
        .iter()
        .all(|(low, high)| match (low, high) {
            (Some(low), Some(high)) => low <= high,
            (None, None) => true,
            _ => false,
        });
        let screened = if matches!(
            self.status,
            InvestigationVerdict::BetterThanPersistence
                | InvestigationVerdict::WorseThanPersistence
        ) {
            let (
                Some(persistence),
                Some(trend),
                Some(mean),
                Some(trend_low),
                Some(trend_high),
                Some(mean_low),
                Some(mean_high),
            ) = (
                self.persistence_mae,
                self.trend_mae,
                self.two_point_mean_mae,
                self.improvement_lower_95,
                self.improvement_upper_95,
                self.two_point_improvement_lower_95,
                self.two_point_improvement_upper_95,
            )
            else {
                return false;
            };
            let trend_supported =
                persistence > 1e-9 && persistence - trend >= 0.10 * persistence && trend_low > 0.0;
            let mean_supported =
                persistence > 1e-9 && persistence - mean >= 0.10 * persistence && mean_low > 0.0;
            self.independent_outcomes >= MIN_INDEPENDENT_OUTCOMES
                && self.contexts_evaluated > 0
                && match self.status {
                    InvestigationVerdict::BetterThanPersistence => {
                        (trend_supported || mean_supported)
                            && self.exploratory_method.is_some_and(|winner| match winner {
                                ExploratoryMethod::OneStepTrend => trend_supported,
                                ExploratoryMethod::TwoPointMean => mean_supported,
                            })
                    }
                    InvestigationVerdict::WorseThanPersistence => {
                        trend_high < 0.0 && mean_high < 0.0 && self.exploratory_method.is_none()
                    }
                    _ => false,
                }
        } else {
            self.exploratory_method.is_none()
        };
        self.id > 0
            && self.source.0 > 0
            && self.source_generation > 0
            && self.entity.0 > 0
            && self.started_ns > 0
            && self.updated_ns >= self.started_ns
            && self.observations <= MAX_OBSERVATIONS
            && self.transfer_observations <= MAX_OBSERVATIONS
            && self.explored_contexts.len() <= 6
            && self.explored_workload_ids.len() <= usize::from(MAX_OBSERVATIONS)
            && self.explored_workload_ids.iter().all(|id| *id > 0)
            && self
                .explored_workload_ids
                .windows(2)
                .all(|pair| pair[0] < pair[1])
            && self
                .explored_contexts
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
                .len()
                == self.explored_contexts.len()
            && u32::from(self.independent_outcomes) + u32::from(self.censored_outcomes)
                <= u32::from(self.observations)
            && (self.independent_outcomes == 0 || self.contexts_evaluated > 0)
            && self.contexts_evaluated <= 6
            && self.different_context_outcomes <= self.independent_outcomes
            && transferable
            && self.status != InvestigationVerdict::Collecting
            && self.outcome_receipts.is_empty()
            && paired_shape
            && bounds_valid
            && screened
            && !self.causal_verified
            && !self.admitted
            && [
                self.trend_mae,
                self.two_point_mean_mae,
                self.persistence_mae,
                self.improvement_lower_95,
                self.improvement_upper_95,
                self.two_point_improvement_lower_95,
                self.two_point_improvement_upper_95,
                self.transfer_method_mae,
                self.transfer_persistence_mae,
                self.transfer_improvement_lower_95,
                self.transfer_improvement_upper_95,
            ]
            .iter()
            .flatten()
            .all(|value| value.is_finite())
            && [
                self.trend_mae,
                self.two_point_mean_mae,
                self.persistence_mae,
            ]
            .iter()
            .flatten()
            .all(|value| *value >= 0.0)
    }
}

#[derive(Clone, Copy)]
struct Sample {
    sequence: u64,
    at_ns: u64,
    value: f64,
    workload: WorkloadClass,
    workload_id: u64,
}

#[derive(Clone, Copy)]
struct Pending {
    issued: Sample,
    /// Monotonic clock when the prediction was actually computed; delayed
    /// input cannot retroactively create a prediction before its target.
    issued_at_ns: u64,
    persistence: f64,
    trend: f64,
    two_point_mean: f64,
}

struct ActiveInvestigation {
    identity: UnderstandingIdentity,
    summary: InvestigationSummary,
    minimum: f64,
    maximum: f64,
    previous: Option<Sample>,
    last: Sample,
    /// True owner receipt time (not source-stated observation time).
    last_ingested_at_ns: u64,
    /// A class/id boundary invalidates prior-sample continuity without
    /// erasing the historical investigation or its negative observations.
    last_valid_for_episode: bool,
    pending: Option<Pending>,
    last_bucket: Option<u64>,
    last_counted_ns: Option<u64>,
    context_counts: BTreeMap<WorkloadClass, u16>,
    seen_contexts: BTreeSet<WorkloadClass>,
    seen_workload_ids: BTreeSet<u64>,
    trend_error_sum: f64,
    two_point_error_sum: f64,
    persistence_error_sum: f64,
    /// Prospective paired gains only; <=64, never serialized in checkpoints.
    trend_gains: Vec<f64>,
    two_point_gains: Vec<f64>,
}

/// Single bounded verification for an exploratory method chosen on *older*
/// data. It cannot use a context/World workload id seen during exploration.
struct TransferVerification {
    id: u64,
    identity: UnderstandingIdentity,
    source: SourceId,
    source_generation: u64,
    entity: EntityId,
    descriptor: DescriptorId,
    unit: Unit,
    method: ExploratoryMethod,
    minimum: f64,
    maximum: f64,
    exploration_ended_ns: u64,
    seen_contexts: BTreeSet<WorkloadClass>,
    seen_workload_ids: BTreeSet<u64>,
    selected_context: Option<WorkloadClass>,
    selected_workload_id: Option<u64>,
    started_ns: Option<u64>,
    last: Option<Sample>,
    last_ingested_at_ns: Option<u64>,
    pending: Option<Pending>,
    last_bucket: Option<u64>,
    last_counted_ns: Option<u64>,
    /// Frozen method's prospective holdout gains, never serialized.
    gains: Vec<f64>,
    method_error_sum: f64,
    trend_error_sum: f64,
    mean_error_sum: f64,
    trend_gains: Vec<f64>,
    mean_gains: Vec<f64>,
    persistence_error_sum: f64,
}

#[derive(Default)]
pub struct InvestigationBook {
    active: Option<ActiveInvestigation>,
    validation: Option<TransferVerification>,
    history: VecDeque<InvestigationSummary>,
    next_id: u64,
    /// First eight NEW studies of this runtime. Never rebase on the retained
    /// rolling history after a negative study is evicted; never restore this
    /// precommitment from an unrelated daemon epoch's historical checkpoint.
    portfolio_cohort: Vec<u64>,
}

impl InvestigationBook {
    /// Owner-observed technical context boundary. A pending future target
    /// cannot be scored after switching away and back to an earlier label.
    /// This is NOT an authenticated task boundary.
    pub(crate) fn censor_pending_on_context_boundary(&mut self, now_ns: u64) {
        if let Some(active) = self.active.as_mut() {
            if active.pending.take().is_some() {
                active.summary.censored_outcomes =
                    active.summary.censored_outcomes.saturating_add(1);
                active.summary.updated_ns = active.summary.updated_ns.max(now_ns);
            }
            active.previous = None;
            active.last_valid_for_episode = false;
        }
        if self
            .validation
            .as_ref()
            .is_some_and(|v| v.selected_context.is_some())
        {
            self.finish_transfer(TransferVerdict::Censored, now_ns);
        }
    }
    /// Live-only precommitment. An identity/source lifecycle change ends the
    /// cohort; historical reports remain descriptive, never re-evaluated as
    /// a prospectively reserved training/test window after re-registration.
    pub fn invalidate_portfolio(&mut self) {
        self.portfolio_cohort.clear();
    }

    /// A producer lifecycle affects the predeclared cohort only when that
    /// producer actually supplied one of its terminal reports. Unrelated
    /// display/process renewals are normal and must not erase host learning.
    pub fn invalidate_portfolio_for_source(&mut self, source: SourceId) {
        // The old Arc handle is no longer valid, even if a replacement
        // reuses the same numeric generation: old live receipts may remain
        // historical descriptors but cannot count as CURRENT support.
        for report in &mut self.history {
            if report.source == source {
                report.outcome_receipts.clear();
            }
        }
        if self.portfolio_cohort.iter().any(|id| {
            self.history
                .iter()
                .any(|report| report.id == *id && report.source == source)
        }) {
            self.invalidate_portfolio();
        }
    }

    pub fn invalidate_portfolio_for_entity(&mut self, source: SourceId, entity: EntityId) {
        for report in &mut self.history {
            if report.source == source && report.entity == entity {
                report.outcome_receipts.clear();
            }
        }
        if self.portfolio_cohort.iter().any(|id| {
            self.history.iter().any(|report| {
                report.id == *id && report.source == source && report.entity == entity
            })
        }) {
            self.invalidate_portfolio();
        }
    }

    fn remember_portfolio_id(&mut self, id: u64) {
        if self.portfolio_cohort.len() < 8 && id > 0 && !self.portfolio_cohort.contains(&id) {
            self.portfolio_cohort.push(id);
        }
    }

    /// Fail closed if the first-eight precommitted cohort is not yet complete
    /// or has been evicted from the bounded historical ring. Never silently
    /// replace failed early investigations with later successful studies.
    pub fn portfolio_reports(&self) -> Option<Vec<InvestigationSummary>> {
        if self.portfolio_cohort.len() != 8 {
            return None;
        }
        self.portfolio_cohort
            .iter()
            .map(|id| self.history.iter().find(|report| report.id == *id).cloned())
            .collect()
    }
    pub fn active(&self) -> bool {
        self.active.is_some()
    }

    pub fn active_series(&self) -> Option<(SourceId, u64, EntityId, DescriptorId)> {
        self.active
            .as_ref()
            .map(|a| {
                (
                    a.summary.source,
                    a.summary.source_generation,
                    a.summary.entity,
                    a.summary.descriptor,
                )
            })
            .or_else(|| {
                self.validation
                    .as_ref()
                    .map(|v| (v.source, v.source_generation, v.entity, v.descriptor))
            })
    }

    pub fn validation_pending(&self) -> bool {
        self.validation.is_some()
    }

    pub fn last_transfer_verdict(&self) -> Option<TransferVerdict> {
        self.history.back()?.transfer_status
    }

    pub fn expire(&mut self, now_ns: u64) {
        if self.active.as_ref().is_some_and(|a| {
            now_ns > a.summary.updated_ns.saturating_add(MAX_HORIZON_NS)
                || now_ns >= a.summary.started_ns.saturating_add(MAX_LIFETIME_NS)
        }) {
            self.cancel(now_ns);
        }
        if self.validation.as_ref().is_some_and(|v| {
            now_ns >= v.exploration_ended_ns.saturating_add(MAX_LIFETIME_NS)
                || v.started_ns
                    .is_some_and(|started| now_ns >= started.saturating_add(MAX_LIFETIME_NS))
        }) {
            self.cancel(now_ns);
        }
    }

    pub fn reports(&self) -> Vec<InvestigationSummary> {
        let mut summaries = self.history.iter().cloned().collect::<Vec<_>>();
        if let Some(active) = &self.active {
            summaries.push(active.summary.clone());
        }
        summaries
    }

    pub fn completed(&self) -> Vec<InvestigationSummary> {
        self.history
            .iter()
            .cloned()
            .map(|mut report| {
                // Prequential receipts are live privileged diagnostics, NOT
                // an archive of observations imported across daemon epochs.
                report.outcome_receipts.clear();
                // Checkpoints never serialize a running transfer trial; the
                // historical evidence is kept, but post-restart cannot
                // silently collect with an old permit/monotonic clock.
                if matches!(
                    report.transfer_status,
                    Some(TransferVerdict::AwaitingNewContext | TransferVerdict::Collecting)
                ) {
                    report.transfer_status = Some(TransferVerdict::Censored);
                }
                report
            })
            .collect()
    }

    pub fn restore_completed(&mut self, completed: Vec<InvestigationSummary>) {
        self.active = None; // monotonic time and source permits NEVER survive restart
        self.validation = None;
        self.portfolio_cohort.clear();
        self.history = completed
            .into_iter()
            .filter(InvestigationSummary::well_formed_historical)
            .take(MAX_INVESTIGATION_HISTORY)
            .collect();
        self.next_id = self.history.iter().map(|r| r.id).max().unwrap_or(0);
    }

    /// The owner already authenticated/validated the exact Direct fact and
    /// separately established poor prospective forecast performance. Only one
    /// bounded optional research series may run at once.
    pub fn propose(
        &mut self,
        fact: &MachineFact,
        identity: UnderstandingIdentity,
        workload: WorkloadClass,
        unit: Unit,
        limits: (f64, f64),
        now_ns: u64,
    ) -> bool {
        let Some(value) = super::types::prequential_direct_numeric_value(fact, unit) else {
            return false;
        };
        if self.active.is_some()
            || self.validation.is_some()
            || now_ns == 0
            || fact.source.0 == 0
            || fact.source_generation == 0
            || fact.entity.0 == 0
            || fact.sequence == 0
            || fact.quality != ObservationQuality::Direct
            || fact.observed_host_ns == 0
            || fact.observed_host_ns > now_ns
            || fact.expires_host_ns <= now_ns
            || !fact.identity.shares_live_scope(&identity)
            || fact.identity.world.workload_id != identity.world.workload_id
            || identity.world.kill_switch
            || identity.world.sleeping
            || !value.is_finite()
            || !limits.0.is_finite()
            || !limits.1.is_finite()
            || limits.0 >= limits.1
            || self.history.iter().any(|past| {
                past.source == fact.source
                    && past.source_generation == fact.source_generation
                    && past.entity == fact.entity
                    && past.descriptor == fact.descriptor
            })
        {
            return false;
        }
        let id = self.next_id.saturating_add(1).max(1);
        self.next_id = id;
        self.active = Some(ActiveInvestigation {
            identity,
            summary: InvestigationSummary {
                id,
                source: fact.source,
                source_generation: fact.source_generation,
                entity: fact.entity,
                descriptor: fact.descriptor,
                unit,
                started_ns: now_ns,
                updated_ns: now_ns,
                issue_context: workload,
                explored_contexts: Vec::new(),
                explored_workload_ids: Vec::new(),
                status: InvestigationVerdict::Collecting,
                observations: 1,
                independent_outcomes: 0,
                censored_outcomes: 0,
                contexts_evaluated: 0,
                different_context_outcomes: 0,
                trend_mae: None,
                two_point_mean_mae: None,
                persistence_mae: None,
                improvement_lower_95: None,
                improvement_upper_95: None,
                two_point_improvement_lower_95: None,
                two_point_improvement_upper_95: None,
                exploratory_method: None,
                transfer_status: None,
                transfer_context: None,
                transfer_workload_id: None,
                transfer_observations: 0,
                transfer_independent_outcomes: 0,
                transfer_censored_outcomes: 0,
                transfer_method_mae: None,
                transfer_persistence_mae: None,
                transfer_improvement_lower_95: None,
                transfer_improvement_upper_95: None,
                causal_verified: false,
                admitted: false,
                outcome_receipts: Vec::new(),
                transfer_trend_mae: None,
                transfer_mean_mae: None,
                transfer_trend_lower: None,
                transfer_mean_lower: None,
            },
            minimum: limits.0,
            maximum: limits.1,
            previous: None,
            last: Sample {
                sequence: fact.sequence,
                at_ns: fact.observed_host_ns,
                value,
                workload,
                workload_id: fact.identity.world.workload_id,
            },
            last_ingested_at_ns: now_ns,
            last_valid_for_episode: true,
            pending: None,
            last_bucket: None,
            last_counted_ns: None,
            context_counts: BTreeMap::new(),
            seen_contexts: BTreeSet::from([workload]),
            seen_workload_ids: BTreeSet::from([identity.world.workload_id]),
            trend_error_sum: 0.0,
            two_point_error_sum: 0.0,
            persistence_error_sum: 0.0,
            trend_gains: Vec::with_capacity(MAX_OBSERVATIONS as usize),
            two_point_gains: Vec::with_capacity(MAX_OBSERVATIONS as usize),
        });
        true
    }

    pub fn observe(
        &mut self,
        fact: &MachineFact,
        identity: UnderstandingIdentity,
        workload: WorkloadClass,
        unit: Unit,
        ingested_at_ns: u64,
    ) {
        if self.active.is_none() {
            self.observe_transfer(fact, identity, workload, unit, ingested_at_ns);
            return;
        }
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if (
            fact.source,
            fact.source_generation,
            fact.entity,
            fact.descriptor,
        ) != (
            active.summary.source,
            active.summary.source_generation,
            active.summary.entity,
            active.summary.descriptor,
        ) {
            return;
        }
        let now_ns = fact.observed_host_ns;
        let valid = fact.quality == ObservationQuality::Direct
            && super::types::prequential_direct_numeric_value(fact, unit).is_some()
            && ingested_at_ns >= now_ns
            && ingested_at_ns > active.last_ingested_at_ns
            && fact.expires_host_ns > ingested_at_ns
            && fact.identity.shares_live_scope(&identity)
            && fact.identity.world.workload_id == identity.world.workload_id
            && active.identity.shares_live_scope(&identity)
            && unit == active.summary.unit
            && fact.sequence > active.last.sequence
            && now_ns > active.last.at_ns
            && fact.expires_host_ns > now_ns;
        if !valid {
            // Never attribute a forged FUTURE source time as a real terminal
            // receipt or score a label earlier than its actual ingestion.
            let terminal_at_ns = ingested_at_ns.max(active.summary.updated_ns);
            self.terminate(InvestigationVerdict::Censored, terminal_at_ns);
            return;
        }
        if ingested_at_ns >= active.summary.started_ns.saturating_add(MAX_LIFETIME_NS) {
            // Enforce this in the public in-process API as well as the daemon
            // sweep: delayed samples cannot turn an expired study into Better.
            self.terminate(InvestigationVerdict::Inconclusive, now_ns);
            return;
        }
        let Some(actual) = super::types::prequential_direct_numeric_value(fact, unit) else {
            return;
        };
        let current = Sample {
            sequence: fact.sequence,
            at_ns: now_ns,
            value: actual,
            workload,
            workload_id: fact.identity.world.workload_id,
        };
        active.summary.observations = active.summary.observations.saturating_add(1);
        // Report completion is at actual ingest, which may be later than
        // the observed outcome used for the prequential scoring horizon.
        active.summary.updated_ns = active.summary.updated_ns.max(ingested_at_ns);
        active.last_ingested_at_ns = ingested_at_ns;
        active.seen_contexts.insert(workload);
        active.seen_workload_ids.insert(identity.world.workload_id);
        if let Some(pending) = active.pending.take() {
            let age = now_ns.saturating_sub(pending.issued_at_ns);
            let bucket = now_ns / BUCKET_NS;
            let eligible = pending.issued.sequence < fact.sequence
                && now_ns > pending.issued_at_ns
                && (MIN_HORIZON_NS..=MAX_HORIZON_NS).contains(&age)
                && pending.issued.workload == workload
                && pending.issued.workload_id == identity.world.workload_id
                && active.last_bucket != Some(bucket)
                && active
                    .last_counted_ns
                    .is_none_or(|previous| now_ns.saturating_sub(previous) >= BUCKET_NS);
            if eligible {
                let persistence_error = (actual - pending.persistence).abs();
                let trend_error = (actual - pending.trend).abs();
                let two_point_error = (actual - pending.two_point_mean).abs();
                let gain = persistence_error - trend_error;
                let two_point_gain = persistence_error - two_point_error;
                active.trend_error_sum += trend_error;
                active.two_point_error_sum += two_point_error;
                active.persistence_error_sum += persistence_error;
                active.trend_gains.push(gain);
                active.two_point_gains.push(two_point_gain);
                active.summary.independent_outcomes += 1;
                if active.summary.outcome_receipts.len() < usize::from(MAX_OBSERVATIONS) {
                    active
                        .summary
                        .outcome_receipts
                        .push(ResearchOutcomeReceipt {
                            transfer: false,
                            source: fact.source,
                            source_generation: fact.source_generation,
                            entity: fact.entity,
                            descriptor: fact.descriptor,
                            daemon_epoch: fact.identity.world.daemon_epoch,
                            workload_id: fact.identity.world.workload_id,
                            workload,
                            issued_sequence: pending.issued.sequence,
                            resolved_sequence: fact.sequence,
                            resolved_fact: fact.id,
                            issued_ns: pending.issued_at_ns,
                            resolved_ns: now_ns,
                            ingested_ns: ingested_at_ns,
                            baseline_abs_error: persistence_error,
                            trend_abs_error: trend_error,
                            mean_abs_error: two_point_error,
                        });
                }
                active.last_bucket = Some(bucket);
                active.last_counted_ns = Some(now_ns);
                *active.context_counts.entry(workload).or_default() += 1;
                active.summary.contexts_evaluated = active.context_counts.len() as u8;
                if workload != active.summary.issue_context {
                    active.summary.different_context_outcomes += 1;
                }
            } else {
                active.summary.censored_outcomes =
                    active.summary.censored_outcomes.saturating_add(1);
            }
        }
        // No cross-context trend leakage: the first observation in a newly
        // observed workload only seeds the next prospective sample.
        let previous = (active.last_valid_for_episode
            && active.last.workload == workload
            && active.last.workload_id == identity.world.workload_id)
            .then_some(active.last);
        active.previous = previous;
        active.last = current;
        active.last_valid_for_episode = true;
        active.pending = previous.and_then(|prev| {
            let trend = (actual + (actual - prev.value)).clamp(active.minimum, active.maximum);
            let two_point_mean = (actual + prev.value) / 2.0;
            (trend.is_finite() && two_point_mean.is_finite()).then_some(Pending {
                issued: current,
                issued_at_ns: ingested_at_ns,
                persistence: actual,
                trend,
                two_point_mean,
            })
        });
        if active.summary.independent_outcomes >= MIN_INDEPENDENT_OUTCOMES {
            self.finish_scored(now_ns);
        } else if active.summary.observations >= MAX_OBSERVATIONS
            || now_ns.saturating_sub(active.summary.started_ns) >= MAX_LIFETIME_NS
        {
            self.terminate(InvestigationVerdict::Inconclusive, now_ns);
        }
    }

    fn finish_scored(&mut self, now_ns: u64) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let n = f64::from(active.summary.independent_outcomes);
        // Paired observations are time-bucketed but autocorrelation may remain.
        // This bound is a conservative diagnostic screening rule, NOT proof
        // of independence/causality/valid holdout power for RSI promotion.
        let (trend_gain, lower, upper) = paired_bounds(&active.trend_gains);
        let (mean_gain, mean_lower, mean_upper) = paired_bounds(&active.two_point_gains);
        let persistence_mae = active.persistence_error_sum / n;
        active.summary.persistence_mae = Some(persistence_mae);
        active.summary.trend_mae = Some(active.trend_error_sum / n);
        active.summary.two_point_mean_mae = Some(active.two_point_error_sum / n);
        active.summary.improvement_lower_95 = Some(lower);
        active.summary.improvement_upper_95 = Some(upper);
        active.summary.two_point_improvement_lower_95 = Some(mean_lower);
        active.summary.two_point_improvement_upper_95 = Some(mean_upper);
        let trend_supported =
            persistence_mae > 1e-9 && trend_gain >= 0.10 * persistence_mae && lower > 0.0;
        let mean_supported =
            persistence_mae > 1e-9 && mean_gain >= 0.10 * persistence_mae && mean_lower > 0.0;
        active.summary.exploratory_method = match (trend_supported, mean_supported) {
            (true, true) => Some(if active.trend_error_sum <= active.two_point_error_sum {
                ExploratoryMethod::OneStepTrend
            } else {
                ExploratoryMethod::TwoPointMean
            }),
            (true, false) => Some(ExploratoryMethod::OneStepTrend),
            (false, true) => Some(ExploratoryMethod::TwoPointMean),
            (false, false) => None,
        };
        let verdict = if trend_supported || mean_supported {
            InvestigationVerdict::BetterThanPersistence
        } else if upper < 0.0 && mean_upper < 0.0 {
            InvestigationVerdict::WorseThanPersistence
        } else {
            InvestigationVerdict::Inconclusive
        };
        self.terminate(verdict, now_ns);
    }

    pub fn cancel(&mut self, now_ns: u64) {
        if self.active.is_some() {
            self.terminate(InvestigationVerdict::Censored, now_ns);
        } else if self.validation.is_some() {
            self.finish_transfer(TransferVerdict::Censored, now_ns);
        }
    }

    fn terminate(&mut self, verdict: InvestigationVerdict, now_ns: u64) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        active.summary.status = verdict;
        active.summary.explored_contexts = active.seen_contexts.iter().copied().collect();
        active.summary.explored_workload_ids = active.seen_workload_ids.iter().copied().collect();
        active.summary.updated_ns = active.summary.updated_ns.max(now_ns);
        self.remember_portfolio_id(active.summary.id);
        if verdict == InvestigationVerdict::BetterThanPersistence {
            if let Some(method) = active.summary.exploratory_method {
                active.summary.transfer_status = Some(TransferVerdict::AwaitingNewContext);
                self.validation = Some(TransferVerification {
                    id: active.summary.id,
                    identity: active.identity,
                    source: active.summary.source,
                    source_generation: active.summary.source_generation,
                    entity: active.summary.entity,
                    descriptor: active.summary.descriptor,
                    unit: active.summary.unit,
                    method,
                    minimum: active.minimum,
                    maximum: active.maximum,
                    exploration_ended_ns: now_ns,
                    seen_contexts: active.seen_contexts,
                    seen_workload_ids: active.seen_workload_ids,
                    selected_context: None,
                    selected_workload_id: None,
                    started_ns: None,
                    last: None,
                    last_ingested_at_ns: None,
                    pending: None,
                    last_bucket: None,
                    last_counted_ns: None,
                    gains: Vec::with_capacity(MAX_OBSERVATIONS as usize),
                    method_error_sum: 0.0,
                    trend_error_sum: 0.0,
                    mean_error_sum: 0.0,
                    trend_gains: Vec::with_capacity(MAX_OBSERVATIONS as usize),
                    mean_gains: Vec::with_capacity(MAX_OBSERVATIONS as usize),
                    persistence_error_sum: 0.0,
                });
            }
        }
        if self.history.len() == MAX_INVESTIGATION_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(active.summary);
    }

    fn finish_transfer(&mut self, verdict: TransferVerdict, now_ns: u64) {
        let Some(verification) = self.validation.take() else {
            return;
        };
        if let Some(report) = self
            .history
            .iter_mut()
            .find(|report| report.id == verification.id)
        {
            report.transfer_status = Some(verdict);
            report.updated_ns = report.updated_ns.max(now_ns);
        }
    }

    fn observe_transfer(
        &mut self,
        fact: &MachineFact,
        identity: UnderstandingIdentity,
        workload: WorkloadClass,
        unit: Unit,
        ingested_at_ns: u64,
    ) {
        let Some(validation) = self.validation.as_mut() else {
            return;
        };
        if (
            fact.source,
            fact.source_generation,
            fact.entity,
            fact.descriptor,
        ) != (
            validation.source,
            validation.source_generation,
            validation.entity,
            validation.descriptor,
        ) {
            return;
        }
        let now_ns = fact.observed_host_ns;
        let valid = fact.quality == ObservationQuality::Direct
            && super::types::prequential_direct_numeric_value(fact, unit).is_some()
            && fact.identity.shares_live_scope(&identity)
            && fact.identity.world.workload_id == identity.world.workload_id
            && validation.identity.shares_live_scope(&identity)
            && unit == validation.unit
            && now_ns > validation.exploration_ended_ns
            && ingested_at_ns >= now_ns
            && fact.expires_host_ns > ingested_at_ns
            && validation
                .last_ingested_at_ns
                .is_none_or(|previous| ingested_at_ns > previous)
            && fact.expires_host_ns > now_ns
            && !identity.world.sleeping
            && !identity.world.kill_switch;
        if !valid {
            let terminal_at_ns = ingested_at_ns.max(validation.exploration_ended_ns);
            self.finish_transfer(TransferVerdict::Censored, terminal_at_ns);
            return;
        }
        let Some(actual) = super::types::prequential_direct_numeric_value(fact, unit) else {
            return;
        };
        let current = Sample {
            sequence: fact.sequence,
            at_ns: now_ns,
            value: actual,
            workload,
            workload_id: fact.identity.world.workload_id,
        };
        if validation.selected_context.is_none() {
            if workload == WorkloadClass::Unknown
                || validation.seen_contexts.contains(&workload)
                || validation
                    .seen_workload_ids
                    .contains(&identity.world.workload_id)
            {
                // No heldout context is available: waiting is NOT support.
                return;
            }
            validation.selected_context = Some(workload);
            validation.selected_workload_id = Some(identity.world.workload_id);
            validation.started_ns = Some(now_ns);
            validation.last = Some(current);
            validation.last_ingested_at_ns = Some(ingested_at_ns);
            if let Some(report) = self.history.iter_mut().find(|r| r.id == validation.id) {
                report.transfer_status = Some(TransferVerdict::Collecting);
                report.transfer_context = Some(workload);
                report.transfer_workload_id = Some(identity.world.workload_id);
                report.transfer_observations = 1;
                report.updated_ns = report.updated_ns.max(ingested_at_ns);
            }
            return;
        }
        if validation.selected_context != Some(workload)
            || validation.selected_workload_id != Some(identity.world.workload_id)
        {
            self.finish_transfer(TransferVerdict::Censored, now_ns);
            return;
        }
        let Some(last) = validation.last else {
            self.finish_transfer(TransferVerdict::Censored, now_ns);
            return;
        };
        if fact.sequence <= last.sequence || now_ns <= last.at_ns {
            self.finish_transfer(TransferVerdict::Censored, now_ns);
            return;
        }
        let Some(started) = validation.started_ns else {
            self.finish_transfer(TransferVerdict::Censored, now_ns);
            return;
        };
        if now_ns >= started.saturating_add(MAX_LIFETIME_NS) {
            self.finish_transfer(TransferVerdict::Inconclusive, ingested_at_ns);
            return;
        }
        if ingested_at_ns >= started.saturating_add(MAX_LIFETIME_NS) {
            self.finish_transfer(TransferVerdict::Inconclusive, now_ns);
            return;
        }
        let Some(report) = self.history.iter_mut().find(|r| r.id == validation.id) else {
            self.finish_transfer(TransferVerdict::Censored, now_ns);
            return;
        };
        report.transfer_observations = report.transfer_observations.saturating_add(1);
        report.updated_ns = report.updated_ns.max(ingested_at_ns);
        if let Some(pending) = validation.pending.take() {
            let elapsed = now_ns.saturating_sub(pending.issued_at_ns);
            let bucket = now_ns / BUCKET_NS;
            let valid_target = pending.issued.sequence < fact.sequence
                && now_ns > pending.issued_at_ns
                && (MIN_HORIZON_NS..=MAX_HORIZON_NS).contains(&elapsed)
                && pending.issued.workload == workload
                && pending.issued.workload_id == identity.world.workload_id
                && validation.last_bucket != Some(bucket)
                && validation
                    .last_counted_ns
                    .is_none_or(|previous| now_ns.saturating_sub(previous) >= BUCKET_NS);
            if valid_target {
                let baseline_error = (actual - pending.persistence).abs();
                let trend_error = (actual - pending.trend).abs();
                let mean_error = (actual - pending.two_point_mean).abs();
                let candidate_prediction = match validation.method {
                    ExploratoryMethod::OneStepTrend => pending.trend,
                    ExploratoryMethod::TwoPointMean => pending.two_point_mean,
                };
                let method_error = (actual - candidate_prediction).abs();
                let gain = baseline_error - method_error;
                validation.method_error_sum += method_error;
                validation.trend_error_sum += trend_error;
                validation.mean_error_sum += mean_error;
                validation.trend_gains.push(baseline_error - trend_error);
                validation.mean_gains.push(baseline_error - mean_error);
                validation.persistence_error_sum += baseline_error;
                validation.gains.push(gain);
                if report.outcome_receipts.len() < 2 * usize::from(MAX_OBSERVATIONS) {
                    report.outcome_receipts.push(ResearchOutcomeReceipt {
                        transfer: true,
                        source: fact.source,
                        source_generation: fact.source_generation,
                        entity: fact.entity,
                        descriptor: fact.descriptor,
                        daemon_epoch: fact.identity.world.daemon_epoch,
                        workload_id: fact.identity.world.workload_id,
                        workload,
                        issued_sequence: pending.issued.sequence,
                        resolved_sequence: fact.sequence,
                        resolved_fact: fact.id,
                        issued_ns: pending.issued_at_ns,
                        resolved_ns: now_ns,
                        ingested_ns: ingested_at_ns,
                        baseline_abs_error: baseline_error,
                        trend_abs_error: trend_error,
                        mean_abs_error: mean_error,
                    });
                }
                validation.last_bucket = Some(bucket);
                validation.last_counted_ns = Some(now_ns);
                report.transfer_independent_outcomes =
                    report.transfer_independent_outcomes.saturating_add(1);
            } else {
                report.transfer_censored_outcomes =
                    report.transfer_censored_outcomes.saturating_add(1);
            }
        }
        validation.last = Some(current);
        validation.last_ingested_at_ns = Some(ingested_at_ns);
        let trend = (actual + (actual - last.value)).clamp(validation.minimum, validation.maximum);
        let two_point_mean = (actual + last.value) / 2.0;
        validation.pending = (trend.is_finite() && two_point_mean.is_finite()).then_some(Pending {
            issued: current,
            issued_at_ns: ingested_at_ns,
            persistence: actual,
            trend,
            two_point_mean,
        });
        if report.transfer_independent_outcomes >= MIN_INDEPENDENT_OUTCOMES {
            self.finish_scored_transfer(now_ns);
        } else if report.transfer_observations >= MAX_OBSERVATIONS {
            self.finish_transfer(TransferVerdict::Inconclusive, now_ns);
        }
    }

    fn finish_scored_transfer(&mut self, now_ns: u64) {
        let Some(v) = self.validation.as_ref() else {
            return;
        };
        let Some(report) = self.history.iter_mut().find(|r| r.id == v.id) else {
            self.finish_transfer(TransferVerdict::Censored, now_ns);
            return;
        };
        let n = f64::from(report.transfer_independent_outcomes);
        let (mean_gain, low, high) = paired_bounds(&v.gains);
        let baseline_mae = v.persistence_error_sum / n;
        report.transfer_persistence_mae = Some(baseline_mae);
        report.transfer_method_mae = Some(v.method_error_sum / n);
        report.transfer_trend_mae = Some(v.trend_error_sum / n);
        report.transfer_mean_mae = Some(v.mean_error_sum / n);
        report.transfer_trend_lower = Some(paired_bounds(&v.trend_gains).1);
        report.transfer_mean_lower = Some(paired_bounds(&v.mean_gains).1);
        report.transfer_improvement_lower_95 = Some(low);
        report.transfer_improvement_upper_95 = Some(high);
        let verdict = if baseline_mae > 1e-9 && mean_gain >= 0.10 * baseline_mae && low > 0.0 {
            TransferVerdict::Supported
        } else if high < 0.0 {
            TransferVerdict::Rejected
        } else {
            TransferVerdict::Inconclusive
        };
        self.finish_transfer(verdict, now_ns);
    }
}

fn paired_bounds(gains: &[f64]) -> (f64, f64, f64) {
    let n = gains.len() as f64;
    let sum: f64 = gains.iter().sum();
    let sq_sum: f64 = gains.iter().map(|gain| gain * gain).sum();
    let mean = sum / n;
    let variance = ((sq_sum - n * mean * mean) / (n - 1.0).max(1.0)).max(0.0);
    // At most half the separated observations are provisionally treated as
    // effective samples. Student-t(11) is more cautious than z(1.96) for the
    // 12-bucket gate, but even this is a SCREENING interval, not a formal
    // 95% coverage guarantee under unknown serial dependence. Neither RSI
    // nor Core action utility can consume this as causal validation.
    let effective_n = (n / 2.0).max(1.0);
    let existing_margin = 2.201 * (variance / effective_n).sqrt();
    // Adjacent outcomes are separated by 5s but can still track the same
    // slowly changing host regime. Compare a second, nonoverlapping 3-outcome
    // block diagnostic. This is a *veto* only: it cannot shrink the original
    // screening interval and it is not a calibrated confidence interval.
    // At the 12-outcome gate, four blocks use the conservative t(3) factor.
    let block_means: Vec<f64> = gains
        .chunks(3)
        .map(|block| block.iter().sum::<f64>() / block.len() as f64)
        .collect();
    let blocks = block_means.len() as f64;
    let block_average = block_means.iter().sum::<f64>() / blocks;
    let block_variance = block_means
        .iter()
        .map(|value| (value - block_average).powi(2))
        .sum::<f64>()
        / (blocks - 1.0).max(1.0);
    let block_margin = 3.182 * (block_variance / blocks).sqrt();
    let margin = existing_margin.max(block_margin);
    (mean, mean - margin, mean + margin)
}

#[cfg(test)]
mod serial_screening_tests {
    use super::{paired_bounds, InvestigationBook};

    #[test]
    fn r58a_r58b_direct_rss_future_expired_and_regressed_ingestion_fail_closed() {
        use super::super::types::{
            process_instance_id, EntityKind, FactId, FactValue, MachineFact, ObservationQuality,
            Unit, WorkloadClass, DESC_PROCESS_MEMORY,
        };
        use crate::engine::world_state::WorldIdentity;
        let identity = super::UnderstandingIdentity::new(WorldIdentity {
            daemon_epoch: 73,
            revision: 2,
            workload_id: 99,
            capability_revision: 1,
            session_revision: 1,
            ..WorldIdentity::default()
        });
        let fact = |seq: u64, observed: u64| MachineFact {
            id: FactId(seq),
            identity,
            entity: process_instance_id(73, 33, 18).unwrap(),
            entity_kind: EntityKind::ProcessInstance,
            descriptor: DESC_PROCESS_MEMORY,
            source: super::SourceId(1),
            source_generation: 1,
            sequence: seq,
            observed_host_ns: observed,
            expires_host_ns: observed + 5_000_000_000,
            value: Some(FactValue::Count {
                value: (120 + seq) * 1024 * 1024,
            }),
            quality: ObservationQuality::Direct,
            confidence: 1.0,
            evidence: None,
        };
        let a = fact(1, 105_000_000_000);
        let b = fact(2, 110_000_000_000);
        for (ingest_b, scenario) in [
            (105_000_000_000, "future observed value"),
            (115_000_000_000, "fact expired before original ingress"),
        ] {
            let mut book = InvestigationBook::default();
            assert!(book.propose(
                &a,
                identity,
                WorkloadClass::Compiling,
                Unit::Bytes,
                (0.0, u64::MAX as f64),
                a.observed_host_ns
            ));
            book.observe(
                &b,
                identity,
                WorkloadClass::Compiling,
                Unit::Bytes,
                ingest_b,
            );
            let report = book.reports().pop().unwrap();
            assert_eq!(
                report.status,
                super::InvestigationVerdict::Censored,
                "{scenario}"
            );
            assert_eq!(report.independent_outcomes, 0);
            assert!(report.outcome_receipts.is_empty());
            assert!(
                report.updated_ns <= ingest_b,
                "a forged future source time cannot become a real terminal ingest stamp"
            );
        }
        let mut regressed = InvestigationBook::default();
        assert!(regressed.propose(
            &a,
            identity,
            WorkloadClass::Compiling,
            Unit::Bytes,
            (0.0, u64::MAX as f64),
            a.observed_host_ns
        ));
        regressed.observe(
            &b,
            identity,
            WorkloadClass::Compiling,
            Unit::Bytes,
            114_000_000_000,
        );
        assert!(regressed.active());
        let c = fact(3, 111_000_000_000);
        regressed.observe(
            &c,
            identity,
            WorkloadClass::Compiling,
            Unit::Bytes,
            112_000_000_000,
        );
        let terminal = regressed.reports().pop().unwrap();
        assert_eq!(terminal.status, super::InvestigationVerdict::Censored);
        assert_eq!(terminal.independent_outcomes, 0);
        assert!(terminal.outcome_receipts.is_empty());
        assert!(!terminal.causal_verified && !terminal.admitted);
    }

    #[test]
    fn r58_process_rss_count_runs_preissued_two_method_trial_and_retains_censored_negative() {
        use super::super::types::{
            process_instance_id, EntityKind, FactId, FactValue, MachineFact, ObservationQuality,
            Unit, WorkloadClass, DESC_PROCESS_MEMORY,
        };
        use crate::engine::world_state::WorldIdentity;
        let identity = super::UnderstandingIdentity::new(WorldIdentity {
            daemon_epoch: 71,
            revision: 2,
            workload_id: 99,
            capability_revision: 1,
            session_revision: 1,
            ..WorldIdentity::default()
        });
        let process = process_instance_id(71, 33, 18).unwrap();
        let fact = |seq: u64, bytes: u64| {
            let at = 100_000_000_000 + seq * 5_000_000_000;
            MachineFact {
                id: FactId(seq),
                identity,
                entity: process,
                entity_kind: EntityKind::ProcessInstance,
                descriptor: DESC_PROCESS_MEMORY,
                source: super::SourceId(1),
                source_generation: 1,
                sequence: seq,
                observed_host_ns: at,
                expires_host_ns: at + 5_000_000_000,
                value: Some(FactValue::Count { value: bytes }),
                quality: ObservationQuality::Direct,
                confidence: 1.0,
                evidence: None,
            }
        };
        let a = fact(1, 128 * 1024 * 1024);
        let mut book = InvestigationBook::default();
        assert!(book.propose(
            &a,
            identity,
            WorkloadClass::Compiling,
            Unit::Bytes,
            (0.0, u64::MAX as f64),
            a.observed_host_ns
        ));
        let b = fact(2, 144 * 1024 * 1024);
        book.observe(
            &b,
            identity,
            WorkloadClass::Compiling,
            Unit::Bytes,
            b.observed_host_ns,
        );
        assert_eq!(
            book.reports()[0].independent_outcomes,
            0,
            "a forecast issued at this observation cannot score the same label"
        );
        let c = fact(3, 160 * 1024 * 1024);
        book.observe(
            &c,
            identity,
            WorkloadClass::Compiling,
            Unit::Bytes,
            c.observed_host_ns,
        );
        let active = &book.reports()[0];
        assert_eq!(active.independent_outcomes, 1);
        assert_eq!(active.outcome_receipts.len(), 1);
        assert_eq!(active.outcome_receipts[0].issued_sequence, 2);
        assert_eq!(active.outcome_receipts[0].resolved_sequence, 3);
        assert_eq!(
            active.outcome_receipts[0].baseline_abs_error,
            16.0 * 1024.0 * 1024.0
        );
        assert!(!active.causal_verified && !active.admitted);

        let unsupported = fact(4, (1_u64 << 53) + 1);
        book.observe(
            &unsupported,
            identity,
            WorkloadClass::Compiling,
            Unit::Bytes,
            unsupported.observed_host_ns,
        );
        assert!(!book.active());
        let terminal = book.reports().pop().unwrap();
        assert_eq!(terminal.status, super::InvestigationVerdict::Censored);
        assert_eq!(terminal.independent_outcomes, 1);
        assert_eq!(terminal.outcome_receipts.len(), 1);
        assert!(!terminal.causal_verified && !terminal.admitted);
    }

    #[test]
    fn r31e_other_source_renewal_or_revoke_keeps_cohort_but_same_source_replacement_clears() {
        use super::super::types::{
            EntityKind, FactId, FactValue, MachineFact, ObservationQuality, Unit, WorkloadClass,
        };
        use crate::engine::world_state::WorldIdentity;
        let identity = super::UnderstandingIdentity::new(WorldIdentity {
            daemon_epoch: 71,
            revision: 2,
            workload_id: 10,
            capability_revision: 1,
            thermal_revision: 1,
            process_revision: 1,
            session_revision: 1,
            kill_switch: false,
            sleeping: false,
        });
        let host_source = super::SourceId(6);
        let fact = MachineFact {
            id: FactId(1),
            identity,
            entity: super::EntityId(100),
            entity_kind: EntityKind::Host,
            descriptor: super::DescriptorId(10),
            source: host_source,
            source_generation: 1,
            sequence: 1,
            observed_host_ns: 100_000_000_000,
            expires_host_ns: 110_000_000_000,
            value: Some(FactValue::Scalar { value: 0.4 }),
            quality: ObservationQuality::Direct,
            confidence: 1.0,
            evidence: None,
        };
        let mut book = InvestigationBook::default();
        assert!(book.propose(
            &fact,
            identity,
            WorkloadClass::Compiling,
            Unit::Fraction,
            (0.0, 1.0),
            fact.observed_host_ns
        ));
        book.cancel(fact.observed_host_ns + 1);
        assert_eq!(book.portfolio_cohort, vec![1]);
        assert_eq!(book.history[0].source, host_source);
        // DISPLAY_SOURCE is routinely re-registered on a topology change.
        // Its new opaque Arc and revoke cannot invalidate HOST_SOURCE data.
        for _ in 0..2 {
            book.invalidate_portfolio_for_source(super::SourceId(4));
            assert_eq!(book.portfolio_cohort, vec![1]);
        }
        book.invalidate_portfolio_for_entity(super::SourceId(1), super::EntityId(100));
        assert_eq!(book.portfolio_cohort, vec![1]);
        book.invalidate_portfolio_for_source(host_source);
        assert!(
            book.portfolio_cohort.is_empty(),
            "same numeric generation but new producer Arc cannot inherit trial evidence"
        );
    }

    #[test]
    fn r31b_first_eight_are_not_reselected_after_history_eviction_or_restart() {
        let mut book = InvestigationBook::default();
        for id in 1..=17 {
            book.remember_portfolio_id(id);
        }
        assert_eq!(book.portfolio_cohort, (1..=8).collect::<Vec<_>>());
        // Simulate the ring losing first study: no fallback to 2..9.
        assert!(book.portfolio_reports().is_none());
        book.invalidate_portfolio();
        assert!(book.portfolio_cohort.is_empty());
        for id in 18..=25 {
            book.remember_portfolio_id(id);
        }
        assert_eq!(book.portfolio_cohort, (18..=25).collect::<Vec<_>>());
        book.restore_completed(Vec::new());
        assert!(book.portfolio_cohort.is_empty());
        assert!(book.portfolio_reports().is_none());
    }

    #[test]
    fn r31d_unrelated_process_exit_does_not_erase_host_research_cohort() {
        let mut book = InvestigationBook::default();
        book.remember_portfolio_id(1);
        book.invalidate_portfolio_for_entity(super::SourceId(1), super::EntityId(400));
        assert_eq!(book.portfolio_cohort, vec![1]);
        // A future real registered cohort report is matched by both source
        // and entity. No fabricated independent task identity is involved.
    }

    #[test]
    fn r18_clustered_serial_outcomes_widen_positive_screening_interval() {
        let gains = [
            1.0, 1.0, 1.0, 1.0, 1.0, 1.0, -0.1, -0.1, -0.1, -0.1, -0.1, -0.1,
        ];
        let (mean, lower, upper) = paired_bounds(&gains);
        let n = gains.len() as f64;
        let variance = gains.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
        let previous_margin = 2.201 * (variance / (n / 2.0)).sqrt();
        assert!(mean > 0.0);
        assert!(mean - lower > previous_margin);
        assert!(lower <= 0.0, "serial clusters must veto a premature winner");
        assert!(upper > mean);
    }

    #[test]
    fn r18_alternating_outcomes_cannot_narrow_original_screening() {
        let gains = [
            1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0,
        ];
        let (mean, lower, upper) = paired_bounds(&gains);
        let n = gains.len() as f64;
        let variance = gains.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
        let previous_margin = 2.201 * (variance / (n / 2.0)).sqrt();
        assert!(mean - lower >= previous_margin - 1e-12);
        assert!(upper - mean >= previous_margin - 1e-12);
    }
}

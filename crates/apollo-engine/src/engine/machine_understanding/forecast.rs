use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::declarative::{ExpansionManifest, NumericSample};
use super::runtime::ProducerPermit;
use super::types::{
    prequential_direct_numeric_value, DescriptorId, EntityId, EpisodeSummary, KnowledgeClass,
    MachineFact, ObservationQuality, ScenarioEstimate, ScenarioSupport, SourceId,
    UnderstandingIdentity, UnderstandingScenario, Unit, WorkloadClass, DESC_PROCESS_MEMORY,
    MAX_CANDIDATES,
};
use crate::engine::cognitive_generation::UnderstandingAdmissionReceipt;

pub const MIN_TRAIN_SAMPLES: u64 = 32;
pub const MIN_HOLDOUT_SAMPLES: u64 = 500;
/// Consecutive adjacent activity episodes can be autocorrelated. Require an
/// elapsed independent evidence block as well as a distinct episode ID.
pub const INDEPENDENT_EPISODE_GAP_NS: u64 = 30_000_000_000;
pub const MAX_SERIES: usize = 16;
/// Pressure and Mach CPU are independent native Source6 facts. Their later
/// arrival must not be starved by a fair census of 16 different process
/// instances holding valid prospective RSS windows. Keep the SAME total
/// compute/model cap: only 14 non-core slots may be occupied at once.
const CORE_SOURCE6_RESERVED_SLOTS: usize = 2;
const MAX_NON_CORE_SERIES: usize = MAX_SERIES - CORE_SOURCE6_RESERVED_SLOTS;
pub const FORECAST_TOLERANCE_NS: u64 = 400_000_000;

fn is_core_native_host_series(source: SourceId, entity: EntityId, metric: DescriptorId) -> bool {
    source == SourceId(6)
        && entity == EntityId(1)
        && matches!(
            metric,
            super::types::DESC_PRESSURE | super::types::DESC_HOST_CPU_BUSY
        )
}

/// Select a target from a cadence already witnessed *before issuance*. A
/// freshly received 500ms Source6 sample may have spent 450ms in the owner
/// pipeline, leaving its next physical poll inside the tolerance of now.
/// Skip that poll instead of scoring it; the first later cadence boundary
/// remains prospective. The original Source6 expiry is immutable.
fn next_source6_target_within_ttl(
    physical_ns: u64,
    issued_ns: u64,
    interval_ns: u64,
    tolerance_ns: u64,
    expires_ns: u64,
) -> Option<u64> {
    if physical_ns == 0 || issued_ns < physical_ns || interval_ns == 0 {
        return None;
    }
    let minimum = issued_ns.checked_add(tolerance_ns)?;
    // A previously expected poll that was already in the *past* at issue
    // cannot be skipped: its absence leaves the producer's cadence unknown.
    // Only a still-future poll too close to issue can be bypassed.
    if physical_ns.checked_add(interval_ns)? <= issued_ns {
        return None;
    }
    let mut target = physical_ns;
    // Bounded by at most eight already-witnessed intervals and the unchanged
    // physical TTL; no indefinite forward prediction or new sensor reading.
    for _ in 0..8 {
        target = target.checked_add(interval_ns)?;
        if target.checked_add(tolerance_ns)? >= expires_ns {
            return None;
        }
        if target > minimum {
            return Some(target);
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForecastStatus {
    Pending,
    Resolved,
    Expired,
    Censored,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Forecast {
    pub id: u64,
    pub issued_identity: UnderstandingIdentity,
    pub entity: EntityId,
    pub descriptor: DescriptorId,
    pub unit: Unit,
    pub source: SourceId,
    pub source_generation: u64,
    /// Class observed by the authorized owner when this forecast was issued.
    #[serde(default)]
    pub issued_context: Option<WorkloadClass>,
    pub issued_ns: u64,
    pub target_at_ns: u64,
    pub horizon_ns: u64,
    pub tolerance_ns: u64,
    pub expires_ns: u64,
    pub issued_sequence: u64,
    pub estimate: f64,
    pub baseline_estimate: f64,
    /// Prequential mean of this workload from earlier *training* episodes.
    /// None when the contextual baseline lacks independent support.
    #[serde(default)]
    pub context_baseline_estimate: Option<f64>,
    pub interval_low: f64,
    pub interval_high: f64,
    pub status: ForecastStatus,
    /// Prediction has observational provenance only, never actuation authority.
    pub evidence: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ForecastScore {
    pub entity: EntityId,
    pub descriptor: DescriptorId,
    pub resolved: u64,
    pub independent_holdout: u64,
    pub interval_coverage: Option<f64>,
    pub model_mae: Option<f64>,
    pub baseline_mae: Option<f64>,
    /// Contextual mean on the same outcomes as the persistence baseline;
    /// missing context uses persistence so comparisons are paired.
    #[serde(default)]
    pub context_baseline_mae: Option<f64>,
    /// Best simple baseline over paired prospective outcomes, NOT an oracle
    /// that can pick a different model after each outcome.
    #[serde(default)]
    pub best_simple_baseline_mae: Option<f64>,
    /// Paired pre-registered holdout/canary outcomes only. Training outcomes
    /// must never qualify a candidate for the generation owner's gate.
    #[serde(default)]
    pub holdout_model_mae: Option<f64>,
    #[serde(default)]
    pub holdout_best_baseline_mae: Option<f64>,
    #[serde(default)]
    pub holdout_interval_coverage: Option<f64>,
    #[serde(default)]
    pub canary_model_mae: Option<f64>,
    #[serde(default)]
    pub canary_best_baseline_mae: Option<f64>,
    #[serde(default)]
    pub canary_interval_coverage: Option<f64>,
    pub effective_strata: u8,
    pub promoted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExpansionKind {
    DerivedFeature,
    TemporalView,
    RelationHypothesis,
    Predictor,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExpansionStage {
    Proposed,
    Replay,
    Shadow,
    Canary,
    Active,
    Rejected,
    Retired,
    Quarantined,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpansionCandidate {
    pub id: u64,
    #[serde(default)]
    pub entity: Option<EntityId>,
    pub descriptor: DescriptorId,
    pub kind: ExpansionKind,
    pub manifest: ExpansionManifest,
    pub stage: ExpansionStage,
    pub parent_generation: u64,
    pub source_generation: u64,
    pub holdout_outcomes: u64,
    pub canary_outcomes: u64,
    pub mean_improvement: Option<f64>,
    pub confidence_lower: Option<f64>,
    pub last_updated_ns: u64,
    /// Ready for the owner's explicit admission; this is never an RSI receipt.
    #[serde(default)]
    pub ready_for_authority: bool,
    #[serde(default)]
    pub evaluations: u64,
    #[serde(default)]
    pub execution_failures: u64,
    #[serde(default)]
    pub last_evaluation_us: u64,
    #[serde(default)]
    pub cost_overrun_streak: u8,
    /// Separate from `parent_generation`, which is the observational epoch,
    /// not RSI's committed CognitiveGeneration ID.
    #[serde(default)]
    pub admitted_rsi_generation: Option<u64>,
    #[serde(default)]
    pub active_contexts: Vec<WorkloadClass>,
}

/// Produced by the authenticated live writer; an IPC-provided candidate or
/// checkpoint can never be submitted directly to the generation owner.
#[derive(Debug, Clone)]
pub struct ObservationAdmissionProposal {
    pub(crate) identity: UnderstandingIdentity,
    pub(crate) entity: EntityId,
    pub(crate) source: SourceId,
    pub(crate) source_generation: u64,
    pub(crate) unit: Unit,
    pub(crate) last_observed_ns: u64,
    pub(crate) candidate: ExpansionCandidate,
    pub(crate) score: ForecastScore,
    pub(crate) observed_contexts: Vec<WorkloadClass>,
    /// Only the live MachineUnderstandingRuntime attaches this in-process
    /// producer capability. Serialized history and IPC can never create one.
    pub(crate) witness: Option<ProducerPermit>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ContextMean {
    n: u64,
    mean: f64,
    last_episode: Option<u64>,
    #[serde(default)]
    last_sample_ns: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct PairedContextQuality {
    independent_episodes: u64,
    model_sum: f64,
    persistence_sum: f64,
    contextual_sum: f64,
    interval_hits: u64,
}

impl PairedContextQuality {
    fn observe(&mut self, model: f64, persistence: f64, contextual: f64, hit: bool) {
        self.independent_episodes = self.independent_episodes.saturating_add(1);
        self.model_sum += model;
        self.persistence_sum += persistence;
        self.contextual_sum += contextual;
        self.interval_hits = self.interval_hits.saturating_add(u64::from(hit));
    }

    fn has_independent_support(&self) -> bool {
        self.independent_episodes >= 20
            && self.persistence_sum.min(self.contextual_sum) > 0.0
            && self.model_sum <= self.persistence_sum.min(self.contextual_sum) * 0.90
            && self.interval_hits as f64 / self.independent_episodes as f64 >= 0.80
    }
}

fn admitted_contexts(
    holdout: &BTreeMap<WorkloadClass, PairedContextQuality>,
    canary: &BTreeMap<WorkloadClass, PairedContextQuality>,
) -> Vec<WorkloadClass> {
    holdout
        .iter()
        .filter_map(|(&workload, quality)| {
            (quality.has_independent_support()
                && canary
                    .get(&workload)
                    .is_some_and(PairedContextQuality::has_independent_support))
            .then_some(workload)
        })
        .collect()
}

/// A fixed-cost, strictly prospective comparison: previous sample is the
/// NoModel persistence baseline; the EMA was computed only from older samples.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OnlineSeries {
    entity: EntityId,
    descriptor: DescriptorId,
    source: SourceId,
    source_generation: u64,
    last_observed_ns: u64,
    #[serde(default)]
    last_source_sequence: u64,
    #[serde(default)]
    last_ingested_at_ns: Option<u64>,
    unit: Unit,
    last: f64,
    ema: f64,
    previous_delta: f64,
    abs_residual_ema: f64,
    observations: u64,
    resolved: u64,
    holdout: u64,
    canary: u64,
    improvement_sum: f64,
    improvement_sq_sum: f64,
    canary_improvement_sum: f64,
    #[serde(default)]
    holdout_model_sum: f64,
    #[serde(default)]
    holdout_persistence_sum: f64,
    #[serde(default)]
    holdout_context_sum: f64,
    #[serde(default)]
    holdout_interval_hits: u64,
    #[serde(default)]
    canary_model_sum: f64,
    #[serde(default)]
    canary_persistence_sum: f64,
    #[serde(default)]
    canary_context_sum: f64,
    #[serde(default)]
    canary_interval_hits: u64,
    model_abs_error_sum: f64,
    baseline_abs_error_sum: f64,
    #[serde(default)]
    context_baseline_abs_error_sum: f64,
    #[serde(default)]
    context_means: BTreeMap<WorkloadClass, ContextMean>,
    #[serde(default)]
    holdout_by_context: BTreeMap<WorkloadClass, PairedContextQuality>,
    #[serde(default)]
    canary_by_context: BTreeMap<WorkloadClass, PairedContextQuality>,
    interval_hits: u64,
    last_anomaly: Option<bool>,
    first_holdout_ns: Option<u64>,
    last_holdout_episode: Option<u64>,
    #[serde(default)]
    last_holdout_ns: Option<u64>,
    contexts: BTreeSet<WorkloadClass>,
    canary_last_episode: Option<u64>,
    #[serde(default)]
    canary_last_ns: Option<u64>,
    canary_sum_sq: f64,
    #[serde(default)]
    active_bad_streak: u8,
    #[serde(default)]
    last_active_episode: Option<u64>,
    pending: Option<Forecast>,
    needs_bootstrap: bool,
    /// Old trusted producer Arc was retired, even if new owner reuses source
    /// generation. Historical negatives remain descriptive, never current.
    #[serde(default)]
    retired_producer: bool,
    /// Direct per-process RSS receipt cadence from nonreserved training only.
    /// This is a sampling clock, NEVER a task/host or intervention identity.
    #[serde(default)]
    rss_cadence_last_ingest_ns: Option<u64>,
    #[serde(default)]
    rss_cadence_workload_id: Option<u64>,
    #[serde(default)]
    rss_cadence_interval_ns: Option<u64>,
    #[serde(default)]
    rss_cadence_confirmations: u8,
    /// Original acquisition cadence for genuine Source6 Direct hosts.
    /// Prospective next horizon is chosen before outcomes, trained only from
    /// nonreserved real producer samples in the same workload/thermal scope.
    #[serde(default)]
    source6_last_train_observed_ns: Option<u64>,
    #[serde(default)]
    source6_last_train_scope: Option<(u64, u64)>,
    #[serde(default)]
    source6_training_interval_ns: Option<u64>,
    censored: u64,
    candidate: Option<ExpansionCandidate>,
    /// Exact owner-issued technical workload scope; never a TaskId or host ID.
    #[serde(default)]
    admitted_workload_id: Option<u64>,
}

impl OnlineSeries {
    /// Protect a *previously issued* prequential window from capacity churn.
    /// A new fact from ANOTHER metric/entity cannot decide whether this
    /// series' own physical result is still eligible. In particular an owner
    /// can receive that result after target+tolerance, while its original
    /// acquisition was inside the frozen window and the 5s source TTL.
    fn has_live_preissued_window(
        &self,
        fact: &MachineFact,
        episode: Option<EpisodeSummary>,
        now_ns: u64,
    ) -> bool {
        !self.retired_producer
            && !self.needs_bootstrap
            && self.pending.as_ref().is_some_and(|prediction| {
                prediction.status == ForecastStatus::Pending
                    && prediction.horizon_ns > prediction.tolerance_ns
                    && prediction.issued_ns <= now_ns
                    && now_ns < prediction.expires_ns
                    && prediction.source == self.source
                    && prediction.source_generation == self.source_generation
                    && prediction.entity == self.entity
                    && prediction.descriptor == self.descriptor
                    // An incompatible physical/world authority boundary
                    // really does retire the old prediction. Only an
                    // unrelated ENTITY from the SAME live scope is unable
                    // to certify that the old physical target was missed.
                    && prediction.issued_identity.shares_live_scope(&fact.identity)
                    && prediction.issued_identity.world.workload_id
                        == fact.identity.world.workload_id
                    && prediction.issued_identity.world.thermal_revision
                        == fact.identity.world.thermal_revision
                    && prediction.issued_context == episode.map(|current| current.workload)
                    && (prediction.source != fact.source
                        || prediction.source_generation == fact.source_generation)
            })
    }

    fn reset_rss_cadence(&mut self) {
        self.rss_cadence_last_ingest_ns = None;
        self.rss_cadence_workload_id = None;
        self.rss_cadence_interval_ns = None;
        self.rss_cadence_confirmations = 0;
    }

    fn reset_source6_cadence(&mut self) {
        self.source6_last_train_observed_ns = None;
        self.source6_last_train_scope = None;
        self.source6_training_interval_ns = None;
    }

    fn observe_source6_training_cadence(&mut self, fact: &MachineFact) {
        if fact.source != SourceId(6)
            || !matches!(
                fact.descriptor,
                super::types::DESC_APOLLO_CYCLE
                    | super::types::DESC_APOLLO_CYCLE_ELAPSED
                    | super::types::DESC_PRESSURE
                    | super::types::DESC_HOST_CPU_BUSY
            )
        {
            return;
        }
        let scope = (
            fact.identity.world.workload_id,
            fact.identity.world.thermal_revision,
        );
        // A different owner, workload or thermal regime cannot train a
        // physical polling interval for the current scope.
        self.source6_training_interval_ns = if self.source6_last_train_scope == Some(scope) {
            self.source6_last_train_observed_ns
                .and_then(|before| fact.observed_host_ns.checked_sub(before))
                .filter(|gap| (300_000_000..=2_500_000_000).contains(gap))
        } else {
            None
        };
        self.source6_last_train_observed_ns = Some(fact.observed_host_ns);
        self.source6_last_train_scope = Some(scope);
    }

    fn observe_rss_training_cadence(&mut self, fact: &MachineFact, ingested_at_ns: u64) {
        if fact.descriptor != DESC_PROCESS_MEMORY {
            return;
        }
        let workload_id = fact.identity.world.workload_id;
        if self.rss_cadence_workload_id != Some(workload_id) {
            self.reset_rss_cadence();
            self.rss_cadence_workload_id = Some(workload_id);
        }
        if let Some(prior) = self.rss_cadence_last_ingest_ns {
            let elapsed = ingested_at_ns.saturating_sub(prior);
            // A measured future sampling gap is usable only when it fits the
            // next fact's original 5s TTL and is above the 100ms minimum.
            if (100_000_000..=4_000_000_000).contains(&elapsed) {
                if let Some(previous) = self.rss_cadence_interval_ns {
                    if elapsed.abs_diff(previous) <= previous / 4 {
                        self.rss_cadence_confirmations =
                            self.rss_cadence_confirmations.saturating_add(1).min(3);
                    } else {
                        self.rss_cadence_confirmations = 1;
                    }
                } else {
                    self.rss_cadence_confirmations = 1;
                }
                self.rss_cadence_interval_ns = Some(elapsed);
            } else {
                self.rss_cadence_interval_ns = None;
                self.rss_cadence_confirmations = 0;
            }
        }
        self.rss_cadence_last_ingest_ns = Some(ingested_at_ns);
    }

    fn new(fact: &MachineFact, actual: f64, unit: Unit, ingested_at_ns: u64) -> Self {
        Self {
            entity: fact.entity,
            descriptor: fact.descriptor,
            source: fact.source,
            source_generation: fact.source_generation,
            last_observed_ns: fact.observed_host_ns,
            last_source_sequence: fact.sequence,
            last_ingested_at_ns: Some(ingested_at_ns),
            unit,
            last: actual,
            ema: actual,
            previous_delta: 0.0,
            abs_residual_ema: 0.0,
            observations: 1,
            resolved: 0,
            holdout: 0,
            canary: 0,
            improvement_sum: 0.0,
            improvement_sq_sum: 0.0,
            canary_improvement_sum: 0.0,
            holdout_model_sum: 0.0,
            holdout_persistence_sum: 0.0,
            holdout_context_sum: 0.0,
            holdout_interval_hits: 0,
            canary_model_sum: 0.0,
            canary_persistence_sum: 0.0,
            canary_context_sum: 0.0,
            canary_interval_hits: 0,
            model_abs_error_sum: 0.0,
            baseline_abs_error_sum: 0.0,
            context_baseline_abs_error_sum: 0.0,
            context_means: BTreeMap::new(),
            holdout_by_context: BTreeMap::new(),
            canary_by_context: BTreeMap::new(),
            interval_hits: 0,
            last_anomaly: None,
            first_holdout_ns: None,
            last_holdout_episode: None,
            last_holdout_ns: None,
            contexts: BTreeSet::new(),
            canary_last_episode: None,
            canary_last_ns: None,
            canary_sum_sq: 0.0,
            active_bad_streak: 0,
            last_active_episode: None,
            pending: None,
            needs_bootstrap: false,
            retired_producer: false,
            rss_cadence_last_ingest_ns: None,
            rss_cadence_workload_id: None,
            rss_cadence_interval_ns: None,
            rss_cadence_confirmations: 0,
            source6_last_train_observed_ns: (fact.source == SourceId(6))
                .then_some(fact.observed_host_ns),
            source6_last_train_scope: (fact.source == SourceId(6)).then_some((
                fact.identity.world.workload_id,
                fact.identity.world.thermal_revision,
            )),
            source6_training_interval_ns: None,
            censored: 0,
            candidate: None,
            admitted_workload_id: None,
        }
    }

    fn observe(
        &mut self,
        fact: &MachineFact,
        actual: f64,
        next_id: u64,
        episode: Option<EpisodeSummary>,
        unit: Unit,
        issued_at_ns: u64,
    ) {
        if self.retired_producer
            || fact.source != self.source
            || fact.source_generation != self.source_generation
            || unit != self.unit
        {
            // A producer reboot invalidates old forecasts and candidate
            // authority, while the old episode history remains descriptive.
            *self = Self::new(fact, actual, unit, issued_at_ns);
            return;
        }
        self.last_observed_ns = fact.observed_host_ns;
        self.last_source_sequence = fact.sequence;
        self.last_ingested_at_ns = Some(issued_at_ns);
        // A reserved holdout outcome may be scored against a model trained
        // earlier, but may never bootstrap that model after a context break.
        let reserved_episode = episode.is_some_and(|e| e.id % 5 == 4);
        if self.needs_bootstrap && !reserved_episode {
            self.last = actual;
            self.ema = actual;
            self.pending = None;
            self.needs_bootstrap = false;
            self.reset_rss_cadence();
            self.reset_source6_cadence();
        }
        // Reserved evaluation outcomes may be SCORED, but may not update
        // either model training or its calibration/trend residual state.
        // Otherwise later heldout predictions adapt to earlier test labels.
        // The current observation cannot influence the historical range used
        // to judge it. Unknown prior support remains None, never "normal=0".
        self.last_anomaly = (self.observations >= MIN_TRAIN_SAMPLES)
            .then(|| (actual - self.ema).abs() > (3.0 * self.abs_residual_ema).max(1e-6));
        let mut resolved = None;
        if let Some(prediction) = self.pending.take() {
            let scoped = issued_at_ns < prediction.expires_ns
                && fact.sequence > prediction.issued_sequence
                && fact.observed_host_ns > prediction.issued_ns
                // A corrupted legacy horizon whose lower bound predates its
                // issue is NOT a prospective outcome. Do not credit it.
                && prediction.horizon_ns > prediction.tolerance_ns
                && prediction.issued_identity.shares_live_scope(&fact.identity)
                && prediction.issued_identity.world.workload_id == fact.identity.world.workload_id
                // World workload_id may follow foreground app even while
                // the observed activity switches Browsing <-> Idle. The
                // horizon outcome must match the context at ISSUE, not the
                // context at resolution, or cross-phase drift gets credited
                // as independent holdout/canary support for the wrong phase.
                && prediction.issued_context == episode.map(|current| current.workload)
                && prediction.issued_identity.world.thermal_revision
                    == fact.identity.world.thermal_revision;
            let earliest = prediction
                .target_at_ns
                .saturating_sub(prediction.tolerance_ns);
            let latest = prediction
                .target_at_ns
                .saturating_add(prediction.tolerance_ns)
                .min(prediction.expires_ns);
            if scoped && fact.observed_host_ns < earliest {
                self.pending = Some(prediction); // still waiting for its target horizon
            } else if scoped && fact.observed_host_ns <= latest {
                resolved = Some(prediction);
            } else {
                self.censored = self.censored.saturating_add(1);
            }
        }
        if let Some(prediction) = resolved {
            let baseline_error = (actual - prediction.baseline_estimate).abs();
            // Both baselines were issued BEFORE this observation. Never
            // select the lesser error for each outcome (that is an oracle).
            let context_error = (actual
                - prediction
                    .context_baseline_estimate
                    .unwrap_or(prediction.baseline_estimate))
            .abs();
            let model_error = (actual - prediction.estimate).abs();
            let improvement = baseline_error - model_error;
            self.resolved = self.resolved.saturating_add(1);
            self.model_abs_error_sum += model_error;
            self.baseline_abs_error_sum += baseline_error;
            self.context_baseline_abs_error_sum += context_error;
            self.interval_hits = self.interval_hits.saturating_add(u64::from(
                prediction.interval_low <= actual && actual <= prediction.interval_high,
            ));
            // Drift is evaluated only once per new independent episode, and
            // only for the admitted context. No good historical score can
            // keep a regressing inference active indefinitely.
            if let (Some(candidate), Some(episode)) = (self.candidate.as_mut(), episode) {
                if candidate.stage == ExpansionStage::Active
                    && self.last_active_episode != Some(episode.id)
                {
                    self.last_active_episode = Some(episode.id);
                    if !candidate.active_contexts.contains(&episode.workload)
                        || model_error > baseline_error.min(context_error) * 1.10 + 1e-6
                    {
                        self.active_bad_streak = self.active_bad_streak.saturating_add(1);
                    } else {
                        self.active_bad_streak = 0;
                    }
                    if self.active_bad_streak >= 3 {
                        candidate.stage = ExpansionStage::Retired;
                        candidate.ready_for_authority = false;
                        candidate.admitted_rsi_generation = None;
                        candidate.active_contexts.clear();
                        self.pending = None;
                    }
                }
            }
            let is_canary = self
                .candidate
                .as_ref()
                .is_some_and(|candidate| candidate.stage == ExpansionStage::Canary);
            // The whole episode receives a fixed partition before evaluation:
            // its samples never train the model, and only one resolves a
            // holdout/canary opportunity. Canary is 10% of episode IDs.
            let eligible = episode.is_some_and(|current| {
                current.workload != WorkloadClass::Unknown
                    && current.id % (if is_canary { 10 } else { 5 })
                        == (if is_canary { 9 } else { 4 })
                    && self.last_holdout_episode != Some(current.id)
                    && (!is_canary || self.canary_last_episode != Some(current.id))
                    && (if is_canary {
                        self.canary_last_ns
                    } else {
                        self.last_holdout_ns
                    })
                    .is_none_or(|last_ns| {
                        fact.observed_host_ns.saturating_sub(last_ns) >= INDEPENDENT_EPISODE_GAP_NS
                    })
            });
            if eligible && self.observations >= MIN_TRAIN_SAMPLES {
                let candidate = self.candidate.get_or_insert_with(|| ExpansionCandidate {
                    id: next_id,
                    entity: Some(fact.entity),
                    descriptor: fact.descriptor,
                    kind: ExpansionKind::Predictor,
                    manifest: ExpansionManifest::ema(fact.source, fact.descriptor),
                    stage: ExpansionStage::Shadow,
                    parent_generation: fact.identity.understanding_generation,
                    source_generation: fact.source_generation,
                    holdout_outcomes: 0,
                    canary_outcomes: 0,
                    mean_improvement: None,
                    confidence_lower: None,
                    last_updated_ns: fact.observed_host_ns,
                    ready_for_authority: false,
                    evaluations: 0,
                    execution_failures: 0,
                    last_evaluation_us: 0,
                    cost_overrun_streak: 0,
                    admitted_rsi_generation: None,
                    active_contexts: Vec::new(),
                });
                let episode = episode.expect("eligible requires a current episode");
                self.contexts.insert(episode.workload);
                self.first_holdout_ns.get_or_insert(fact.observed_host_ns);
                if candidate.stage == ExpansionStage::Canary {
                    self.canary_last_episode = Some(episode.id);
                    self.canary_last_ns = Some(fact.observed_host_ns);
                    self.canary = self.canary.saturating_add(1);
                    self.canary_by_context
                        .entry(episode.workload)
                        .or_default()
                        .observe(
                            model_error,
                            baseline_error,
                            context_error,
                            prediction.interval_low <= actual && actual <= prediction.interval_high,
                        );
                    self.canary_model_sum += model_error;
                    self.canary_persistence_sum += baseline_error;
                    self.canary_context_sum += context_error;
                    self.canary_interval_hits =
                        self.canary_interval_hits.saturating_add(u64::from(
                            prediction.interval_low <= actual && actual <= prediction.interval_high,
                        ));
                    self.canary_improvement_sum += improvement;
                    self.canary_sum_sq += improvement * improvement;
                    candidate.canary_outcomes = self.canary;
                    if self.canary >= MIN_HOLDOUT_SAMPLES
                        && fact
                            .observed_host_ns
                            .saturating_sub(self.first_holdout_ns.unwrap_or(u64::MAX))
                            >= 900_000_000_000
                    {
                        let n = self.canary as f64;
                        let mean = self.canary_improvement_sum / n;
                        let variance = (self.canary_sum_sq / n - mean * mean).max(0.0);
                        let lower = mean - 1.96 * (variance / n).sqrt();
                        candidate.confidence_lower = Some(lower);
                        // A predictive test is observational. Active requires
                        // a separate authenticated generation-admission receipt.
                        let best_baseline =
                            self.canary_persistence_sum.min(self.canary_context_sum) / n;
                        let model_mae = self.canary_model_sum / n;
                        candidate.ready_for_authority = lower > 0.0
                            && mean >= self.abs_residual_ema.max(1e-9) * 0.10
                            && best_baseline > 0.0
                            && model_mae <= best_baseline * 0.90
                            && self.canary_interval_hits as f64 / n >= 0.80
                            && !admitted_contexts(
                                &self.holdout_by_context,
                                &self.canary_by_context,
                            )
                            .is_empty();
                        if !candidate.ready_for_authority {
                            candidate.stage = ExpansionStage::Rejected;
                        }
                    }
                } else if candidate.stage == ExpansionStage::Shadow {
                    self.last_holdout_episode = Some(episode.id);
                    self.last_holdout_ns = Some(fact.observed_host_ns);
                    self.holdout = self.holdout.saturating_add(1);
                    self.holdout_by_context
                        .entry(episode.workload)
                        .or_default()
                        .observe(
                            model_error,
                            baseline_error,
                            context_error,
                            prediction.interval_low <= actual && actual <= prediction.interval_high,
                        );
                    self.holdout_model_sum += model_error;
                    self.holdout_persistence_sum += baseline_error;
                    self.holdout_context_sum += context_error;
                    self.holdout_interval_hits =
                        self.holdout_interval_hits.saturating_add(u64::from(
                            prediction.interval_low <= actual && actual <= prediction.interval_high,
                        ));
                    self.improvement_sum += improvement;
                    self.improvement_sq_sum += improvement * improvement;
                    candidate.holdout_outcomes = self.holdout;
                    if self.holdout >= MIN_HOLDOUT_SAMPLES
                        && fact
                            .observed_host_ns
                            .saturating_sub(self.first_holdout_ns.unwrap_or(u64::MAX))
                            >= 900_000_000_000
                    {
                        let mean = self.improvement_sum / self.holdout as f64;
                        let baseline_size = self.abs_residual_ema.max(1e-9);
                        let variance =
                            (self.improvement_sq_sum / self.holdout as f64 - mean * mean).max(0.0);
                        let lower = Some(mean - 1.96 * (variance / self.holdout as f64).sqrt());
                        candidate.mean_improvement = Some(mean);
                        candidate.confidence_lower = lower;
                        // The candidate can be limited to its observed
                        // context; never call a one-context model universal.
                        let n = self.holdout as f64;
                        let best_baseline =
                            self.holdout_persistence_sum.min(self.holdout_context_sum) / n;
                        let model_mae = self.holdout_model_sum / n;
                        candidate.stage = if lower.is_some_and(|limit| limit > 0.0)
                            && mean >= baseline_size * 0.10
                            && best_baseline > 0.0
                            && model_mae <= best_baseline * 0.90
                            && self.holdout_interval_hits as f64 / n >= 0.80
                            && self
                                .holdout_by_context
                                .values()
                                .any(PairedContextQuality::has_independent_support)
                        {
                            ExpansionStage::Canary
                        } else {
                            ExpansionStage::Rejected
                        };
                    }
                }
                candidate.last_updated_ns = fact.observed_host_ns;
            }
            if !reserved_episode {
                self.abs_residual_ema = self.abs_residual_ema * 0.90 + baseline_error * 0.10;
            }
        }
        let delta = actual - self.last;
        if !reserved_episode {
            self.previous_delta = (self.previous_delta * 0.7 + delta * 0.3)
                .clamp(-self.abs_residual_ema * 2.0, self.abs_residual_ema * 2.0);
        }
        let computed_ema = if let Some(candidate) = &mut self.candidate {
            let started = std::time::Instant::now();
            let result = candidate.manifest.evaluate(
                &[Some(NumericSample {
                    value: actual,
                    unit: self.unit,
                })],
                Some(self.ema),
                |descriptor| (descriptor == self.descriptor).then_some(self.unit),
            );
            let used_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            candidate.last_evaluation_us = used_us;
            candidate.evaluations = candidate.evaluations.saturating_add(1);
            let invalid_result = !matches!(&result, Ok(Some(sample)) if sample.unit == self.unit);
            let over_budget = used_us > u64::from(candidate.manifest.budget_us);
            if over_budget || invalid_result {
                candidate.execution_failures = candidate.execution_failures.saturating_add(1);
                candidate.cost_overrun_streak = candidate.cost_overrun_streak.saturating_add(1);
                if invalid_result || candidate.cost_overrun_streak >= 8 {
                    candidate.stage = ExpansionStage::Quarantined;
                    candidate.ready_for_authority = false;
                }
            } else {
                candidate.cost_overrun_streak = 0;
            }
            match result {
                Ok(Some(sample)) if sample.unit == self.unit => Some(sample.value),
                _ => None,
            }
        } else {
            Some(self.ema * 0.65 + actual * 0.35)
        };
        if !reserved_episode {
            // The inference manifest is the same EMA used for forecasts;
            // no measurement from a reserved episode trains this candidate.
            if let Some(ema) = computed_ema {
                self.ema = ema;
            }
            self.observations = self.observations.saturating_add(1);
            // Only non-holdout episodes update the workload mean. This is a
            // bounded, explicit baseline; unknown context has no estimate.
            if let Some(episode) = episode.filter(|e| e.workload != WorkloadClass::Unknown) {
                let entry = self
                    .context_means
                    .entry(episode.workload)
                    .or_insert(ContextMean {
                        n: 0,
                        mean: 0.0,
                        last_episode: None,
                        last_sample_ns: None,
                    });
                // One contribution per distinct training episode: 32 samples
                // from one continuous build must not masquerade as 32 tasks.
                if entry.last_episode != Some(episode.id)
                    && entry.last_sample_ns.is_none_or(|previous| {
                        fact.observed_host_ns.saturating_sub(previous) >= INDEPENDENT_EPISODE_GAP_NS
                    })
                {
                    entry.n = entry.n.saturating_add(1);
                    entry.mean += (actual - entry.mean) / entry.n as f64;
                    entry.last_episode = Some(episode.id);
                    entry.last_sample_ns = Some(fact.observed_host_ns);
                }
            }
        }
        // Keep the last TRAINING sample unchanged during a reserved episode:
        // the next training delta must not indirectly use a heldout label.
        if !reserved_episode {
            self.last = actual;
            self.observe_rss_training_cadence(fact, issued_at_ns);
            self.observe_source6_training_cadence(fact);
        }
        // This is exactly the declared EMA transform in the candidate
        // manifest, rather than a hidden trend term with unrecorded semantics.
        let estimate = self.ema;
        let halfwidth = (self.abs_residual_ema * 2.0).max(1e-6);
        if self.pending.is_none() {
            let learned_source6_interval = if fact.source == SourceId(6)
                && matches!(
                    fact.descriptor,
                    super::types::DESC_APOLLO_CYCLE
                        | super::types::DESC_APOLLO_CYCLE_ELAPSED
                        | super::types::DESC_PRESSURE
                        | super::types::DESC_HOST_CPU_BUSY
                ) {
                self.source6_training_interval_ns
            } else {
                None
            };
            let mut horizon_ns = match fact.descriptor {
                super::types::DESC_PROCESS_CPU => 2_400_000_000,
                // Physical Source6 cadence depends on fast/idle poll and
                // producer freshness. Choose an already-witnessed interval
                // at issuance; immutable 1s fallback preserves legacy Direct
                // observations until genuine timing evidence is available.
                super::types::DESC_APOLLO_CYCLE
                | super::types::DESC_APOLLO_CYCLE_ELAPSED
                | super::types::DESC_PRESSURE
                | super::types::DESC_HOST_CPU_BUSY
                    if fact.source == SourceId(6) =>
                {
                    self.source6_training_interval_ns.unwrap_or(1_000_000_000)
                }
                // Legacy/test-only non-Source6 cycle producers keep their
                // original preissued window and unchanged unit contract.
                super::types::DESC_APOLLO_CYCLE => 300_000_000,
                DESC_PROCESS_MEMORY if self.rss_cadence_confirmations >= 2 => {
                    self.rss_cadence_interval_ns.unwrap_or(1_000_000_000)
                }
                _ => 1_000_000_000,
            };
            // The observed future window is frozen at ISSUE. A global 400ms
            // tolerance would swallow a 300ms Apollo-cycle horizon and credit
            // a sample 1ms later as if it had arrived at the future target.
            let tolerance_ns = if horizon_ns <= 800_000_000 {
                horizon_ns / 4
            } else {
                FORECAST_TOLERANCE_NS
            };
            let mut target_at_ns = issued_at_ns.saturating_add(horizon_ns);
            if let Some(interval) = learned_source6_interval {
                // The owner receives the physical VM sample *after* its
                // original acquisition. The first cadence-aligned future
                // poll may lie inside the issue-time tolerance, especially
                // for a 500ms source delivered 450ms late. Do NOT score that
                // almost-contemporaneous sample. Freeze the earliest later
                // physical cadence boundary that is STRICTLY prospective,
                // bounded by the original 5s Source6 TTL. No re-stamping,
                // widened tolerance or post-outcome target selection.
                let Some(next_physical_at) = next_source6_target_within_ttl(
                    fact.observed_host_ns,
                    issued_at_ns,
                    interval,
                    tolerance_ns,
                    fact.expires_host_ns,
                ) else {
                    return;
                };
                target_at_ns = next_physical_at;
                horizon_ns = next_physical_at - issued_at_ns;
            }
            self.pending = (target_at_ns.saturating_add(tolerance_ns) < fact.expires_host_ns)
                .then_some(Forecast {
                    id: next_id,
                    issued_identity: fact.identity,
                    entity: fact.entity,
                    descriptor: fact.descriptor,
                    unit: self.unit,
                    source: fact.source,
                    source_generation: fact.source_generation,
                    issued_context: episode.map(|e| e.workload),
                    issued_ns: issued_at_ns,
                    target_at_ns,
                    horizon_ns,
                    tolerance_ns,
                    expires_ns: fact.expires_host_ns,
                    issued_sequence: fact.sequence,
                    estimate,
                    baseline_estimate: actual,
                    context_baseline_estimate: episode
                        .and_then(|e| self.context_means.get(&e.workload))
                        .filter(|mean| mean.n >= MIN_TRAIN_SAMPLES)
                        .map(|mean| mean.mean),
                    interval_low: estimate - halfwidth,
                    interval_high: estimate + halfwidth,
                    status: ForecastStatus::Pending,
                    evidence: fact.evidence,
                });
        }
    }

    /// A live producer is not evidence that every metric it owns is still
    /// observable. Park this exact series when its own fact expires, without
    /// invalidating healthy siblings of the same authenticated producer.
    fn park_missing_fact(&mut self) {
        self.pending = None;
        self.needs_bootstrap = true;
        // A different physical regime cannot inherit the old forecast
        // residual scale before an independent new training observation.
        self.abs_residual_ema = 0.0;
        self.reset_rss_cadence();
        self.reset_source6_cadence();
        self.last_anomaly = None;
        self.observations = 1;
        self.resolved = 0;
        self.holdout = 0;
        self.canary = 0;
        self.model_abs_error_sum = 0.0;
        self.baseline_abs_error_sum = 0.0;
        self.context_baseline_abs_error_sum = 0.0;
        self.holdout_model_sum = 0.0;
        self.holdout_persistence_sum = 0.0;
        self.holdout_context_sum = 0.0;
        self.holdout_interval_hits = 0;
        self.canary_model_sum = 0.0;
        self.canary_persistence_sum = 0.0;
        self.canary_context_sum = 0.0;
        self.canary_interval_hits = 0;
        self.interval_hits = 0;
        self.improvement_sum = 0.0;
        self.improvement_sq_sum = 0.0;
        self.canary_improvement_sum = 0.0;
        self.canary_sum_sq = 0.0;
        self.holdout_by_context.clear();
        self.canary_by_context.clear();
        self.contexts.clear();
        self.first_holdout_ns = None;
        self.last_holdout_episode = None;
        self.last_holdout_ns = None;
        self.canary_last_episode = None;
        self.canary_last_ns = None;
        self.active_bad_streak = 0;
        self.last_active_episode = None;
        if let Some(candidate) = &mut self.candidate {
            candidate.stage = ExpansionStage::Shadow;
            candidate.ready_for_authority = false;
            candidate.admitted_rsi_generation = None;
            candidate.active_contexts.clear();
            candidate.holdout_outcomes = 0;
            candidate.canary_outcomes = 0;
            candidate.mean_improvement = None;
            candidate.confidence_lower = None;
            candidate.evaluations = 0;
            candidate.execution_failures = 0;
            candidate.cost_overrun_streak = 0;
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ForecastBook {
    #[serde(with = "series_values")]
    series: BTreeMap<(EntityId, DescriptorId), OnlineSeries>,
    next_id: u64,
    #[serde(skip)]
    recent: VecDeque<Forecast>,
    #[serde(default)]
    evicted_total: u64,
    #[serde(default)]
    censored_total: u64,
}

mod series_values {
    use super::{DescriptorId, EntityId, OnlineSeries, MAX_SERIES};
    use serde::de::{Error, SeqAccess, Visitor};
    use serde::{Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;
    use std::fmt;

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<(EntityId, DescriptorId), OnlineSeries>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        map.values().collect::<Vec<_>>().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<(EntityId, DescriptorId), OnlineSeries>, D::Error> {
        struct BoundedSeries;
        impl<'de> Visitor<'de> for BoundedSeries {
            type Value = BTreeMap<(EntityId, DescriptorId), OnlineSeries>;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("at most 16 distinct predictor series")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut map = BTreeMap::new();
                while let Some(entry) = seq.next_element::<OnlineSeries>()? {
                    if map.len() >= MAX_SERIES {
                        return Err(A::Error::custom("too many predictor series"));
                    }
                    if map
                        .insert((entry.entity, entry.descriptor), entry)
                        .is_some()
                    {
                        return Err(A::Error::custom("duplicate predictor series"));
                    }
                }
                Ok(map)
            }
        }
        deserializer.deserialize_seq(BoundedSeries)
    }
}

impl ForecastBook {
    /// The research book may also be called by a standalone replay adapter.
    /// Never keep an exact-series outstanding forecast after a purported
    /// future/expired/nonrepresentable observation, even if the runtime's
    /// ordinary authenticated ingress would have rejected it first.
    fn censor_unusable_exact_fact(&mut self, fact: &MachineFact) {
        if let Some(series) = self.series.get_mut(&(fact.entity, fact.descriptor)) {
            if series.source == fact.source && series.source_generation == fact.source_generation {
                if series.pending.take().is_some() {
                    series.censored = series.censored.saturating_add(1);
                    self.censored_total = self.censored_total.saturating_add(1);
                }
                // Unsupported/unavailable evidence is loss of the EXACT
                // metric, not merely an interrupted forecast. Demote a
                // Canary/Active immediately, so a distinct live sibling
                // cannot keep its retired authority or readiness visible.
                // The book's cumulative censor counter and separate
                // terminal investigation history remain descriptive.
                series.park_missing_fact();
            }
        }
    }

    /// Historic deterministic test/replay adapter. Production ownership must
    /// use observe_at with actual ingress/forecast issuance time instead.
    pub fn observe(&mut self, fact: &MachineFact, episode: Option<EpisodeSummary>, unit: Unit) {
        self.observe_at(fact, episode, unit, fact.observed_host_ns);
    }

    /// Actual monotonic issuance clock, not a possibly delayed sensor stamp.
    /// Prevents retroactively scored 'future' outcomes in the main forecast
    /// book, which is upstream of observational owner admission.
    pub fn observe_at(
        &mut self,
        fact: &MachineFact,
        episode: Option<EpisodeSummary>,
        unit: Unit,
        ingested_at_ns: u64,
    ) {
        if ingested_at_ns == 0
            || ingested_at_ns < fact.observed_host_ns
            || ingested_at_ns >= fact.expires_host_ns
        {
            self.censor_unusable_exact_fact(fact);
            return;
        }
        if fact.quality != ObservationQuality::Direct {
            self.censor_unusable_exact_fact(fact);
            return;
        }
        let Some(value) = prequential_direct_numeric_value(fact, unit) else {
            self.censor_unusable_exact_fact(fact);
            return;
        };
        let key = (fact.entity, fact.descriptor);
        if self.series.get(&key).is_some_and(|series| {
            (series.retired_producer
                || series.source != fact.source
                || series.source_generation != fact.source_generation
                || series.unit != unit)
                && fact.observed_host_ns <= series.last_observed_ns
        }) {
            // A delayed acquisition by a superseded producer cannot rewind
            // the key's physical clock or reclaim the current predictor.
            return;
        }
        if self.series.get(&key).is_some_and(|series| {
            series.source == fact.source
                && series.source_generation == fact.source_generation
                && !series.retired_producer
                && (fact.sequence <= series.last_source_sequence
                    || fact.observed_host_ns <= series.last_observed_ns
                    || series
                        .last_ingested_at_ns
                        .is_some_and(|prior| ingested_at_ns <= prior))
        }) {
            // A replay must not train EMA, cadence, calibration, a candidate,
            // or create a new forecast. Keep any pending original untouched.
            return;
        }
        // A collector may deliver a *new* physical acquisition after our
        // prediction was issued even though its sample clock predates issue.
        // It is neither a prospective outcome nor an invalid future result:
        // leave the original pending target and its training state untouched.
        // Do not forgive a changed source, workload, episode or thermal scope.
        if self.series.get(&key).is_some_and(|series| {
            series.source == fact.source
                && series.source_generation == fact.source_generation
                && !series.retired_producer
                && series.pending.as_ref().is_some_and(|pending| {
                    fact.observed_host_ns <= pending.issued_ns
                        && pending.issued_ns < ingested_at_ns
                        && ingested_at_ns < pending.expires_ns
                        && pending.issued_identity.shares_live_scope(&fact.identity)
                        && pending.issued_identity.world.workload_id
                            == fact.identity.world.workload_id
                        && pending.issued_identity.world.thermal_revision
                            == fact.identity.world.thermal_revision
                        && pending.issued_context == episode.map(|current| current.workload)
                })
        }) {
            return;
        }
        // No first model or new producer incarnation can be seeded from a
        // reserved holdout/canary value. Historical descriptions may remain,
        // but they provide no trained predictor or fresh source authority.
        if episode.is_some_and(|e| e.id % 5 == 4) {
            match self.series.get(&key) {
                None => return,
                Some(series)
                    if series.retired_producer
                        || series.source != fact.source
                        || series.source_generation != fact.source_generation
                        || series.unit != unit =>
                {
                    let (old_source, old_generation) = (series.source, series.source_generation);
                    self.retire_source(old_source, old_generation);
                    return;
                }
                _ => {}
            }
        }
        let incoming_core = is_core_native_host_series(fact.source, fact.entity, fact.descriptor);
        let non_core_count = self
            .series
            .values()
            .filter(|series| {
                !is_core_native_host_series(series.source, series.entity, series.descriptor)
            })
            .count();
        if !self.series.contains_key(&key)
            && (self.series.len() >= MAX_SERIES
                || (!incoming_core && non_core_count >= MAX_NON_CORE_SERIES))
        {
            // Active graph entities evolve; an old PID cannot monopolize
            // bounded predictor capacity OR starve core physical host facts.
            // Core Source6 windows cannot be displaced by process churn;
            // process windows already preissued cannot be evicted merely to
            // give a later host sensor credit. Prefer evicting an ephemeral
            // process series, then the oldest inactive stable series. Keep
            // preissued pairs until their frozen outcome window ends; churn
            // must not erase the very evidence needed to evaluate them.
            let evict = self
                .series
                .iter()
                .filter(|(_, series)| {
                    !is_core_native_host_series(series.source, series.entity, series.descriptor)
                        && !series
                            .candidate
                            .as_ref()
                            .is_some_and(|candidate| candidate.stage == ExpansionStage::Active)
                        && !series.has_live_preissued_window(fact, episode, ingested_at_ns)
                })
                .min_by_key(|((entity, descriptor), series)| {
                    let process = entity.0 & 0xf000_0000_0000_0000 == 0x1000_0000_0000_0000;
                    (!process, series.last_observed_ns, entity.0, descriptor.0)
                })
                .map(|(key, _)| *key);
            if let Some(oldest) = evict {
                if self
                    .series
                    .remove(&oldest)
                    .is_some_and(|series| series.pending.is_some())
                {
                    self.censored_total = self.censored_total.saturating_add(1);
                }
                self.evicted_total = self.evicted_total.saturating_add(1);
            } else {
                return;
            }
        }
        self.next_id = self.next_id.saturating_add(1).max(1);
        match self.series.get_mut(&key) {
            Some(series) => {
                // A second authorized producer of the same entity/descriptor
                // replaces the prior model owner. The old outstanding
                // prediction is neither a label from the new SourceId nor
                // eligible to survive a producer-incarnation change. Count
                // its loss BEFORE OnlineSeries::observe resets that state.
                if (series.retired_producer
                    || series.source != fact.source
                    || series.source_generation != fact.source_generation
                    || series.unit != unit)
                    && series.pending.take().is_some()
                {
                    series.censored = series.censored.saturating_add(1);
                    self.censored_total = self.censored_total.saturating_add(1);
                }
                // The series scores a physically late or scope-invalid
                // label as censored. Preserve that event in the cumulative
                // book even if no later outcome can resolve this forecast.
                let before = series.censored;
                series.observe(fact, value, self.next_id, episode, unit, ingested_at_ns);
                self.censored_total = self
                    .censored_total
                    .saturating_add(series.censored.saturating_sub(before));
            }
            None => {
                self.series
                    .insert(key, OnlineSeries::new(fact, value, unit, ingested_at_ns));
            }
        }
        if let Some(forecast) = self.series.get(&key).and_then(|s| s.pending.clone()) {
            if self.recent.len() >= 32 {
                self.recent.pop_front();
            }
            self.recent.push_back(forecast);
        }
    }

    pub fn forecasts(&self, now_host_ns: u64) -> Vec<Forecast> {
        self.series
            .values()
            .filter_map(|series| series.pending.clone())
            .filter(|forecast| {
                forecast.expires_ns > now_host_ns && forecast.issued_ns <= now_host_ns
            })
            .take(16)
            .collect()
    }

    /// Exact source/generation of a *measured* underperforming series, not
    /// inferred from a global source grade or an entity-only public score.
    /// Research is diagnostic and cannot change this book's model authority.
    pub(crate) fn underperforming_series(&self) -> Vec<(SourceId, u64, EntityId, DescriptorId)> {
        self.series
            .values()
            .filter(|series| {
                !series.retired_producer
                    && series.resolved >= 32
                    && series.model_abs_error_sum.is_finite()
                    && series.baseline_abs_error_sum.is_finite()
                    && series.context_baseline_abs_error_sum.is_finite()
                    && series.model_abs_error_sum
                        >= series
                            .baseline_abs_error_sum
                            .min(series.context_baseline_abs_error_sum)
            })
            .map(|series| {
                (
                    series.source,
                    series.source_generation,
                    series.entity,
                    series.descriptor,
                )
            })
            .take(16)
            .collect()
    }

    pub fn scores(&self) -> Vec<ForecastScore> {
        self.series
            .values()
            .filter(|series| !series.retired_producer)
            .take(MAX_SERIES)
            .map(|series| {
                let denom = series.resolved.max(1) as f64;
                ForecastScore {
                    entity: series.entity,
                    descriptor: series.descriptor,
                    resolved: series.resolved,
                    independent_holdout: series.holdout,
                    interval_coverage: (series.resolved > 0)
                        .then_some(series.interval_hits as f64 / denom),
                    model_mae: (series.resolved > 0).then_some(series.model_abs_error_sum / denom),
                    baseline_mae: (series.resolved > 0)
                        .then_some(series.baseline_abs_error_sum / denom),
                    context_baseline_mae: (series.resolved > 0)
                        .then_some(series.context_baseline_abs_error_sum / denom),
                    best_simple_baseline_mae: (series.resolved > 0).then_some(
                        series
                            .baseline_abs_error_sum
                            .min(series.context_baseline_abs_error_sum)
                            / denom,
                    ),
                    holdout_model_mae: (series.holdout > 0)
                        .then_some(series.holdout_model_sum / series.holdout.max(1) as f64),
                    holdout_best_baseline_mae: (series.holdout > 0).then_some(
                        series
                            .holdout_persistence_sum
                            .min(series.holdout_context_sum)
                            / series.holdout.max(1) as f64,
                    ),
                    holdout_interval_coverage: (series.holdout > 0)
                        .then_some(series.holdout_interval_hits as f64 / series.holdout as f64),
                    canary_model_mae: (series.canary > 0)
                        .then_some(series.canary_model_sum / series.canary.max(1) as f64),
                    canary_best_baseline_mae: (series.canary > 0).then_some(
                        series.canary_persistence_sum.min(series.canary_context_sum)
                            / series.canary.max(1) as f64,
                    ),
                    canary_interval_coverage: (series.canary > 0)
                        .then_some(series.canary_interval_hits as f64 / series.canary as f64),
                    effective_strata: series.contexts.len().min(u8::MAX as usize) as u8,
                    promoted: series
                        .candidate
                        .as_ref()
                        .is_some_and(|candidate| candidate.stage == ExpansionStage::Active),
                }
            })
            .collect()
    }

    /// Constrained what-if lookup. An eligible scalar is a contextual
    /// association from distinct training episodes, not an intervention
    /// outcome or evidence that Apollo can change apps/devices/network.
    pub fn scenario_priors(&self, now_ns: u64) -> Vec<ScenarioEstimate> {
        let mut result = Vec::new();
        for series in self.series.values().take(MAX_SERIES) {
            let Some(forecast) = series
                .pending
                .as_ref()
                .filter(|forecast| forecast.issued_ns <= now_ns && forecast.expires_ns > now_ns)
            else {
                continue;
            };
            for (context, scenario) in [
                (
                    WorkloadClass::Compiling,
                    UnderstandingScenario::StartCompilation,
                ),
                (WorkloadClass::Idle, UnderstandingScenario::Rest),
            ] {
                let Some(mean) = series
                    .context_means
                    .get(&context)
                    .filter(|mean| mean.n >= MIN_TRAIN_SAMPLES)
                else {
                    continue;
                };
                result.push(ScenarioEstimate {
                    scenario,
                    descriptor: series.descriptor,
                    source: Some(series.source),
                    source_generation: Some(series.source_generation),
                    unit: Some(series.unit),
                    support: ScenarioSupport::HistoricalAssociation,
                    knowledge: KnowledgeClass::Simulated,
                    quality: ObservationQuality::Proxy,
                    issued_ns: Some(forecast.issued_ns),
                    horizon_ns: Some(forecast.horizon_ns),
                    persistence_baseline: Some(forecast.baseline_estimate),
                    contextual_estimate: Some(mean.mean),
                    independent_training_episodes: mean.n,
                    causal_verified: false,
                });
                if result.len() >= 16 {
                    return result;
                }
            }
        }
        result
    }

    pub fn ready_proposals(
        &self,
        identity: UnderstandingIdentity,
        now_ns: u64,
    ) -> Vec<ObservationAdmissionProposal> {
        let scores = self.scores();
        self.series
            .values()
            .filter_map(|series| {
                let candidate = series.candidate.as_ref()?;
                if series.descriptor == DESC_PROCESS_MEMORY
                    // Process RSS is forecastable for bounded diagnostics,
                    // but u64::MAX descriptor normalization does not establish
                    // a valid Core-wide interval scale/owner admission.
                    || candidate.stage != ExpansionStage::Canary
                    || !candidate.ready_for_authority
                    || candidate.parent_generation != identity.understanding_generation
                    || candidate.source_generation != series.source_generation
                    || candidate.manifest.source != series.source
                    || candidate.manifest.inputs != vec![series.descriptor]
                    || now_ns < series.last_observed_ns
                    || now_ns.saturating_sub(series.last_observed_ns) > 5_000_000_000
                {
                    return None;
                }
                let score = *scores.iter().find(|score| {
                    score.entity == series.entity && score.descriptor == series.descriptor
                })?;
                let safe_contexts =
                    admitted_contexts(&series.holdout_by_context, &series.canary_by_context);
                if safe_contexts.is_empty() {
                    return None;
                }
                Some(ObservationAdmissionProposal {
                    identity,
                    entity: series.entity,
                    source: series.source,
                    source_generation: series.source_generation,
                    unit: series.unit,
                    last_observed_ns: series.last_observed_ns,
                    candidate: candidate.clone(),
                    score,
                    observed_contexts: safe_contexts,
                    witness: None,
                })
            })
            .take(MAX_CANDIDATES)
            .collect()
    }

    /// The generation owner issues an unforgeable in-process receipt. The
    /// forecast book independently checks it against its *current* candidate,
    /// not the proposal data submitted to the owner earlier in the cycle.
    pub(crate) fn apply_owner_receipt(
        &mut self,
        receipt: &UnderstandingAdmissionReceipt,
        identity: UnderstandingIdentity,
        now_ns: u64,
    ) -> bool {
        let Some(series) = self.series.get_mut(&(receipt.entity, receipt.descriptor)) else {
            return false;
        };
        let Some(candidate) = series.candidate.as_mut() else {
            return false;
        };
        if candidate.stage != ExpansionStage::Canary
            || !candidate.ready_for_authority
            || candidate.id != receipt.candidate_id
            || candidate.manifest != receipt.manifest
            || candidate.parent_generation != identity.understanding_generation
            || candidate.source_generation != receipt.source_generation
            || candidate.manifest.source != receipt.source
            || series.source != receipt.source
            || series.source_generation != receipt.source_generation
            || now_ns.saturating_sub(series.last_observed_ns) > 5_000_000_000
            || receipt.observed_contexts.is_empty()
            || receipt.observed_contexts
                != admitted_contexts(&series.holdout_by_context, &series.canary_by_context)
        {
            return false;
        }
        candidate.stage = ExpansionStage::Active;
        candidate.ready_for_authority = false;
        candidate.admitted_rsi_generation = Some(receipt.owner_generation.0);
        series.admitted_workload_id = Some(receipt.identity.world.workload_id);
        candidate.active_contexts = receipt.observed_contexts.clone();
        series.active_bad_streak = 0;
        series.last_active_episode = None;
        candidate.last_updated_ns = now_ns;
        true
    }

    pub fn reconcile_owner(&mut self, active_rsi_generation: u64) -> bool {
        let mut retired = false;
        for series in self.series.values_mut() {
            if let Some(candidate) = series.candidate.as_mut() {
                if candidate.stage == ExpansionStage::Active
                    && candidate.admitted_rsi_generation != Some(active_rsi_generation)
                {
                    candidate.stage = ExpansionStage::Retired;
                    candidate.ready_for_authority = false;
                    candidate.admitted_rsi_generation = None;
                    candidate.active_contexts.clear();
                    series.pending = None;
                    series.admitted_workload_id = None;
                    retired = true;
                }
            }
        }
        retired
    }

    pub fn active_forecast_keys(
        &self,
        current_workload_id: u64,
        current_thermal_revision: u64,
    ) -> BTreeSet<(EntityId, DescriptorId, SourceId, u64)> {
        self.series
            .values()
            .filter(|series| {
                series.candidate.as_ref().is_some_and(|candidate| {
                    candidate.stage == ExpansionStage::Active
                        && series.descriptor != DESC_PROCESS_MEMORY
                        && candidate.admitted_rsi_generation.is_some()
                        && series.admitted_workload_id == Some(current_workload_id)
                        && series.pending.as_ref().is_some_and(|forecast| {
                            forecast.issued_identity.world.workload_id == current_workload_id
                                && forecast.issued_identity.world.thermal_revision
                                    == current_thermal_revision
                                && forecast.issued_context.is_some_and(|context| {
                                    candidate.active_contexts.contains(&context)
                                })
                        })
                })
            })
            .map(|series| {
                (
                    series.entity,
                    series.descriptor,
                    series.source,
                    series.source_generation,
                )
            })
            .collect()
    }

    /// Test-only canary fixture to verify admission E2E independently of the
    /// statistical trainer. This cannot mint authority in a release build;
    /// actual production candidates still require live prospective outcomes.
    #[cfg(test)]
    pub(crate) fn seed_synthetic_qualified_canary(
        &mut self,
        entity: EntityId,
        descriptor: DescriptorId,
        observational_generation: u64,
    ) -> Option<u64> {
        let series = self.series.get_mut(&(entity, descriptor))?;
        series.resolved = 1_100;
        series.holdout = 500;
        series.canary = 500;
        series.interval_hits = 1_100;
        series.model_abs_error_sum = 11.0;
        series.baseline_abs_error_sum = 110.0;
        series.context_baseline_abs_error_sum = 99.0;
        series.holdout_model_sum = 5.0;
        series.holdout_persistence_sum = 50.0;
        series.holdout_context_sum = 45.0;
        series.holdout_interval_hits = 500;
        series.canary_model_sum = 5.0;
        series.canary_persistence_sum = 50.0;
        series.canary_context_sum = 45.0;
        series.canary_interval_hits = 500;
        series.holdout_by_context.insert(
            WorkloadClass::Compiling,
            PairedContextQuality {
                independent_episodes: 500,
                model_sum: 5.0,
                persistence_sum: 50.0,
                contextual_sum: 45.0,
                interval_hits: 500,
            },
        );
        series.canary_by_context.insert(
            WorkloadClass::Compiling,
            PairedContextQuality {
                independent_episodes: 500,
                model_sum: 5.0,
                persistence_sum: 50.0,
                contextual_sum: 45.0,
                interval_hits: 500,
            },
        );
        series.contexts.insert(WorkloadClass::Compiling);
        let id = 918;
        series.candidate = Some(ExpansionCandidate {
            id,
            entity: Some(entity),
            descriptor,
            kind: ExpansionKind::Predictor,
            manifest: ExpansionManifest::ema(series.source, descriptor),
            stage: ExpansionStage::Canary,
            parent_generation: observational_generation,
            source_generation: series.source_generation,
            holdout_outcomes: 500,
            canary_outcomes: 500,
            mean_improvement: Some(0.08),
            confidence_lower: Some(0.04),
            last_updated_ns: series.last_observed_ns,
            ready_for_authority: true,
            evaluations: 1_100,
            execution_failures: 0,
            last_evaluation_us: 5,
            cost_overrun_streak: 0,
            admitted_rsi_generation: None,
            active_contexts: Vec::new(),
        });
        Some(id)
    }

    pub fn anomaly_fraction(&self) -> Option<f32> {
        let eligible: Vec<bool> = self
            .series
            .values()
            .filter(|s| !s.retired_producer)
            .filter_map(|s| s.last_anomaly)
            .collect();
        if eligible.is_empty() {
            None
        } else {
            Some(
                eligible.iter().filter(|is_anomaly| **is_anomaly).count() as f32
                    / eligible.len() as f32,
            )
        }
    }

    pub fn candidates(&self) -> Vec<ExpansionCandidate> {
        self.series
            .values()
            .filter_map(|series| series.candidate.clone())
            .take(MAX_CANDIDATES)
            .collect()
    }

    pub fn resolved(&self) -> u64 {
        self.series
            .values()
            .filter(|series| !series.retired_producer)
            .map(|series| series.resolved)
            .sum()
    }

    pub fn evicted_total(&self) -> u64 {
        self.evicted_total
    }

    /// Discard every pending forecast as censored if optional learning stops.
    /// A later sample must never be treated as a missing earlier outcome.
    pub fn censor_pending(&mut self) {
        for series in self.series.values_mut() {
            if series.pending.take().is_some() {
                series.censored = series.censored.saturating_add(1);
                self.censored_total = self.censored_total.saturating_add(1);
            }
            series.needs_bootstrap = true;
            series.reset_rss_cadence();
            series.reset_source6_cadence();
            if let Some(candidate) = &mut series.candidate {
                if candidate.stage == ExpansionStage::Canary
                    || candidate.stage == ExpansionStage::Active
                {
                    candidate.stage = ExpansionStage::Shadow;
                    candidate.ready_for_authority = false;
                    candidate.admitted_rsi_generation = None;
                    candidate.active_contexts.clear();
                }
            }
        }
    }

    /// The owner observed a technical workload boundary even if this series
    /// emitted no sample in the intervening context. A future re-entry into
    /// the same label is not a continuous prequential evaluation episode.
    /// Unlike optional-work suspension, this does not demote an otherwise
    /// qualified candidate or erase previously scored negative outcomes.
    pub(crate) fn censor_pending_on_context_boundary(&mut self) {
        for series in self.series.values_mut() {
            if series.pending.take().is_some() {
                series.censored = series.censored.saturating_add(1);
                self.censored_total = self.censored_total.saturating_add(1);
            }
            series.needs_bootstrap = true;
            series.reset_rss_cadence();
            series.reset_source6_cadence();
        }
    }

    /// Thermal is a separate physical authority boundary: unlike a routine
    /// workload switch it invalidates qualification/calibration from the old
    /// thermal regime. Historical facts remain descriptive, not admission.
    pub(crate) fn censor_and_reset_on_thermal_boundary(&mut self) {
        for series in self.series.values_mut() {
            if series.pending.is_some() {
                series.censored = series.censored.saturating_add(1);
                self.censored_total = self.censored_total.saturating_add(1);
            }
            series.park_missing_fact();
            series.admitted_workload_id = None;
        }
    }

    pub fn retire_source(&mut self, source: SourceId, source_generation: u64) {
        // A rolled source handle may reuse the numerical generation. Old
        // issue receipts therefore cannot remain in the current rolling book.
        self.recent.retain(|forecast| {
            forecast.source != source || forecast.source_generation != source_generation
        });
        for series in self.series.values_mut() {
            if series.source == source && series.source_generation == source_generation {
                if series.pending.take().is_some() {
                    series.censored = series.censored.saturating_add(1);
                    self.censored_total = self.censored_total.saturating_add(1);
                }
                series.retired_producer = true;
                series.needs_bootstrap = true;
                series.last_anomaly = None;
                series.reset_rss_cadence();
                series.reset_source6_cadence();
                series.admitted_workload_id = None;
                if let Some(candidate) = &mut series.candidate {
                    candidate.stage = ExpansionStage::Retired;
                    candidate.ready_for_authority = false;
                    candidate.admitted_rsi_generation = None;
                    candidate.active_contexts.clear();
                }
            }
        }
    }

    /// A source that went silent for longer than its live TTL cannot resume
    /// an old Active inference merely by publishing another sample with the
    /// same SourceId and generation. Preserve historical context means, but
    /// reset every prospective qualification and demand a new owner receipt.
    pub fn park_silent_source(&mut self, source: SourceId, source_generation: u64) {
        for series in self.series.values_mut() {
            if series.source != source || series.source_generation != source_generation {
                continue;
            }
            // Producer TTL elapsed without a witnessed outcome. A silent
            // source is censorship, never a successful prediction or a
            // reason to leave an unaccounted outstanding receipt behind.
            if series.pending.take().is_some() {
                series.censored = series.censored.saturating_add(1);
                self.censored_total = self.censored_total.saturating_add(1);
            }
            series.park_missing_fact();
        }
    }

    /// An authenticated SourceId may continue producing other descriptors.
    /// The exact expired entity/descriptor must still lose admission and
    /// prospective qualification; surviving sibling series are untouched.
    pub fn park_missing_live_facts(
        &mut self,
        live: &BTreeSet<(SourceId, u64, EntityId, DescriptorId)>,
    ) {
        for series in self.series.values_mut() {
            if !series.needs_bootstrap
                && !live.contains(&(
                    series.source,
                    series.source_generation,
                    series.entity,
                    series.descriptor,
                ))
            {
                if series.pending.take().is_some() {
                    series.censored = series.censored.saturating_add(1);
                    self.censored_total = self.censored_total.saturating_add(1);
                }
                series.park_missing_fact();
            }
        }
    }

    pub fn retire_entity(&mut self, entity: EntityId) {
        // PID+nacimiento retirement destroys the only matching future
        // outcome path. Censor each still-issued forecast before removal.
        self.censored_total = self.censored_total.saturating_add(
            self.series
                .iter()
                .filter(|((id, _), series)| *id == entity && series.pending.is_some())
                .count() as u64,
        );
        self.series.retain(|(id, _), _| *id != entity);
        self.recent.retain(|forecast| forecast.entity != entity);
    }

    pub fn reset_live_forecasts(&mut self) {
        for series in self.series.values_mut() {
            if series.pending.take().is_some() {
                series.censored = series.censored.saturating_add(1);
                self.censored_total = self.censored_total.saturating_add(1);
            }
            if let Some(candidate) = &mut series.candidate {
                if candidate.stage == ExpansionStage::Active
                    || candidate.stage == ExpansionStage::Canary
                {
                    candidate.stage = ExpansionStage::Shadow;
                }
                candidate.ready_for_authority = false;
                candidate.admitted_rsi_generation = None;
                candidate.active_contexts.clear();
            }
        }
    }

    /// Historical host-level priors are descriptive only. Process-instance
    /// keys include daemon epoch and would exhaust the bounded catalog after
    /// restart if restored as active. Neither prior predicts nor authorizes a
    /// canary until independently evaluated in this new daemon epoch.
    pub fn restore_historical_priors(&mut self) {
        // Checkpoint serialization retains pending windows to diagnose the
        // previous epoch, but its physical clocks and source permits cannot
        // be replayed after restart. Account for each unresolved window
        // exactly once, including process-instance series dropped below.
        for series in self.series.values_mut() {
            if series.pending.take().is_some() {
                series.censored = series.censored.saturating_add(1);
                self.censored_total = self.censored_total.saturating_add(1);
            }
        }
        self.series
            .retain(|(entity, _), _| entity.0 & 0xf000_0000_0000_0000 != 0x1000_0000_0000_0000);
        for series in self.series.values_mut() {
            // The old daemon's SourceId/generation has NO live permit in the
            // new daemon. In particular its source sequence and monotonic
            // receipt clock cannot reject fresh seq=1 as an old replay.
            series.retired_producer = true;
            series.needs_bootstrap = true;
            series.last_source_sequence = 0;
            series.last_observed_ns = 0;
            series.last_ingested_at_ns = None;
            series.reset_rss_cadence();
            series.reset_source6_cadence();
            series.last_anomaly = None;
            series.resolved = 0;
            series.holdout = 0;
            series.canary = 0;
            series.observations = 1;
            series.improvement_sum = 0.0;
            series.improvement_sq_sum = 0.0;
            series.canary_improvement_sum = 0.0;
            series.canary_sum_sq = 0.0;
            series.holdout_model_sum = 0.0;
            series.holdout_persistence_sum = 0.0;
            series.holdout_context_sum = 0.0;
            series.holdout_interval_hits = 0;
            series.canary_model_sum = 0.0;
            series.canary_persistence_sum = 0.0;
            series.canary_context_sum = 0.0;
            series.canary_interval_hits = 0;
            series.active_bad_streak = 0;
            series.last_active_episode = None;
            series.model_abs_error_sum = 0.0;
            series.baseline_abs_error_sum = 0.0;
            series.context_baseline_abs_error_sum = 0.0;
            series.context_means.clear();
            series.holdout_by_context.clear();
            series.canary_by_context.clear();
            series.interval_hits = 0;
            series.first_holdout_ns = None;
            series.last_holdout_episode = None;
            series.last_holdout_ns = None;
            series.canary_last_episode = None;
            series.canary_last_ns = None;
            series.contexts.clear();
            if let Some(candidate) = &mut series.candidate {
                candidate.stage = ExpansionStage::Shadow;
                candidate.ready_for_authority = false;
                candidate.admitted_rsi_generation = None;
                candidate.active_contexts.clear();
                candidate.holdout_outcomes = 0;
                candidate.canary_outcomes = 0;
                candidate.confidence_lower = None;
                candidate.mean_improvement = None;
            }
        }
        self.recent.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::{EntityKind, FactId, FactValue};
    use super::*;
    use crate::engine::world_state::WorldIdentity;

    #[test]
    fn bounded_capacity_never_evicts_a_physically_resolvable_delayed_holdout_window() {
        let mut book = ForecastBook::default();
        let identity = |sequence: u64, entity: u64| {
            let (mut fact, context) = sample(sequence, 1, entity as f64 / 100.0);
            fact.entity = EntityId(entity);
            (fact, context)
        };
        // Occupy every permitted slot with an independently issued forecast.
        // No observed future sample, fake delivery or Lab receipt is inserted.
        for entity in 1..=MAX_NON_CORE_SERIES as u64 {
            for seq in [1_u64, 2] {
                let (fact, context) = identity(seq, entity);
                book.observe_at(&fact, Some(context), Unit::Fraction, fact.observed_host_ns);
            }
        }
        assert_eq!(book.series.len(), MAX_NON_CORE_SERIES);
        let original = book.forecasts(2_000_000_000);
        assert_eq!(original.len(), MAX_NON_CORE_SERIES);
        assert!(original.iter().all(|forecast| {
            forecast.target_at_ns == 3_000_000_000
                && forecast.issued_ns == 2_000_000_000
                && forecast.tolerance_ns == FORECAST_TOLERANCE_NS
        }));

        // Owner receives a *different* entity at target+450ms, outside the
        // 400ms physical scoring tolerance but still before original TTL.
        // Arrival of this stranger does not prove that the prior 14 physical
        // targets failed, so it cannot evict a frozen reservation.
        let (mut stranger, context) = identity(3, MAX_SERIES as u64 + 1);
        stranger.observed_host_ns = 3_000_000_000;
        book.observe_at(&stranger, Some(context), Unit::Fraction, 3_450_000_000);
        assert_eq!(book.series.len(), MAX_NON_CORE_SERIES);
        assert_eq!(book.evicted_total(), 0);
        assert_eq!(book.forecasts(3_450_000_000), original);

        // The exact previously reserved physical sample was acquired *at*
        // its target and only delivered 450ms later. It legitimately resolves
        // from its original observed_host_ns, not the owner's arrival clock.
        let (future, context) = identity(3, 1);
        book.observe_at(&future, Some(context), Unit::Fraction, 3_460_000_000);
        assert_eq!(book.resolved(), 1);
        assert_eq!(book.evicted_total(), 0);
        assert_eq!(book.series.len(), MAX_NON_CORE_SERIES);

        // Once all original physical TTLs have truly expired, ordinary
        // bounded replacement may progress instead of pinning dead series.
        let (new, context) = identity(8, MAX_SERIES as u64 + 1);
        book.observe_at(&new, Some(context), Unit::Fraction, 8_100_000_000);
        assert_eq!(book.series.len(), MAX_NON_CORE_SERIES);
        assert_eq!(book.evicted_total(), 1);
        assert!(book.series.contains_key(&(new.entity, new.descriptor)));
    }

    #[test]
    fn r87a_cycle_horizon_matches_normal_poll_and_cannot_score_early_label() {
        // A fixed future 2s target is reachable from both 500ms fast and 2s
        // idle polling. Earlier reactive/wakeup samples cannot resolve it.
        let mk = |sequence: u64, stamp: u64| {
            let (mut fact, mut episode) = sample(sequence, 1, 30.0 + sequence as f64);
            fact.source = SourceId(6);
            fact.descriptor = super::super::types::DESC_APOLLO_CYCLE;
            fact.observed_host_ns = stamp;
            fact.expires_host_ns = stamp + 5_000_000_000;
            episode.began_ns = stamp;
            episode.ended_ns = stamp;
            (fact, episode)
        };
        let mut book = ForecastBook::default();
        let (first, context) = mk(1, 1_000_000_000);
        book.observe_at(
            &first,
            Some(context),
            Unit::Milliseconds,
            first.observed_host_ns,
        );
        let (issued, context) = mk(2, 3_000_000_000);
        book.observe_at(
            &issued,
            Some(context),
            Unit::Milliseconds,
            issued.observed_host_ns,
        );
        let frozen = book.forecasts(issued.observed_host_ns).pop().unwrap();
        assert_eq!(frozen.horizon_ns, 2_000_000_000);
        assert_eq!(frozen.tolerance_ns, 400_000_000);
        assert_eq!(frozen.target_at_ns, 5_000_000_000);
        let (early, context) = mk(3, 3_100_000_000);
        book.observe_at(
            &early,
            Some(context),
            Unit::Milliseconds,
            early.observed_host_ns,
        );
        assert_eq!(
            book.scores()[0].resolved,
            0,
            "100ms is not the 2s future outcome"
        );
        assert_eq!(book.forecasts(early.observed_host_ns), vec![frozen.clone()]);
        // Intermediate 500ms fast ticks are real Direct observations but
        // still must not count as outcomes of the frozen 2s issue.
        for (sequence, stamp) in [(4, 3_500_000_000), (5, 4_000_000_000), (6, 4_500_000_000)] {
            let (early, context) = mk(sequence, stamp);
            book.observe_at(
                &early,
                Some(context),
                Unit::Milliseconds,
                early.observed_host_ns,
            );
            assert_eq!(book.scores()[0].resolved, 0);
            assert_eq!(book.forecasts(stamp), vec![frozen.clone()]);
        }
        let (target, context) = mk(7, 5_000_000_000);
        book.observe_at(
            &target,
            Some(context),
            Unit::Milliseconds,
            target.observed_host_ns,
        );
        assert_eq!(book.scores()[0].resolved, 1);
        assert_eq!(book.scores()[0].independent_holdout, 0);
        // The next predeclared horizon must also censor late/out-of-window
        // observations rather than moving its target retrospectively.
        let next = book.forecasts(target.observed_host_ns).pop().unwrap();
        assert_eq!(next.horizon_ns, 500_000_000);
        assert_eq!(next.tolerance_ns, 125_000_000);
        let (late, context) = mk(8, next.target_at_ns + next.tolerance_ns + 1);
        book.observe_at(
            &late,
            Some(context),
            Unit::Milliseconds,
            late.observed_host_ns,
        );
        assert_eq!(book.scores()[0].resolved, 1);
    }

    #[test]
    fn source6_cycle_idle_two_second_receipts_resolve_only_at_preissued_target() {
        let mut book = ForecastBook::default();
        let mk = |sequence: u64, stamp: u64| {
            let (mut fact, mut episode) = sample(sequence, 1, 30.0 + sequence as f64);
            fact.source = SourceId(6);
            fact.descriptor = super::super::types::DESC_APOLLO_CYCLE;
            fact.observed_host_ns = stamp;
            fact.expires_host_ns = stamp + 5_000_000_000;
            episode.began_ns = stamp;
            episode.ended_ns = stamp;
            (fact, episode)
        };
        let (first, context) = mk(1, 1_000_000_000);
        book.observe_at(
            &first,
            Some(context),
            Unit::Milliseconds,
            first.observed_host_ns,
        );
        let (issue, context) = mk(2, 3_000_000_000);
        book.observe_at(
            &issue,
            Some(context),
            Unit::Milliseconds,
            issue.observed_host_ns,
        );
        let declared = book.forecasts(issue.observed_host_ns).pop().unwrap();
        assert_eq!(declared.target_at_ns, 5_000_000_000);
        let (result, context) = mk(3, 5_000_000_000);
        book.observe_at(
            &result,
            Some(context),
            Unit::Milliseconds,
            result.observed_host_ns,
        );
        assert_eq!(book.scores()[0].resolved, 1);
        assert_eq!(book.scores()[0].independent_holdout, 0);
    }

    #[test]
    fn source6_fast_half_second_receipts_preissue_half_second_target() {
        let mk = |sequence: u64, stamp: u64| {
            let (mut fact, mut episode) = sample(sequence, 1, 0.30 + sequence as f64 * 0.01);
            fact.source = SourceId(6);
            fact.descriptor = super::super::types::DESC_PRESSURE;
            fact.observed_host_ns = stamp;
            fact.expires_host_ns = stamp + 5_000_000_000;
            episode.began_ns = stamp;
            episode.ended_ns = stamp;
            (fact, episode)
        };
        let mut book = ForecastBook::default();
        let (first, context) = mk(1, 1_000_000_000);
        book.observe_at(
            &first,
            Some(context),
            Unit::Fraction,
            first.observed_host_ns,
        );
        let (issue, context) = mk(2, 1_500_000_000);
        book.observe_at(
            &issue,
            Some(context),
            Unit::Fraction,
            issue.observed_host_ns,
        );
        let predicted = book.forecasts(issue.observed_host_ns).pop().unwrap();
        assert_eq!(predicted.horizon_ns, 500_000_000);
        assert_eq!(predicted.tolerance_ns, 125_000_000);
        assert_eq!(predicted.target_at_ns, 2_000_000_000);
        let (early, context) = mk(3, 1_800_000_000);
        book.observe_at(
            &early,
            Some(context),
            Unit::Fraction,
            early.observed_host_ns,
        );
        assert_eq!(book.scores()[0].resolved, 0);
        let (target, context) = mk(4, 2_000_000_000);
        book.observe_at(
            &target,
            Some(context),
            Unit::Fraction,
            target.observed_host_ns,
        );
        assert_eq!(book.scores()[0].resolved, 1);
    }

    #[test]
    fn physical_source6_pressure_and_cpu_forecast_use_idle_safe_future_clock() {
        for descriptor in [
            super::super::types::DESC_PRESSURE,
            super::super::types::DESC_HOST_CPU_BUSY,
        ] {
            let mk = |sequence: u64, stamp: u64| {
                let (mut fact, mut episode) = sample(sequence, 1, 0.30 + sequence as f64 * 0.01);
                fact.source = SourceId(6);
                fact.descriptor = descriptor;
                fact.observed_host_ns = stamp;
                fact.expires_host_ns = stamp + 5_000_000_000;
                episode.began_ns = stamp;
                episode.ended_ns = stamp;
                (fact, episode)
            };
            let mut book = ForecastBook::default();
            let (first, context) = mk(1, 1_000_000_000);
            book.observe_at(
                &first,
                Some(context),
                Unit::Fraction,
                first.observed_host_ns,
            );
            let (issue, context) = mk(2, 3_000_000_000);
            book.observe_at(
                &issue,
                Some(context),
                Unit::Fraction,
                issue.observed_host_ns,
            );
            let predicted = book.forecasts(issue.observed_host_ns).pop().unwrap();
            assert_eq!(predicted.target_at_ns, 5_000_000_000);
            assert_eq!(predicted.tolerance_ns, 400_000_000);
            let (outcome, context) = mk(3, 5_000_000_000);
            book.observe_at(
                &outcome,
                Some(context),
                Unit::Fraction,
                outcome.observed_host_ns,
            );
            assert_eq!(book.scores()[0].resolved, 1, "{descriptor:?}");
            assert_eq!(book.scores()[0].independent_holdout, 0);

            let mut late_book = ForecastBook::default();
            late_book.observe_at(
                &first,
                Some(context),
                Unit::Fraction,
                first.observed_host_ns,
            );
            let (issue, context) = mk(4, 3_000_000_000);
            late_book.observe_at(
                &issue,
                Some(context),
                Unit::Fraction,
                issue.observed_host_ns,
            );
            let (late, context) = mk(5, 5_400_000_001);
            late_book.observe_at(&late, Some(context), Unit::Fraction, late.observed_host_ns);
            assert_eq!(late_book.scores()[0].resolved, 0, "{descriptor:?}");
            assert_eq!(late_book.censored_total, 1, "{descriptor:?}");
            late_book.observe_at(&late, Some(context), Unit::Fraction, late.observed_host_ns);
            assert_eq!(
                late_book.censored_total, 1,
                "replayed Source6 receipt cannot count another censor"
            );
        }
    }

    #[test]
    fn physical_preissue_sample_delivered_later_cannot_cancel_future_forecast() {
        let mk = |sequence: u64, observed: u64, pressure: f64| {
            let (mut fact, mut episode) = sample(sequence, 1, pressure);
            fact.source = SourceId(6);
            fact.descriptor = super::super::types::DESC_PRESSURE;
            fact.observed_host_ns = observed;
            fact.expires_host_ns = observed + 5_000_000_000;
            episode.began_ns = observed;
            episode.ended_ns = observed;
            (fact, episode)
        };
        let mut book = ForecastBook::default();
        let (a, context) = mk(1, 98_000_000_000, 0.30);
        book.observe_at(&a, Some(context), Unit::Fraction, 98_100_000_000);
        let (issue, context) = mk(2, 100_000_000_000, 0.32);
        // Issue is bound to actual receipt at 100.25s, not to acquisition
        // at 100.0s. A new cache generation B was acquired at 100.2s but
        // will arrive at the owner only at 100.5s.
        book.observe_at(&issue, Some(context), Unit::Fraction, 100_250_000_000);
        let predicted = book.forecasts(100_250_000_000).pop().unwrap();
        assert_eq!(predicted.issued_ns, 100_250_000_000);
        assert_eq!(
            predicted.target_at_ns, 102_000_000_000,
            "physical cadence remains anchored to the kernel sample, never owner delivery"
        );
        assert_eq!(predicted.horizon_ns, 1_750_000_000);
        let observed_before_issue = book.series.values().next().unwrap().observations;
        let (b, context) = mk(3, 100_200_000_000, 0.34);
        book.observe_at(&b, Some(context), Unit::Fraction, 100_500_000_000);
        assert_eq!(book.forecasts(100_500_000_000), vec![predicted]);
        assert_eq!(
            book.series.values().next().unwrap().observations,
            observed_before_issue,
            "late delivery of a preissued physical sample cannot retrain"
        );
        assert_eq!(book.scores()[0].resolved, 0);
        let (c, context) = mk(4, 102_250_000_000, 0.4);
        book.observe_at(&c, Some(context), Unit::Fraction, 102_250_000_000);
        assert_eq!(book.scores()[0].resolved, 1);
        assert_eq!(book.scores()[0].independent_holdout, 0);
    }

    #[test]
    fn source6_physical_cadence_scores_future_sample_despite_owner_delivery_lag() {
        let mk = |sequence: u64, physical_ns: u64, pressure: f64| {
            let (mut fact, mut episode) = sample(sequence, 1, pressure);
            fact.source = SourceId(6);
            fact.descriptor = super::super::types::DESC_PRESSURE;
            fact.observed_host_ns = physical_ns;
            fact.expires_host_ns = physical_ns + 5_000_000_000;
            episode.began_ns = physical_ns;
            episode.ended_ns = physical_ns;
            (fact, episode)
        };
        let mut book = ForecastBook::default();
        for (seq, physical, value) in [(1, 98_000_000_000, 0.31), (2, 100_000_000_000, 0.33)] {
            let (fact, episode) = mk(seq, physical, value);
            book.observe_at(&fact, Some(episode), Unit::Fraction, physical + 450_000_000);
        }
        let frozen = book.forecasts(100_450_000_000).pop().expect("preissued");
        assert_eq!(frozen.issued_ns, 100_450_000_000);
        assert_eq!(frozen.target_at_ns, 102_000_000_000);
        assert_eq!(frozen.horizon_ns, 1_550_000_000);
        assert_eq!(frozen.tolerance_ns, 400_000_000);
        let (early, episode) = mk(3, 101_200_000_000, 0.34);
        book.observe_at(&early, Some(episode), Unit::Fraction, 101_650_000_000);
        assert_eq!(book.forecasts(101_650_000_000), vec![frozen]);
        assert_eq!(book.scores()[0].resolved, 0);
        let (future, episode) = mk(4, 102_000_000_000, 0.41);
        book.observe_at(&future, Some(episode), Unit::Fraction, 102_450_000_000);
        assert_eq!(book.scores()[0].resolved, 1);

        // A stale physical sample arriving after its expected next poll
        // cannot move the issue backward or mint a retroactive outcome.
        let mut stale_book = ForecastBook::default();
        let (first, context) = mk(1, 98_000_000_000, 0.31);
        stale_book.observe_at(&first, Some(context), Unit::Fraction, 98_450_000_000);
        let (stale, context) = mk(2, 100_000_000_000, 0.32);
        stale_book.observe_at(&stale, Some(context), Unit::Fraction, 102_100_000_000);
        assert!(stale_book.forecasts(102_100_000_000).is_empty());
    }

    #[test]
    fn short_source6_cadence_with_late_owner_receipt_targets_second_physical_future() {
        let mk = |seq: u64, physical: u64| {
            let (mut fact, mut context) = sample(seq, 1, 0.3 + 0.01 * seq as f64);
            fact.source = SourceId(6);
            fact.descriptor = super::super::types::DESC_PRESSURE;
            fact.observed_host_ns = physical;
            fact.expires_host_ns = physical + 5_000_000_000;
            context.began_ns = physical;
            context.ended_ns = physical;
            (fact, context)
        };
        let mut book = ForecastBook::default();
        for (seq, physical) in [
            (1, 98_000_000_000),
            (2, 98_500_000_000),
            (3, 99_000_000_000),
            (4, 99_500_000_000),
        ] {
            let (fact, context) = mk(seq, physical);
            book.observe_at(&fact, Some(context), Unit::Fraction, physical + 450_000_000);
        }
        assert_eq!(book.scores()[0].resolved, 1);
        let target = book
            .forecasts(99_950_000_000)
            .pop()
            .expect("a genuinely future physical poll remains");
        assert_eq!(target.issued_ns, 99_950_000_000);
        assert_eq!(target.target_at_ns, 100_500_000_000);
        assert_eq!(target.tolerance_ns, 125_000_000);
        assert!(target.target_at_ns > target.issued_ns + target.tolerance_ns);
        let (too_early, context) = mk(5, 100_000_000_000);
        book.observe_at(&too_early, Some(context), Unit::Fraction, 100_450_000_000);
        assert_eq!(
            book.scores()[0].resolved,
            1,
            "first post-issue poll is not the preissued horizon"
        );
        let (future, context) = mk(6, 100_500_000_000);
        book.observe_at(&future, Some(context), Unit::Fraction, 100_950_000_000);
        assert_eq!(book.scores()[0].resolved, 2);

        assert_eq!(
            next_source6_target_within_ttl(100, 550, 500, 125, 900),
            None
        );
        assert_eq!(
            next_source6_target_within_ttl(100, 550, 500, 125, 2000),
            Some(1100)
        );
        assert_eq!(
            next_source6_target_within_ttl(u64::MAX - 4, u64::MAX - 3, 500, 125, u64::MAX),
            None
        );
    }

    #[test]
    fn r59b_replayed_rss_fact_never_trains_or_renews_existing_prediction() {
        let (mut fact, episode) = sample(1, 1, 0.4);
        fact.entity = super::super::types::process_instance_id(77, 30, 18).unwrap();
        fact.entity_kind = EntityKind::ProcessInstance;
        fact.descriptor = DESC_PROCESS_MEMORY;
        fact.source = SourceId(1);
        fact.value = Some(FactValue::Count {
            value: 256 * 1024 * 1024,
        });
        let mut book = ForecastBook::default();
        book.observe_at(&fact, Some(episode), Unit::Bytes, fact.observed_host_ns);
        for _ in 0..32 {
            book.observe_at(&fact, Some(episode), Unit::Bytes, fact.observed_host_ns);
        }
        let prior = book.series.values().next().unwrap();
        assert_eq!(prior.observations, 1);
        assert_eq!(prior.resolved, 0);
        assert_eq!(prior.rss_cadence_confirmations, 0);
        assert!(prior.pending.is_none());

        let (mut next, episode) = sample(2, 1, 0.5);
        next.entity = fact.entity;
        next.entity_kind = fact.entity_kind;
        next.descriptor = fact.descriptor;
        next.source = fact.source;
        next.value = Some(FactValue::Count {
            value: 272 * 1024 * 1024,
        });
        book.observe_at(&next, Some(episode), Unit::Bytes, next.observed_host_ns);
        assert_eq!(book.series.values().next().unwrap().observations, 2);
        assert_eq!(book.forecasts(next.observed_host_ns).len(), 1);
        let original = book.forecasts(next.observed_host_ns).pop().unwrap();
        // Neither duplicate sequence nor a newer sequence with regressed
        // original source time may replace the earlier preissued forecast.
        for _ in 0..32 {
            book.observe_at(&next, Some(episode), Unit::Bytes, next.observed_host_ns);
        }
        let mut regressed = next.clone();
        regressed.sequence = 300;
        regressed.observed_host_ns = fact.observed_host_ns;
        regressed.expires_host_ns = next.expires_host_ns;
        book.observe_at(
            &regressed,
            Some(episode),
            Unit::Bytes,
            next.observed_host_ns + 1,
        );
        assert_eq!(book.series.values().next().unwrap().observations, 2);
        assert_eq!(book.forecasts(next.observed_host_ns), vec![original]);
        assert_eq!(
            book.series
                .values()
                .next()
                .unwrap()
                .rss_cadence_confirmations,
            0,
            "two accepted samples only establish the first cadence receipt"
        );
    }

    #[test]
    fn r56b_only_canonical_direct_count_bytes_is_exact_numeric_process_rss() {
        let (mut fact, episode) = sample(1, 1, 0.4);
        fact.descriptor = DESC_PROCESS_MEMORY;
        fact.source = SourceId(1);
        fact.entity_kind = EntityKind::ProcessInstance;
        fact.entity = super::super::types::process_instance_id(77, 30, 18).unwrap();
        fact.value = Some(FactValue::Count {
            value: 1024 * 1024 * 512,
        });
        let exact = prequential_direct_numeric_value(&fact, Unit::Bytes);
        assert_eq!(exact, Some(512.0 * 1024.0 * 1024.0));
        let mut book = ForecastBook::default();
        book.observe_at(&fact, Some(episode), Unit::Bytes, fact.observed_host_ns);
        assert_eq!(book.series.len(), 1);

        let mut disallowed = fact.clone();
        disallowed.source = SourceId(6);
        assert_eq!(
            prequential_direct_numeric_value(&disallowed, Unit::Bytes),
            None
        );
        disallowed = fact.clone();
        disallowed.entity_kind = EntityKind::Host;
        assert_eq!(
            prequential_direct_numeric_value(&disallowed, Unit::Bytes),
            None
        );
        disallowed = fact.clone();
        disallowed.quality = ObservationQuality::Proxy;
        assert_eq!(
            prequential_direct_numeric_value(&disallowed, Unit::Bytes),
            None
        );
        disallowed = fact.clone();
        disallowed.value = Some(FactValue::Scalar { value: 512.0 });
        assert_eq!(
            prequential_direct_numeric_value(&disallowed, Unit::Bytes),
            None
        );
        disallowed = fact.clone();
        disallowed.value = Some(FactValue::Count {
            value: (1_u64 << 53) + 1,
        });
        assert_eq!(
            prequential_direct_numeric_value(&disallowed, Unit::Bytes),
            None
        );
        assert_eq!(prequential_direct_numeric_value(&fact, Unit::Count), None);
        disallowed = fact.clone();
        disallowed.descriptor = super::super::types::DESC_SESSION;
        disallowed.entity_kind = EntityKind::Session;
        assert_eq!(
            prequential_direct_numeric_value(&disallowed, Unit::Count),
            None
        );

        // Internal model admission into Core remains disallowed for RSS until
        // a per-resource uncertainty normalization and a fresh owner receipt.
        let id = book.seed_synthetic_qualified_canary(fact.entity, DESC_PROCESS_MEMORY, 1);
        assert!(id.is_some());
        assert!(book
            .ready_proposals(fact.identity, fact.observed_host_ns)
            .is_empty());
    }

    fn capacity_rss_fact(index: u32, sequence: u64, when: u64) -> (MachineFact, EpisodeSummary) {
        let (mut fact, mut episode) = sample(sequence, 1, 0.0);
        fact.entity = super::super::types::process_instance_id(77, index, 18).unwrap();
        fact.entity_kind = EntityKind::ProcessInstance;
        fact.descriptor = DESC_PROCESS_MEMORY;
        fact.value = Some(FactValue::Count { value: 1024 * 1024 });
        fact.observed_host_ns = when;
        fact.expires_host_ns = when + 5_000_000_000;
        episode.began_ns = when;
        episode.ended_ns = when;
        (fact, episode)
    }

    fn capacity_pending_book() -> ForecastBook {
        let mut book = ForecastBook::default();
        for sequence in 1..=2 {
            for index in 1..=MAX_NON_CORE_SERIES as u32 {
                let (fact, episode) = capacity_rss_fact(index, sequence, sequence * 1_000_000_000);
                book.observe(&fact, Some(episode), Unit::Bytes);
            }
        }
        assert_eq!(book.forecasts(2_000_000_000).len(), MAX_NON_CORE_SERIES);
        book
    }

    #[test]
    fn process_saturation_preserves_native_pressure_and_cpu_prospective_forecast_slots() {
        let mut book = ForecastBook::default();
        for index in 1..=MAX_SERIES as u32 {
            for sequence in 1..=2 {
                // Source1's 14 pending streams issued at 2s before the last
                // two candidate processes appear at 2.1s. Never submit a
                // past 1s sample after a future 2s prediction was issued.
                let at_ns = if index as usize > MAX_NON_CORE_SERIES {
                    2_100_000_000 + (sequence - 1) * 100_000_000
                } else {
                    sequence * 1_000_000_000
                };
                let (mut fact, mut episode) = capacity_rss_fact(index, sequence, at_ns);
                if index as usize > MAX_NON_CORE_SERIES {
                    // The original two pending world revisions must precede
                    // the newcomer. An out-of-order WORLD revision is an
                    // actual scope boundary, not valid capacity pressure.
                    fact.identity.world.revision = 3;
                    episode.world_revision = 3;
                }
                book.observe_at(&fact, Some(episode), Unit::Bytes, fact.observed_host_ns);
            }
        }
        // No pending Source1 forecast is evicted, and two native host slots
        // remain reserved BEFORE Source6 pressure/CPU becomes available.
        assert_eq!(book.series.len(), MAX_NON_CORE_SERIES);
        assert_eq!(book.evicted_total(), 0);
        let old_process_ids = book
            .forecasts(2_100_000_000)
            .into_iter()
            .map(|f| f.id)
            .collect::<Vec<_>>();
        assert_eq!(old_process_ids.len(), MAX_NON_CORE_SERIES);

        let native = |metric: DescriptorId, sequence: u64, at_ns: u64| {
            let (mut fact, mut episode) = sample(sequence, 1, 0.3);
            fact.source = SourceId(6);
            fact.entity = EntityId(1);
            fact.entity_kind = EntityKind::Host;
            fact.descriptor = metric;
            fact.value = Some(FactValue::Scalar {
                value: 0.3 + sequence as f64 / 100.0,
            });
            fact.observed_host_ns = at_ns;
            fact.expires_host_ns = at_ns + 5_000_000_000;
            episode.began_ns = at_ns;
            episode.ended_ns = at_ns;
            (fact, episode)
        };
        let core_metrics = [
            super::super::types::DESC_PRESSURE,
            super::super::types::DESC_HOST_CPU_BUSY,
        ];
        for sequence in 1..=2 {
            for metric in core_metrics {
                let at_ns = 2_100_000_000 + (sequence - 1) * 500_000_000;
                let (fact, episode) = native(metric, sequence, at_ns);
                book.observe_at(&fact, Some(episode), Unit::Fraction, at_ns);
            }
        }
        assert_eq!(book.series.len(), MAX_SERIES);
        assert_eq!(book.evicted_total(), 0);
        assert!(book.forecasts(2_600_000_000).iter().any(|f| {
            f.source == SourceId(6)
                && f.descriptor == super::super::types::DESC_PRESSURE
                && f.target_at_ns == 3_100_000_000
        }));
        assert!(book.forecasts(2_600_000_000).iter().any(|f| {
            f.source == SourceId(6)
                && f.descriptor == super::super::types::DESC_HOST_CPU_BUSY
                && f.target_at_ns == 3_100_000_000
        }));
        let (stranger, episode) = capacity_rss_fact(100, 3, 2_700_000_000);
        book.observe_at(
            &stranger,
            Some(episode),
            Unit::Bytes,
            stranger.observed_host_ns,
        );
        assert!(!book
            .series
            .contains_key(&(stranger.entity, stranger.descriptor)));
        assert_eq!(book.evicted_total(), 0);
        assert!(old_process_ids
            .iter()
            .all(|id| book.forecasts(2_700_000_000).iter().any(|f| f.id == *id)));

        for metric in core_metrics {
            let (fact, episode) = native(metric, 3, 3_100_000_000);
            book.observe_at(&fact, Some(episode), Unit::Fraction, fact.observed_host_ns);
        }
        let scores = book.scores();
        assert_eq!(
            scores
                .iter()
                .filter(|s| {
                    s.entity == EntityId(1)
                        && core_metrics.contains(&s.descriptor)
                        && s.resolved == 1
                })
                .count(),
            2,
            "both independently acquired core host streams must score prospective outcomes"
        );
        assert_eq!(book.series.len(), MAX_SERIES);
        assert_eq!(book.evicted_total(), 0);
        // A synthetic or unavailable pressure label cannot be used to fill
        // another Source6 core slot or stand in for the kernel's real receipt.
        let (mut unavailable, episode) =
            native(super::super::types::DESC_PRESSURE, 4, 3_600_000_000);
        unavailable.quality = ObservationQuality::Proxy;
        book.observe_at(
            &unavailable,
            Some(episode),
            Unit::Fraction,
            unavailable.observed_host_ns,
        );
        assert_eq!(
            book.scores()
                .iter()
                .filter(|s| {
                    s.entity == EntityId(1)
                        && core_metrics.contains(&s.descriptor)
                        && s.resolved > 1
                })
                .count(),
            0
        );
    }

    #[test]
    fn capacity_keeps_pending_forecasts_until_their_future_outcome() {
        let mut book = capacity_pending_book();
        let (newcomer, episode) = capacity_rss_fact(100, 3, 2_100_000_000);
        book.observe(&newcomer, Some(episode), Unit::Bytes);
        assert_eq!(
            book.evicted_total(),
            0,
            "do not discard outstanding future pairs"
        );
        assert_eq!(book.series.len(), MAX_NON_CORE_SERIES);
        assert!(!book
            .series
            .contains_key(&(newcomer.entity, newcomer.descriptor)));
        let (future, episode) = capacity_rss_fact(1, 4, 3_000_000_000);
        book.observe(&future, Some(episode), Unit::Bytes);
        assert_eq!(
            book.resolved(),
            1,
            "the retained preissued pair must resolve"
        );
    }

    #[test]
    fn capacity_original_ttl_releases_slots_after_late_physical_delivery_window() {
        let mut book = capacity_pending_book();
        let (newcomer, episode) = capacity_rss_fact(100, 3, 3_400_000_000);
        book.observe(&newcomer, Some(episode), Unit::Bytes);
        assert_eq!(
            book.evicted_total(),
            0,
            "the target window includes its endpoint"
        );
        // The arrival clock is NOT the acquisition clock. A physically valid
        // acquisition from another entity can be delivered after the target
        // tolerance, so deadline passage alone cannot evict the old arm.
        let (newcomer, episode) = capacity_rss_fact(100, 4, 3_400_000_001);
        book.observe(&newcomer, Some(episode), Unit::Bytes);
        assert_eq!(book.evicted_total(), 0);
        // No TTL was extended: after the first source's actual acquisition
        // expiration, stale pending work is evictable as before.
        let (newcomer, episode) = capacity_rss_fact(100, 7, 7_000_000_001);
        book.observe(&newcomer, Some(episode), Unit::Bytes);
        assert_eq!(book.evicted_total(), 1);
        assert_eq!(book.censored_total, 1);
        assert_eq!(book.resolved(), 0);
        book.observe(&newcomer, Some(episode), Unit::Bytes);
        assert_eq!(book.censored_total, 1, "a replay cannot censor twice");
        assert_eq!(book.series.len(), MAX_NON_CORE_SERIES);
    }

    #[test]
    fn capacity_incompatible_scope_cannot_pin_old_forecasts() {
        for boundary in 0..10 {
            let mut book = capacity_pending_book();
            let (mut newcomer, mut episode) = capacity_rss_fact(100, 3, 2_100_000_000);
            match boundary {
                0 => newcomer.identity.world.daemon_epoch += 1,
                1 => newcomer.identity.world.session_revision += 1,
                2 => newcomer.identity.world.capability_revision += 1,
                3 => newcomer.identity.consent_revision += 1,
                4 => newcomer.identity.world.workload_id += 1,
                5 => newcomer.identity.world.thermal_revision += 1,
                6 => episode.workload = WorkloadClass::Idle,
                7 => newcomer.identity.context_revision += 1,
                8 => newcomer.identity.understanding_generation += 1,
                _ => newcomer.source_generation += 1,
            }
            book.observe(&newcomer, Some(episode), Unit::Bytes);
            assert_eq!(book.evicted_total(), 1, "boundary {boundary}");
            assert!(book
                .series
                .contains_key(&(newcomer.entity, newcomer.descriptor)));
        }
    }

    #[test]
    fn capacity_retirement_and_restore_release_pending_slots() {
        let mut book = capacity_pending_book();
        book.retire_source(SourceId(1), 1);
        assert!(book.forecasts(2_100_000_000).is_empty());
        let (mut newcomer, episode) = capacity_rss_fact(100, 3, 2_100_000_000);
        newcomer.source_generation = 2;
        book.observe(&newcomer, Some(episode), Unit::Bytes);
        assert_eq!(book.evicted_total(), 1);
        assert_eq!(book.censored_total, MAX_NON_CORE_SERIES as u64);

        let mut restored = capacity_pending_book();
        restored.restore_historical_priors();
        assert!(
            restored.series.is_empty(),
            "old process instances cannot pin after restart"
        );
        restored.observe(&newcomer, Some(episode), Unit::Bytes);
        assert_eq!(restored.series.len(), 1);
        assert_eq!(restored.evicted_total(), 0);
    }

    #[test]
    fn capacity_admits_new_series_when_a_metric_becomes_unavailable() {
        let mut book = capacity_pending_book();
        let (mut unavailable, episode) =
            capacity_rss_fact(MAX_NON_CORE_SERIES as u32, 3, 2_050_000_000);
        unavailable.quality = ObservationQuality::Unavailable;
        unavailable.value = None;
        book.observe(&unavailable, Some(episode), Unit::Bytes);
        assert_eq!(book.censored_total, 1);
        let (newcomer, episode) = capacity_rss_fact(100, 4, 2_100_000_000);
        book.observe(&newcomer, Some(episode), Unit::Bytes);
        assert!(book
            .series
            .contains_key(&(newcomer.entity, newcomer.descriptor)));
        assert!(!book
            .series
            .contains_key(&(unavailable.entity, unavailable.descriptor)));
        assert_eq!(
            book.forecasts(newcomer.observed_host_ns).len(),
            MAX_NON_CORE_SERIES - 1
        );
        assert_eq!(book.series.len(), MAX_NON_CORE_SERIES);
        assert_eq!(
            book.censored_total, 1,
            "already censored work cannot count twice"
        );
    }

    #[test]
    fn r56_count_pid_churn_preserves_existing_host_scalar_series() {
        let mut book = ForecastBook::default();
        let (mut host, host_episode) = sample(1, 1, 0.35);
        host.source = SourceId(6);
        book.observe(&host, Some(host_episode), Unit::Fraction);
        for seq in 2..=(MAX_SERIES as u64 * 4) {
            let (mut memory, episode) = sample(seq, 1, 0.0);
            memory.entity = super::super::types::process_instance_id(77, seq as u32, 18).unwrap();
            memory.entity_kind = EntityKind::ProcessInstance;
            memory.descriptor = DESC_PROCESS_MEMORY;
            memory.source = SourceId(1);
            memory.value = Some(FactValue::Count {
                value: seq * 1024 * 1024,
            });
            book.observe(&memory, Some(episode), Unit::Bytes);
            assert!(book.series.len() <= MAX_SERIES);
        }
        assert!(
            book.series.contains_key(&(host.entity, host.descriptor)),
            "round-robin process-memory churn must evict process entries before host source6"
        );
        assert!(book.evicted_total() > 0);
    }

    #[test]
    fn r58b_expired_at_ingress_and_future_rss_labels_censor_exact_forecast() {
        let mut book = ForecastBook::default();
        let make = |sequence: u64, bytes: u64| {
            let (mut fact, episode) = sample(sequence, 1, 0.0);
            fact.entity = super::super::types::process_instance_id(77, 30, 18).unwrap();
            fact.entity_kind = EntityKind::ProcessInstance;
            fact.descriptor = DESC_PROCESS_MEMORY;
            fact.source = SourceId(1);
            fact.value = Some(FactValue::Count { value: bytes });
            fact.observed_host_ns = 100_000_000_000 + sequence * 1_000_000_000;
            fact.expires_host_ns = fact.observed_host_ns + 5_000_000_000;
            (fact, episode)
        };
        for (seq, bytes) in [(1, 100 * 1024 * 1024), (2, 120 * 1024 * 1024)] {
            let (fact, episode) = make(seq, bytes);
            book.observe_at(&fact, Some(episode), Unit::Bytes, fact.observed_host_ns);
        }
        assert_eq!(book.forecasts(102_000_000_000).len(), 1);
        let (late, episode) = make(3, 130 * 1024 * 1024);
        book.observe_at(&late, Some(episode), Unit::Bytes, late.expires_host_ns + 1);
        assert_eq!(book.resolved(), 0);
        assert!(book.forecasts(late.expires_host_ns + 1).is_empty());
        assert_eq!(book.censored_total, 1);
        let (fresh, episode) = make(4, 140 * 1024 * 1024);
        book.observe_at(&fresh, Some(episode), Unit::Bytes, fresh.observed_host_ns);
        assert_eq!(book.resolved(), 0);
        assert_eq!(book.forecasts(fresh.observed_host_ns).len(), 1);
        let (future, episode) = make(5, 160 * 1024 * 1024);
        book.observe_at(
            &future,
            Some(episode),
            Unit::Bytes,
            future.observed_host_ns - 1,
        );
        assert_eq!(book.resolved(), 0);
        assert_eq!(book.censored_total, 2);
        assert!(book.forecasts(future.observed_host_ns).is_empty());
        let (new_target, episode) = make(6, 170 * 1024 * 1024);
        book.observe_at(
            &new_target,
            Some(episode),
            Unit::Bytes,
            new_target.observed_host_ns,
        );
        assert_eq!(
            book.resolved(),
            0,
            "invalid labels do not create positive prospective support"
        );
    }

    #[test]
    fn r58b_label_received_after_original_forecast_expiry_is_censored() {
        let fact = |sequence: u64| {
            let (mut fact, episode) = sample(sequence, 1, 0.0);
            fact.entity = super::super::types::process_instance_id(77, 30, 18).unwrap();
            fact.entity_kind = EntityKind::ProcessInstance;
            fact.descriptor = DESC_PROCESS_MEMORY;
            fact.source = SourceId(1);
            fact.value = Some(FactValue::Count {
                value: (100 + sequence) * 1024 * 1024,
            });
            fact.observed_host_ns = 99_000_000_000 + sequence * 1_000_000_000;
            fact.expires_host_ns = fact.observed_host_ns + 5_000_000_000;
            (fact, episode)
        };
        let prepare = || {
            let mut book = ForecastBook::default();
            for seq in [1, 2] {
                let (f, e) = fact(seq);
                book.observe_at(&f, Some(e), Unit::Bytes, f.observed_host_ns);
            }
            assert_eq!(book.forecasts(101_000_000_000).len(), 1);
            book
        };
        let (outcome, episode) = fact(3); // observed T=102s, still live until T=107s
        let mut delayed = prepare(); // prediction from T=101 expires T=106s
        delayed.observe_at(&outcome, Some(episode), Unit::Bytes, 106_500_000_000);
        assert_eq!(delayed.resolved(), 0);
        let series = delayed.series.values().next().unwrap();
        assert_eq!(series.censored, 1);
        assert_eq!(
            delayed.censored_total, 1,
            "late physical receipt must appear in book total"
        );
        assert_eq!(series.holdout, 0);
        assert_eq!(series.canary, 0);
        assert!(!series
            .candidate
            .as_ref()
            .is_some_and(|c| c.ready_for_authority));

        let mut timely = prepare();
        timely.observe_at(
            &outcome,
            Some(episode),
            Unit::Bytes,
            outcome.observed_host_ns,
        );
        assert_eq!(timely.resolved(), 1);
        assert_eq!(timely.series.values().next().unwrap().censored, 0);
        assert_eq!(timely.censored_total, 0);
    }

    #[test]
    fn source6_missing_exact_descriptor_censors_once_without_killing_live_sibling() {
        let native = |sequence: u64, stamp: u64, descriptor| {
            let (mut fact, mut episode) = sample(sequence, 1, 0.3 + sequence as f64 / 100.0);
            fact.source = SourceId(6);
            fact.descriptor = descriptor;
            fact.observed_host_ns = stamp;
            fact.expires_host_ns = stamp + 5_000_000_000;
            episode.began_ns = stamp;
            episode.ended_ns = stamp;
            (fact, episode)
        };
        let pressure = super::super::types::DESC_PRESSURE;
        let cpu = super::super::types::DESC_HOST_CPU_BUSY;
        let mut book = ForecastBook::default();
        for (seq, stamp) in [(1, 100_000_000_000), (2, 100_500_000_000)] {
            let (fact, episode) = native(seq, stamp, pressure);
            book.observe_at(&fact, Some(episode), Unit::Fraction, stamp + 450_000_000);
        }
        let issued_pressure = book
            .forecasts(100_950_000_000)
            .into_iter()
            .find(|forecast| forecast.descriptor == pressure)
            .expect("authentic pressure must issue a prospective forecast");
        assert_eq!(issued_pressure.target_at_ns, 101_500_000_000);

        // CPU remains genuinely live, with an independently issued window,
        // when pressure's own original five-second fact TTL expires.
        for (seq, stamp) in [(3, 104_000_000_000), (4, 104_500_000_000)] {
            let (fact, episode) = native(seq, stamp, cpu);
            book.observe_at(&fact, Some(episode), Unit::Fraction, stamp + 450_000_000);
        }
        let live = BTreeSet::from([(SourceId(6), 1, EntityId(1), cpu)]);
        book.park_missing_live_facts(&live);
        assert_eq!(book.censored_total, 1);
        assert!(book.series[&(EntityId(1), pressure)].pending.is_none());
        assert_eq!(book.series[&(EntityId(1), pressure)].censored, 1);
        assert!(book.series[&(EntityId(1), cpu)].pending.is_some());
        book.park_missing_live_facts(&live);
        assert_eq!(book.censored_total, 1, "repeated TTL must be idempotent");
        book.park_silent_source(SourceId(6), 1);
        assert_eq!(
            book.censored_total, 2,
            "later CPU source loss censors its own pending"
        );
        book.park_silent_source(SourceId(6), 1);
        assert_eq!(
            book.censored_total, 2,
            "same source loss cannot count twice"
        );
    }

    #[test]
    fn entity_retirement_and_hard_scope_reset_account_each_unresolved_window_once() {
        let mut book = ForecastBook::default();
        for entity in [11, 12] {
            for seq in [1, 2] {
                let (mut fact, episode) = sample(seq, 1, entity as f64 / 100.0);
                fact.entity = EntityId(entity);
                book.observe_at(&fact, Some(episode), Unit::Fraction, fact.observed_host_ns);
            }
        }
        assert_eq!(book.forecasts(2_000_000_000).len(), 2);
        book.retire_entity(EntityId(11));
        book.retire_entity(EntityId(11));
        assert_eq!(book.censored_total, 1);
        assert_eq!(book.forecasts(2_000_000_000).len(), 1);
        book.reset_live_forecasts();
        book.reset_live_forecasts();
        assert_eq!(book.censored_total, 2);
        assert!(book.forecasts(2_000_000_000).is_empty());
        assert_eq!(book.resolved(), 0);
    }

    #[test]
    fn r59a_rss_sampling_cadence_is_trained_only_before_future_target() {
        let mut book = ForecastBook::default();
        let mk = |seq: u64, at: u64| {
            let (mut fact, episode) = sample(seq, 1, 0.0);
            fact.entity = super::super::types::process_instance_id(77, 30, 18).unwrap();
            fact.entity_kind = EntityKind::ProcessInstance;
            fact.descriptor = DESC_PROCESS_MEMORY;
            fact.source = SourceId(1);
            fact.value = Some(FactValue::Count {
                value: (300 + seq) * 1024 * 1024,
            });
            fact.observed_host_ns = at;
            fact.expires_host_ns = at + 5_000_000_000;
            (fact, episode)
        };
        let t0 = 100_000_000_000;
        for seq in 1..=5_u64 {
            let at = t0 + (seq - 1) * 2_400_000_000;
            let (fact, episode) = mk(seq, at);
            book.observe_at(&fact, Some(episode), Unit::Bytes, at);
            if seq == 2 {
                let prediction = book.forecasts(at).pop().unwrap();
                assert_eq!(
                    prediction.horizon_ns, 1_000_000_000,
                    "earliest target cannot borrow a future cadence observation"
                );
            }
            if seq == 4 {
                let prediction = book.forecasts(at).pop().unwrap();
                assert_eq!(prediction.horizon_ns, 2_400_000_000);
                assert_eq!(prediction.target_at_ns, at + 2_400_000_000);
                assert_eq!(prediction.issued_ns, at);
            }
            if seq == 5 {
                let score = book.scores().pop().unwrap();
                assert_eq!(
                    score.resolved, 1,
                    "only the precommitted cadence target resolves"
                );
                assert_eq!(score.independent_holdout, 0);
                assert!(score.baseline_mae.unwrap() > 0.0);
            }
        }
        // A later reserved holdout cannot update the next trainable cadence.
        let (mut reserved, mut episode) = mk(6, t0 + 5 * 3_000_000_000);
        episode.id = 4; // reserved holdout partition
        book.observe_at(
            &reserved,
            Some(episode),
            Unit::Bytes,
            reserved.observed_host_ns,
        );
        let series = book.series.values().next().unwrap();
        assert_eq!(series.rss_cadence_interval_ns, Some(2_400_000_000));
        assert_eq!(series.rss_cadence_confirmations, 3);
        // Owner-observed context transition invalidates the trained cadence.
        book.censor_pending_on_context_boundary();
        let series = book.series.values().next().unwrap();
        assert_eq!(series.rss_cadence_interval_ns, None);
        assert_eq!(series.rss_cadence_confirmations, 0);
        reserved.value = Some(FactValue::Count {
            value: (1_u64 << 53) + 1,
        });
        assert_eq!(
            prequential_direct_numeric_value(&reserved, Unit::Bytes),
            None
        );
    }

    fn sample(seq: u64, context: u64, value: f64) -> (MachineFact, EpisodeSummary) {
        let identity = UnderstandingIdentity::new(WorldIdentity {
            daemon_epoch: 77,
            revision: seq,
            workload_id: 1,
            capability_revision: 1,
            thermal_revision: 1,
            process_revision: 1,
            session_revision: 1,
            kill_switch: false,
            sleeping: false,
        });
        let when = seq * 1_000_000_000;
        (
            MachineFact {
                id: FactId(seq),
                identity,
                entity: EntityId(1),
                entity_kind: EntityKind::Host,
                descriptor: super::super::types::DESC_PRESSURE,
                source: SourceId(1),
                source_generation: 1,
                sequence: seq,
                observed_host_ns: when,
                expires_host_ns: when + 5_000_000_000,
                value: Some(FactValue::Scalar { value }),
                quality: ObservationQuality::Direct,
                confidence: 1.0,
                evidence: None,
            },
            EpisodeSummary {
                id: context,
                workload: WorkloadClass::Compiling,
                began_ns: when,
                ended_ns: when,
                world_revision: seq,
            },
        )
    }

    #[test]
    fn r28d_main_forecast_uses_real_issuance_not_retroactive_observation() {
        let (first, episode) = sample(1, 1, 0.4);
        let mut delayed = ForecastBook::default();
        delayed.observe_at(
            &first,
            Some(episode),
            Unit::Fraction,
            first.observed_host_ns,
        );
        let (mut a, episode) = sample(2, 1, 0.5);
        a.observed_host_ns = 20_000_000_000;
        a.expires_host_ns = 30_000_000_000;
        delayed.observe_at(&a, Some(episode), Unit::Fraction, 28_000_000_000);
        let issued = delayed.forecasts(28_000_000_000);
        assert_eq!(issued.len(), 1);
        assert_eq!(issued[0].issued_ns, 28_000_000_000);
        let (mut b, episode) = sample(3, 1, 0.6);
        b.observed_host_ns = 25_000_000_000;
        b.expires_host_ns = 35_000_000_000;
        delayed.observe_at(&b, Some(episode), Unit::Fraction, 29_000_000_000);
        assert_eq!(
            delayed.resolved(),
            0,
            "B was already observed before the prediction for B was issued"
        );

        let mut fresh = ForecastBook::default();
        fresh.observe_at(
            &first,
            Some(episode),
            Unit::Fraction,
            first.observed_host_ns,
        );
        fresh.observe_at(&a, Some(episode), Unit::Fraction, a.observed_host_ns);
        b.observed_host_ns = 21_000_000_000;
        b.expires_host_ns = 31_000_000_000;
        fresh.observe_at(&b, Some(episode), Unit::Fraction, b.observed_host_ns);
        assert_eq!(
            fresh.resolved(),
            1,
            "actual future Direct input still resolves"
        );
    }

    #[test]
    fn r28c_reserved_outcomes_do_not_retrain_calibration_or_trend() {
        let (initial, _) = sample(1, 1, 0.4);
        let mut left = OnlineSeries::new(&initial, 0.4, Unit::Fraction, initial.observed_host_ns);
        let (train, context) = sample(2, 1, 0.5);
        left.observe(
            &train,
            0.5,
            2,
            Some(context),
            Unit::Fraction,
            train.observed_host_ns,
        );
        assert!(left.pending.is_some());
        let mut right = left.clone();
        let original_width = left.abs_residual_ema;
        let original_trend = left.previous_delta;
        let (reserved_a, holdout) = sample(3, 4, 0.6);
        let (reserved_b, _) = sample(3, 4, 0.95);
        left.observe(
            &reserved_a,
            0.6,
            3,
            Some(holdout),
            Unit::Fraction,
            reserved_a.observed_host_ns,
        );
        right.observe(
            &reserved_b,
            0.95,
            3,
            Some(holdout),
            Unit::Fraction,
            reserved_b.observed_host_ns,
        );
        assert_eq!(left.abs_residual_ema, original_width);
        assert_eq!(right.abs_residual_ema, original_width);
        assert_eq!(left.previous_delta, original_trend);
        assert_eq!(right.previous_delta, original_trend);
        assert_eq!(left.ema, right.ema);
        assert_eq!(
            left.pending.as_ref().unwrap().interval_high
                - left.pending.as_ref().unwrap().interval_low,
            right.pending.as_ref().unwrap().interval_high
                - right.pending.as_ref().unwrap().interval_low
        );
        assert_ne!(
            left.model_abs_error_sum, right.model_abs_error_sum,
            "reserved labels are still scored, just not used to train the calibrator"
        );
    }

    #[test]
    fn contextual_baseline_needs_distinct_training_episodes() {
        let mut book = ForecastBook::default();
        for seq in 1..90 {
            let (fact, episode) = sample(seq, 1, 0.4);
            book.observe(&fact, Some(episode), Unit::Fraction);
        }
        let only_one = book.forecasts(89_000_000_000);
        assert_eq!(only_one.len(), 1);
        assert_eq!(only_one[0].context_baseline_estimate, None);
        assert!(book.scenario_priors(89_000_000_000).is_empty());
        for seq in 90..145 {
            let (fact, episode) = sample(seq, seq, 0.4);
            book.observe(&fact, Some(episode), Unit::Fraction);
        }
        assert!(
            book.scenario_priors(144_000_000_000).is_empty(),
            "55 adjacent, autocorrelated one-second episodes are not 32 independent observations"
        );
        for seq in 145..1_450 {
            let (fact, episode) = sample(seq, seq, 0.4);
            book.observe(&fact, Some(episode), Unit::Fraction);
        }
        let now_independent = book.forecasts(1_449_000_000_000);
        assert_eq!(now_independent.len(), 1);
        assert_eq!(now_independent[0].context_baseline_estimate, Some(0.4));
        let associated = book.scenario_priors(1_449_000_000_000);
        assert_eq!(associated.len(), 1);
        assert_eq!(
            associated[0].scenario,
            UnderstandingScenario::StartCompilation
        );
        assert_eq!(
            associated[0].support,
            ScenarioSupport::HistoricalAssociation
        );
        assert!(associated[0].independent_training_episodes >= 32);
        assert!(!associated[0].causal_verified);
        let score = &book.scores()[0];
        assert!(score.context_baseline_mae.is_some());
        assert!(score.best_simple_baseline_mae.unwrap() <= score.baseline_mae.unwrap());
        assert!(score.best_simple_baseline_mae.unwrap() <= score.context_baseline_mae.unwrap());
    }

    #[test]
    fn r52_reserved_episode_cannot_bootstrap_training_after_context_boundary() {
        let mut book = ForecastBook::default();
        for (sequence, value) in [(1, 0.2), (2, 0.3)] {
            let (fact, episode) = sample(sequence, 1, value);
            book.observe(&fact, Some(episode), Unit::Fraction);
        }
        let trained = book.series.values().next().unwrap();
        let (old_ema, old_last, old_delta, old_residual, old_n) = (
            trained.ema,
            trained.last,
            trained.previous_delta,
            trained.abs_residual_ema,
            trained.observations,
        );
        book.censor_pending_on_context_boundary();
        for (sequence, value) in [(3, 0.9), (4, 0.95)] {
            let (fact, reserved) = sample(sequence, 4, value);
            book.observe(&fact, Some(reserved), Unit::Fraction);
            let current = book.series.values().next().unwrap();
            assert_eq!(current.ema, old_ema);
            assert_eq!(current.last, old_last);
            assert_eq!(current.previous_delta, old_delta);
            assert_eq!(current.abs_residual_ema, old_residual);
            assert_eq!(current.observations, old_n);
            assert!(current.needs_bootstrap);
        }
        let (next_training, training) = sample(5, 5, 0.4);
        book.observe(&next_training, Some(training), Unit::Fraction);
        assert!(!book.series.values().next().unwrap().needs_bootstrap);
        assert_eq!(book.series.values().next().unwrap().last, 0.4);
        assert_eq!(book.series.values().next().unwrap().observations, old_n + 1);
    }

    #[test]
    fn r52_cold_and_new_incarnation_reserved_only_abstain_from_training() {
        let mut cold = ForecastBook::default();
        let (holdout, reserved) = sample(4, 4, 0.9);
        cold.observe(&holdout, Some(reserved), Unit::Fraction);
        assert!(cold.series.is_empty());
        assert!(cold.forecasts(4_000_000_000).is_empty());
        let (first_training, training) = sample(5, 5, 0.3);
        cold.observe(&first_training, Some(training), Unit::Fraction);
        assert_eq!(cold.series.values().next().unwrap().ema, 0.3);

        let mut next_generation = holdout;
        next_generation.source_generation = 2;
        next_generation.sequence = 6;
        next_generation.observed_host_ns = 6_000_000_000;
        next_generation.expires_host_ns = 11_000_000_000;
        cold.censor_pending_on_context_boundary();
        cold.observe(&next_generation, Some(reserved), Unit::Fraction);
        assert_eq!(cold.series.values().next().unwrap().source_generation, 1);
        assert!(cold.forecasts(6_000_000_000).is_empty());
        assert_eq!(cold.series.values().next().unwrap().ema, 0.3);
    }

    #[test]
    fn foreground_identity_same_but_workload_phase_change_censors_prediction() {
        let mut book = ForecastBook::default();
        let (first, compiling) = sample(1, 1, 0.4);
        book.observe(&first, Some(compiling), Unit::Fraction);
        let (second, compiling) = sample(2, 1, 0.5);
        book.observe(&second, Some(compiling), Unit::Fraction);
        assert_eq!(book.forecasts(2_000_000_000).len(), 1);
        let (third, mut idle) = sample(3, 2, 0.6);
        idle.workload = WorkloadClass::Idle;
        // Real app foreground unchanged: workload_id stays 1. That is NOT
        // evidence the predicted compiling context held until the outcome.
        book.observe(&third, Some(idle), Unit::Fraction);
        assert_eq!(book.resolved(), 0);
        assert_eq!(book.scores()[0].independent_holdout, 0);
        let issued_under_idle = book.forecasts(3_000_000_000);
        assert_eq!(issued_under_idle.len(), 1);
        assert_eq!(
            issued_under_idle[0].issued_context,
            Some(WorkloadClass::Idle)
        );
        let (fourth, mut idle) = sample(4, 2, 0.61);
        idle.workload = WorkloadClass::Idle;
        book.observe(&fourth, Some(idle), Unit::Fraction);
        assert_eq!(book.resolved(), 1);
        assert_eq!(book.scores()[0].independent_holdout, 0);
    }

    #[test]
    fn historical_import_and_origin_loss_cannot_restore_ready_authority() {
        let mut book = ForecastBook::default();
        let (fact, episode) = sample(1, 1, 0.4);
        book.observe(&fact, Some(episode), Unit::Fraction);
        let series = book.series.values_mut().next().unwrap();
        let mut candidate = ExpansionCandidate {
            id: 9,
            entity: Some(fact.entity),
            descriptor: fact.descriptor,
            kind: ExpansionKind::Predictor,
            manifest: ExpansionManifest::ema(fact.source, fact.descriptor),
            stage: ExpansionStage::Active,
            parent_generation: 1,
            source_generation: 1,
            holdout_outcomes: 500,
            canary_outcomes: 500,
            mean_improvement: Some(0.2),
            confidence_lower: Some(0.1),
            last_updated_ns: fact.observed_host_ns,
            ready_for_authority: true,
            evaluations: 1,
            execution_failures: 0,
            last_evaluation_us: 1,
            cost_overrun_streak: 0,
            admitted_rsi_generation: Some(0),
            active_contexts: vec![WorkloadClass::Compiling],
        };
        series.candidate = Some(candidate.clone());
        book.reset_live_forecasts();
        assert!(!book.candidates()[0].ready_for_authority);
        candidate.stage = ExpansionStage::Active;
        candidate.ready_for_authority = true;
        book.series.values_mut().next().unwrap().candidate = Some(candidate.clone());
        book.retire_source(fact.source, 1);
        assert_eq!(book.candidates()[0].stage, ExpansionStage::Retired);
        assert!(!book.candidates()[0].ready_for_authority);
        book.series.values_mut().next().unwrap().candidate = Some(candidate);
        book.restore_historical_priors();
        assert_eq!(book.candidates()[0].stage, ExpansionStage::Shadow);
        assert!(!book.candidates()[0].ready_for_authority);
    }

    #[test]
    fn changing_authenticated_source_owner_censors_old_window_before_rebootstrap() {
        let mut book = ForecastBook::default();
        let (first, context) = sample(1, 1, 0.30);
        let (second, context2) = sample(2, 1, 0.31);
        book.observe_at(
            &first,
            Some(context),
            Unit::Fraction,
            first.observed_host_ns,
        );
        book.observe_at(
            &second,
            Some(context2),
            Unit::Fraction,
            second.observed_host_ns,
        );
        let old = book.forecasts(second.observed_host_ns);
        assert_eq!(old.len(), 1);
        assert_eq!(book.censored_total, 0);
        // Another Direct producer owns precisely the same descriptor/entity
        // but is NOT the old producer's pending physical outcome.
        let (mut next, ctx) = sample(3, 1, 0.4);
        next.source = SourceId(7);
        next.source_generation = 2;
        book.observe_at(&next, Some(ctx), Unit::Fraction, next.observed_host_ns);
        assert_eq!(book.censored_total, 1);
        assert_eq!(book.resolved(), 0);
        assert!(book.forecasts(next.observed_host_ns).is_empty());
        assert_eq!(
            book.series[&(next.entity, next.descriptor)].source,
            SourceId(7)
        );
        // Physical data from the old owner acquired BEFORE the new owner's
        // sample must not win a race solely by arriving later.
        book.observe_at(
            &second,
            Some(context2),
            Unit::Fraction,
            next.observed_host_ns + 250_000_000,
        );
        assert_eq!(
            book.series[&(next.entity, next.descriptor)].source,
            SourceId(7)
        );
        assert_eq!(book.censored_total, 1);
        // Re-observing an exact new-producer fact is replay, not new loss.
        book.observe_at(&next, Some(ctx), Unit::Fraction, next.observed_host_ns);
        assert_eq!(book.censored_total, 1);
        let (mut continuation, ctx) = sample(4, 1, 0.42);
        continuation.source = SourceId(7);
        continuation.source_generation = 2;
        book.observe_at(
            &continuation,
            Some(ctx),
            Unit::Fraction,
            continuation.observed_host_ns,
        );
        assert!(book
            .forecasts(continuation.observed_host_ns)
            .iter()
            .all(|f| {
                f.source == SourceId(7) && f.source_generation == 2 && f.issued_ns < f.target_at_ns
            }));
        assert_eq!(book.censored_total, 1);
    }

    #[test]
    fn checkpoint_restore_censors_unresolved_host_and_process_windows_once_without_live_replay() {
        let mut original = ForecastBook::default();
        for (entity, unit, kind, descriptor) in [
            (
                EntityId(1),
                Unit::Fraction,
                EntityKind::Host,
                super::super::types::DESC_PRESSURE,
            ),
            (
                super::super::types::process_instance_id_precise(77, 23, 100, 12).unwrap(),
                Unit::Bytes,
                EntityKind::ProcessInstance,
                DESC_PROCESS_MEMORY,
            ),
        ] {
            for seq in [1_u64, 2] {
                let (mut fact, ctx) = sample(seq, 1, 0.3);
                fact.entity = entity;
                fact.entity_kind = kind;
                fact.descriptor = descriptor;
                if unit == Unit::Bytes {
                    fact.value = Some(FactValue::Count {
                        value: (100 + seq) * 1024 * 1024,
                    });
                    fact.source = SourceId(1);
                } else {
                    fact.source = SourceId(6);
                }
                original.observe_at(&fact, Some(ctx), unit, fact.observed_host_ns);
            }
        }
        assert_eq!(original.forecasts(2_000_000_000).len(), 2);
        assert_eq!(original.censored_total, 0);
        let bytes = serde_json::to_vec(&original).unwrap();
        let mut restored: ForecastBook = serde_json::from_slice(&bytes).unwrap();
        restored.restore_historical_priors();
        assert_eq!(restored.censored_total, 2);
        assert!(restored.forecasts(2_000_000_000).is_empty());
        assert_eq!(restored.series.len(), 1, "old process PID is discarded");
        assert!(restored.series.values().all(|s| s.retired_producer));
        restored.restore_historical_priors();
        assert_eq!(restored.censored_total, 2, "cold replay is idempotent");
        assert_eq!(restored.resolved(), 0);
    }
}

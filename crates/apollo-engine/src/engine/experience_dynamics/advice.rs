//! Advisory interpretation of existing experience memory, not an action engine.
//! Comparable measured stages expose *where* delay grew, not why it grew.
//! The current Core/WorldModel and its existing arbiter retain all authority.

use super::{
    ExperienceContextKey, ExperiencePrecision, ExperienceSignalSummary, ExperienceSnapshot,
    ExperienceStageKind, ExperienceUnit,
};
use crate::engine::world_state::WorldIdentity;
use serde::{Deserialize, Serialize};

const MIN_LOCAL_SAMPLES: u32 = 8;
const MIN_MEASUREMENT_QUALITY: f64 = 0.80;
const CLOCK_ERROR_LIMIT_NS: u64 = 5_000_000;
const MAX_STAGE_KINDS: usize = 13;
const MIN_CONTROLLED_PAIRS: u32 = 8;
const MAX_CACHE_ADVICE_BYTES: u64 = 64 * 1024 * 1024;

/// A typed contextual anomaly, not a kernel causal attribution.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExperienceHypothesis {
    pub identity: WorldIdentity,
    pub context: ExperienceContextKey,
    pub registry_revision: u64,
    pub suspected_stage: ExperienceStageKind,
    pub precision: ExperiencePrecision,
    pub observed_at_ns: u64,
    pub expires_at_ns: u64,
    pub measured_ms: f64,
    pub normal_ms: f64,
    pub excess_ms: f64,
    pub uncertainty_ms: f64,
    pub clock_error_ns: u64,
    pub quality: f64,
    pub support: u32,
}

impl ExperienceHypothesis {
    pub fn valid_for(
        self,
        world: WorldIdentity,
        context: ExperienceContextKey,
        now_ns: u64,
    ) -> bool {
        self.identity.accepts_recent_result_for(world, 2)
            && self.context == context
            && self.registry_revision > 0
            && !world.sleeping
            && !world.kill_switch
            && now_ns >= self.observed_at_ns
            && now_ns <= self.expires_at_ns
            && self.excess_ms > self.uncertainty_ms
            && self.precision == ExperiencePrecision::Direct
            && self.clock_error_ns <= CLOCK_ERROR_LIMIT_NS
            && self.support >= MIN_LOCAL_SAMPLES
            && self.quality >= MIN_MEASUREMENT_QUALITY
    }
}

const STAGE_KINDS: [ExperienceStageKind; MAX_STAGE_KINDS] = [
    ExperienceStageKind::Network,
    ExperienceStageKind::StorageIo,
    ExperienceStageKind::Decompression,
    ExperienceStageKind::SchedulerWait,
    ExperienceStageKind::CpuWork,
    ExperienceStageKind::MainThread,
    ExperienceStageKind::Gpu,
    ExperienceStageKind::Presentation,
    ExperienceStageKind::AppLaunch,
    ExperienceStageKind::ContentReady,
    ExperienceStageKind::AudioDeadline,
    ExperienceStageKind::DispatchQueue,
    ExperienceStageKind::WorkerElapsed,
];

/// The pre-update 5-second EMA is a normality reference, not p95 or causality.
/// GPU/utilization proxies and Apollo's own observation cost are not claims
/// about application response. Missing clock provenance means abstention.
pub fn interpret_experience_snapshot(
    snapshot: &ExperienceSnapshot,
    current: WorldIdentity,
    now_ns: u64,
) -> Option<ExperienceHypothesis> {
    if !snapshot.valid_for(current, now_ns)
        || snapshot.context.pressure_band == 0
        || snapshot.context.thermal_band == 0
        || snapshot.registry_revision == 0
    {
        return None;
    }
    let mut best: Option<ExperienceHypothesis> = None;
    for signal in snapshot.signals.iter().flatten() {
        let Some(kind) = STAGE_KINDS
            .iter()
            .find(|kind| kind.signal_id(ExperiencePrecision::Direct) == Some(signal.id))
        else {
            continue;
        };
        let Some(candidate) = hypothesis_for_signal(snapshot, current, *kind, signal) else {
            continue;
        };
        if candidate.valid_for(current, snapshot.context, now_ns)
            && best.is_none_or(|prior| {
                candidate.excess_ms - candidate.uncertainty_ms
                    > prior.excess_ms - prior.uncertainty_ms
            })
        {
            best = Some(candidate);
        }
    }
    best
}

/// Why the latest **one contextual cohort** cannot yet support an app-stage
/// anomaly. This is an observability diagnostic, not a sensor inventory or
/// authorization protocol. `CoreObservation` measures Apollo itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperienceReadinessReason {
    NoFreshCohort,
    ProxyOnly,
    IndirectOrSelfOnly,
    UninterpretedRegistered,
    DirectUnsupported,
    NoSignificantAnomaly,
    DirectAnomaly,
}

impl ExperienceReadinessReason {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NoFreshCohort => "no-fresh-cohort",
            Self::ProxyOnly => "proxy-only",
            Self::IndirectOrSelfOnly => "indirect-or-self",
            Self::UninterpretedRegistered => "registered-uninterpreted",
            Self::DirectUnsupported => "direct-unsupported",
            Self::NoSignificantAnomaly => "no-anomaly",
            Self::DirectAnomaly => "direct-anomaly",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExperienceReadinessStatus {
    pub reason: ExperienceReadinessReason,
    /// Observed direct built-in stage candidates, NOT authenticated external
    /// application receipt counts. One cohort only, never interaction totals.
    pub direct_stage_candidates: u8,
    /// Versioned direct stages without a built-in interpretation. These may
    /// extend the registry but must never be guessed into named bottlenecks.
    pub registered_direct_candidates: u8,
    pub correlated_stages: u8,
    pub proxy_or_aggregate_signals: u8,
    pub self_direct_stages: u8,
    /// Missing OR excessively uncertain source clock, never a measured zero.
    pub clock_untrusted: u8,
    pub supported_direct_stages: u8,
}

impl Default for ExperienceReadinessStatus {
    fn default() -> Self {
        Self {
            reason: ExperienceReadinessReason::NoFreshCohort,
            direct_stage_candidates: 0,
            registered_direct_candidates: 0,
            correlated_stages: 0,
            proxy_or_aggregate_signals: 0,
            self_direct_stages: 0,
            clock_untrusted: 0,
            supported_direct_stages: 0,
        }
    }
}

impl ExperienceReadinessStatus {
    /// Uses the same identity and host clock gate as `UnifiedState`. A measured
    /// stage without cohort support, clock confidence or a trusted producer
    /// remains a *candidate*, never verified app UX or a causal benefit.
    pub fn observe(
        snapshot: Option<&ExperienceSnapshot>,
        world: WorldIdentity,
        now_ns: u64,
    ) -> Self {
        let Some(snapshot) = snapshot.filter(|s| s.valid_for(world, now_ns)) else {
            return Self::default();
        };
        let mut result = Self::default();
        for signal in snapshot.signals.iter().flatten() {
            match signal.precision {
                ExperiencePrecision::Direct => {
                    let is_known_stage = STAGE_KINDS
                        .iter()
                        .any(|kind| kind.signal_id(ExperiencePrecision::Direct) == Some(signal.id));
                    if is_known_stage && signal.unit == ExperienceUnit::Milliseconds {
                        result.direct_stage_candidates =
                            result.direct_stage_candidates.saturating_add(1);
                        if signal
                            .clock_error_ns
                            .is_none_or(|error| error > CLOCK_ERROR_LIMIT_NS)
                        {
                            result.clock_untrusted = result.clock_untrusted.saturating_add(1);
                        }
                        if signal.scales[1].is_some_and(|scale| {
                            scale.supported
                                && scale.observed_at_ns == signal.observed_at_ns
                                && scale.reference.is_some_and(|reference| {
                                    reference.live_samples >= MIN_LOCAL_SAMPLES
                                })
                        }) && signal
                            .clock_error_ns
                            .is_some_and(|error| error <= CLOCK_ERROR_LIMIT_NS)
                            && signal.quality >= MIN_MEASUREMENT_QUALITY
                            && snapshot.context.pressure_band > 0
                            && snapshot.context.thermal_band > 0
                        {
                            result.supported_direct_stages =
                                result.supported_direct_stages.saturating_add(1);
                        }
                    } else if signal.id.0 >= 1_000 && signal.unit == ExperienceUnit::Milliseconds {
                        // A registered, versioned extension remains visible as
                        // a candidate but has no built-in stage semantics.
                        result.registered_direct_candidates =
                            result.registered_direct_candidates.saturating_add(1);
                        if signal
                            .clock_error_ns
                            .is_none_or(|error| error > CLOCK_ERROR_LIMIT_NS)
                        {
                            result.clock_untrusted = result.clock_untrusted.saturating_add(1);
                        }
                    } else if signal.id
                        == ExperienceStageKind::CoreObservation
                            .signal_id(ExperiencePrecision::Direct)
                            .unwrap()
                    {
                        result.self_direct_stages = result.self_direct_stages.saturating_add(1);
                    }
                }
                ExperiencePrecision::Correlated => {
                    result.correlated_stages = result.correlated_stages.saturating_add(1);
                }
                ExperiencePrecision::Proxy
                | ExperiencePrecision::Aggregate
                | ExperiencePrecision::Sampled => {
                    result.proxy_or_aggregate_signals =
                        result.proxy_or_aggregate_signals.saturating_add(1);
                }
            }
        }
        result.reason = if result.direct_stage_candidates == 0 {
            if result.registered_direct_candidates > 0 {
                ExperienceReadinessReason::UninterpretedRegistered
            } else if result.proxy_or_aggregate_signals > 0
                && result.correlated_stages == 0
                && result.self_direct_stages == 0
            {
                ExperienceReadinessReason::ProxyOnly
            } else {
                ExperienceReadinessReason::IndirectOrSelfOnly
            }
        } else if result.supported_direct_stages == 0 {
            ExperienceReadinessReason::DirectUnsupported
        } else if interpret_experience_snapshot(snapshot, world, now_ns).is_some() {
            ExperienceReadinessReason::DirectAnomaly
        } else {
            ExperienceReadinessReason::NoSignificantAnomaly
        };
        result
    }
}

fn hypothesis_for_signal(
    snapshot: &ExperienceSnapshot,
    current: WorldIdentity,
    kind: ExperienceStageKind,
    signal: &ExperienceSignalSummary,
) -> Option<ExperienceHypothesis> {
    if signal.precision != ExperiencePrecision::Direct
        || signal.unit != ExperienceUnit::Milliseconds
        || !signal.current.is_finite()
        || !signal.quality.is_finite()
    {
        return None;
    }
    let scale = signal.scales[1]?;
    let reference = scale.reference?;
    if !scale.supported
        || reference.live_samples < MIN_LOCAL_SAMPLES
        || scale.observed_at_ns != signal.observed_at_ns
    {
        return None;
    }
    let clock_error_ns = signal.clock_error_ns?;
    if clock_error_ns > CLOCK_ERROR_LIMIT_NS {
        return None;
    }
    let excess_ms = signal.current - reference.mean;
    // Use recorded absolute deviation and clock uncertainty. The quality
    // penalty is deliberately conservative and never creates an action.
    let uncertainty_ms = (3.0 * reference.absolute_deviation
        + clock_error_ns as f64 / 1_000_000.0
        + (1.0 - signal.quality) * reference.mean.abs())
    .max(0.0);
    if !excess_ms.is_finite() || !uncertainty_ms.is_finite() {
        return None;
    }
    Some(ExperienceHypothesis {
        identity: snapshot.identity,
        context: snapshot.context,
        registry_revision: snapshot.registry_revision,
        suspected_stage: kind,
        precision: signal.precision,
        observed_at_ns: signal.observed_at_ns,
        expires_at_ns: signal.expires_at_ns,
        measured_ms: signal.current,
        normal_ms: reference.mean,
        excess_ms,
        uncertainty_ms,
        clock_error_ns,
        quality: signal.quality,
        support: reference.live_samples,
    })
    .filter(|hypothesis| hypothesis.valid_for(current, snapshot.context, signal.observed_at_ns))
}

/// Signed, confidence-bounded paired savings relative to actual no-action,
/// prepared by the existing Ledger/controlled verification lane. Uncontrolled
/// temporal correlation must not populate this structure in production.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExperiencePairedBenefit {
    pub context: ExperienceContextKey,
    pub identity: WorldIdentity,
    pub deadline_ns: u64,
    pub measured_pairs: u32,
    // Trust barrier: public construction with a caller-supplied `true` would
    // let arbitrary observations masquerade as verified local PairGold.
    // Keep the field sealed until a real Ledger+Lab+trace receipt can mint it.
    verified_local_control: bool,
    pub latency_saved_ms: f64,
    pub uncertainty_ms: f64,
}

/// Cost components share an explicitly calibrated millisecond-equivalent
/// utility unit; physical bytes, watt-hours and F_RDADVISE hint bytes cannot
/// be added numerically to latency without such a calibration.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ExperiencePreparationCosts {
    pub ram_ms_equivalent: Option<f64>,
    pub energy_ms_equivalent: Option<f64>,
    pub storage_ms_equivalent: Option<f64>,
    pub interference_ms_equivalent: Option<f64>,
    pub apollo_overhead_ms_equivalent: Option<f64>,
    pub uncertainty_ms: Option<f64>,
}

impl ExperiencePreparationCosts {
    pub fn total(self) -> Option<(f64, f64)> {
        let parts = [
            self.ram_ms_equivalent?,
            self.energy_ms_equivalent?,
            self.storage_ms_equivalent?,
            self.interference_ms_equivalent?,
            self.apollo_overhead_ms_equivalent?,
        ];
        if parts.iter().any(|x| !x.is_finite() || *x < 0.0) {
            return None;
        }
        let total: f64 = parts.into_iter().sum();
        let uncertainty = self.uncertainty_ms?;
        (total.is_finite() && uncertainty.is_finite() && uncertainty >= 0.0)
            .then_some((total, uncertainty))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperiencePreparationMode {
    NoAction,
    ExistingCacheOnlyCandidate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperiencePreparationReason {
    UnknownBenefit,
    UnknownCost,
    StaleOrDifferentContext,
    NonPositiveConservativeNet,
    EvidenceSupported,
}

/// Bounded public telemetry projection of an *observational* Core inference.
/// No contextual hashes, application names, content, PID or fabricated Gold.
/// `None` on RuntimeMetrics means no fresh measured app-stage hypothesis.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExperienceAdvisoryStatus {
    pub suspected_stage: ExperienceStageKind,
    pub measured_ms: f64,
    pub excess_ms: f64,
    pub uncertainty_ms: f64,
    pub support: u32,
    pub quality: f64,
    pub observed_at_host_ns: u64,
    pub expires_at_host_ns: u64,
    pub preparation_mode: ExperiencePreparationMode,
    pub preparation_reason: ExperiencePreparationReason,
    /// Conservative net only when a verified controlled pair supports it.
    /// None is not a measured zero or an implicit positive outcome.
    pub verified_net_ms: Option<f64>,
    pub permits_actuation: bool,
}

impl ExperienceAdvisoryStatus {
    /// Only called with an already validated, host-aligned hypothesis; even
    /// positive benefits remain non-authoritative and never mint Gold/RLCD.
    pub fn from_advice(
        hypothesis: ExperienceHypothesis,
        preparation: ExperiencePreparationEstimate,
    ) -> Self {
        Self {
            suspected_stage: hypothesis.suspected_stage,
            measured_ms: hypothesis.measured_ms,
            excess_ms: hypothesis.excess_ms,
            uncertainty_ms: hypothesis.uncertainty_ms,
            support: hypothesis.support,
            quality: hypothesis.quality,
            observed_at_host_ns: hypothesis.observed_at_ns,
            expires_at_host_ns: hypothesis.expires_at_ns,
            preparation_mode: preparation.mode,
            preparation_reason: preparation.reason,
            // No authenticated app-stage pair source is wired yet. A public
            // caller can construct an ExperiencePreparationEstimate, so a
            // reason label cannot certify Gold. Never publish a fabricated
            // "verified" net until receipt-bound evidence is owned here.
            verified_net_ms: None,
            permits_actuation: false,
        }
    }
}

/// Advice is never a permit: even a positive candidate still goes through the
/// existing CognitiveRuntime, Markov/Reflex, Continuity and operator gates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExperiencePreparationEstimate {
    pub mode: ExperiencePreparationMode,
    pub reason: ExperiencePreparationReason,
    pub conservative_net_ms: Option<f64>,
    pub cache_advice_budget_bytes: u64,
    pub ttl_seconds: u8,
    pub permits_actuation: bool,
}

impl ExperiencePreparationEstimate {
    fn abstain(reason: ExperiencePreparationReason, net: Option<f64>) -> Self {
        Self {
            mode: ExperiencePreparationMode::NoAction,
            reason,
            conservative_net_ms: net,
            cache_advice_budget_bytes: 0,
            ttl_seconds: 0,
            permits_actuation: false,
        }
    }
}

pub fn estimate_experience_preparation(
    hypothesis: Option<ExperienceHypothesis>,
    paired: Option<ExperiencePairedBenefit>,
    costs: ExperiencePreparationCosts,
    world: WorldIdentity,
    context: ExperienceContextKey,
    now_ns: u64,
    horizon_seconds: f64,
) -> ExperiencePreparationEstimate {
    let Some(pair) = paired else {
        return ExperiencePreparationEstimate::abstain(
            ExperiencePreparationReason::UnknownBenefit,
            None,
        );
    };
    let Some(hint) = hypothesis.filter(|hint| hint.valid_for(world, context, now_ns)) else {
        return ExperiencePreparationEstimate::abstain(
            ExperiencePreparationReason::StaleOrDifferentContext,
            None,
        );
    };
    if !pair.verified_local_control
        || pair.measured_pairs < MIN_CONTROLLED_PAIRS
        || pair.context != hint.context
        || !pair.identity.accepts_recent_result_for(world, 2)
        || now_ns > pair.deadline_ns
        || !pair.latency_saved_ms.is_finite()
        || !pair.uncertainty_ms.is_finite()
        || pair.uncertainty_ms < 0.0
    {
        return ExperiencePreparationEstimate::abstain(
            ExperiencePreparationReason::UnknownBenefit,
            None,
        );
    }
    let Some((cost_ms, uncertainty_ms)) = costs.total() else {
        return ExperiencePreparationEstimate::abstain(
            ExperiencePreparationReason::UnknownCost,
            None,
        );
    };
    let conservative_net = pair.latency_saved_ms - pair.uncertainty_ms - cost_ms - uncertainty_ms;
    if !conservative_net.is_finite()
        || conservative_net <= 0.0
        || !horizon_seconds.is_finite()
        || !(5.0..=20.0).contains(&horizon_seconds)
    {
        return ExperiencePreparationEstimate::abstain(
            ExperiencePreparationReason::NonPositiveConservativeNet,
            conservative_net.is_finite().then_some(conservative_net),
        );
    }
    ExperiencePreparationEstimate {
        mode: ExperiencePreparationMode::ExistingCacheOnlyCandidate,
        reason: ExperiencePreparationReason::EvidenceSupported,
        conservative_net_ms: Some(conservative_net),
        cache_advice_budget_bytes: MAX_CACHE_ADVICE_BYTES,
        ttl_seconds: horizon_seconds.ceil() as u8,
        permits_actuation: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::perceptual_experience::ExperienceGranularity;

    fn identity() -> WorldIdentity {
        WorldIdentity {
            daemon_epoch: 1,
            revision: 4,
            session_revision: 1,
            capability_revision: 1,
            ..Default::default()
        }
    }

    fn context() -> ExperienceContextKey {
        ExperienceContextKey {
            foreground: 12,
            workload: 0,
            source: [7; 16],
            surface: None,
            activity: None,
            mode: 1,
            granularity: ExperienceGranularity::Individual,
            hardware: [4, 4, 16],
            source_version: 1,
            policy_version: 1,
            pressure_band: 1,
            thermal_band: 1,
        }
    }

    fn hypothesis() -> ExperienceHypothesis {
        ExperienceHypothesis {
            identity: identity(),
            context: context(),
            registry_revision: 3,
            suspected_stage: ExperienceStageKind::CpuWork,
            precision: ExperiencePrecision::Direct,
            observed_at_ns: 10_000_000_000,
            expires_at_ns: 20_000_000_000,
            measured_ms: 60.0,
            normal_ms: 20.0,
            excess_ms: 40.0,
            uncertainty_ms: 10.0,
            clock_error_ns: 1000,
            quality: 0.95,
            support: 12,
        }
    }

    /// Internal-only synthetic fixture: public clients cannot manufacture the
    /// sealed `verified_local_control` witness. The production pair lane must
    /// obtain it from a future exact Ledger/Lab/trace receipt, never a bool.
    fn paired_fixture() -> ExperiencePairedBenefit {
        ExperiencePairedBenefit {
            identity: identity(),
            context: context(),
            deadline_ns: 20_000_000_000,
            measured_pairs: 12,
            verified_local_control: true,
            latency_saved_ms: 45.0,
            uncertainty_ms: 5.0,
        }
    }

    fn costs() -> ExperiencePreparationCosts {
        ExperiencePreparationCosts {
            ram_ms_equivalent: Some(1.0),
            energy_ms_equivalent: Some(2.0),
            storage_ms_equivalent: Some(2.0),
            interference_ms_equivalent: Some(1.0),
            apollo_overhead_ms_equivalent: Some(3.0),
            uncertainty_ms: Some(4.0),
        }
    }

    #[test]
    fn simulated_verified_pairs_only_advice_cache_without_actuation() {
        let result = estimate_experience_preparation(
            Some(hypothesis()),
            Some(paired_fixture()),
            costs(),
            identity(),
            context(),
            11_000_000_000,
            12.0,
        );
        assert_eq!(
            result.reason,
            ExperiencePreparationReason::EvidenceSupported
        );
        assert_eq!(
            result.mode,
            ExperiencePreparationMode::ExistingCacheOnlyCandidate
        );
        assert_eq!(result.conservative_net_ms, Some(27.0));
        assert_eq!(result.cache_advice_budget_bytes, MAX_CACHE_ADVICE_BYTES);
        assert_eq!(result.ttl_seconds, 12);
        assert!(!result.permits_actuation);
    }

    #[test]
    fn simulated_pairs_reject_unverified_missing_cost_mismatch_negative_or_replay() {
        let mut bad = paired_fixture();
        bad.verified_local_control = false;
        let rejected = estimate_experience_preparation(
            Some(hypothesis()),
            Some(bad),
            costs(),
            identity(),
            context(),
            11_000_000_000,
            12.0,
        );
        assert_eq!(rejected.reason, ExperiencePreparationReason::UnknownBenefit);

        let mut missing = costs();
        missing.energy_ms_equivalent = None;
        let rejected = estimate_experience_preparation(
            Some(hypothesis()),
            Some(paired_fixture()),
            missing,
            identity(),
            context(),
            11_000_000_000,
            12.0,
        );
        assert_eq!(rejected.reason, ExperiencePreparationReason::UnknownCost);

        let mut mismatch = paired_fixture();
        mismatch.context.foreground = 99;
        let rejected = estimate_experience_preparation(
            Some(hypothesis()),
            Some(mismatch),
            costs(),
            identity(),
            context(),
            11_000_000_000,
            12.0,
        );
        assert_eq!(rejected.reason, ExperiencePreparationReason::UnknownBenefit);

        let mut negative = paired_fixture();
        negative.latency_saved_ms = 2.0;
        let rejected = estimate_experience_preparation(
            Some(hypothesis()),
            Some(negative),
            costs(),
            identity(),
            context(),
            11_000_000_000,
            12.0,
        );
        assert_eq!(
            rejected.reason,
            ExperiencePreparationReason::NonPositiveConservativeNet
        );

        let rejected = estimate_experience_preparation(
            Some(hypothesis()),
            Some(paired_fixture()),
            costs(),
            identity(),
            context(),
            21_000_000_000,
            12.0,
        );
        assert_ne!(
            rejected.reason,
            ExperiencePreparationReason::EvidenceSupported
        );
        assert_eq!(rejected.mode, ExperiencePreparationMode::NoAction);
    }
}
